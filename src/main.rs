//! suprpull — a terminal SoundCloud downloader.

mod config;
mod download;
mod history;
mod metadata;
mod queue;
mod sc;
mod types;
mod ui;

use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::sync::mpsc;

use crate::history::History;
use crate::sc::api::ScClient;
use crate::types::{Config, FormatChoice, JobId, QueueCmd, QueueEvent, UiAction, UiMsg};

const USAGE: &str = "\
suprpull — terminal SoundCloud downloader

Usage:
  suprpull                                  start the TUI
  suprpull --cli <url> [options]            download without the TUI (e.g. for benchmarks)
  suprpull --help                           show this help

CLI options (fall back to config.toml):
  --out <dir>           output directory
  --format <fmt>        best | aac | opus | mp3 | convert_mp3
  --concurrency <n>     parallel downloads (1-8)
  --no-metadata         skip the MusicBrainz lookup
";

#[tokio::main]
async fn main() -> Result<()> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| a == "--help" || a == "-h") && !argv.iter().any(|a| a == "--cli") {
        print!("{USAGE}");
        return Ok(());
    }
    if argv.first().map(String::as_str) == Some("--cli") {
        return run_cli(&argv[1..]).await;
    }
    let cfg_path = config::default_path()?;
    let cfg = config::load_from(&cfg_path)
        .with_context(|| format!("failed to load config {}", cfg_path.display()))?;
    check_ffmpeg(&cfg.ffmpeg_path)?;
    let history = History::new(History::default_path()?);
    let past = history.load().unwrap_or_default();
    let sc = Arc::new(ScClient::new().context("failed to create SoundCloud client")?);

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<QueueCmd>();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let (ui_tx, ui_rx) = mpsc::unbounded_channel::<UiMsg>();
    let (act_tx, mut act_rx) = mpsc::unbounded_channel::<UiAction>();

    let queue_task = queue::spawn(cfg.clone(), sc.clone(), history, cmd_rx, ev_tx);

    // Queue events -> UI.
    let fwd_tx = ui_tx.clone();
    let forward = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            if fwd_tx.send(UiMsg::Queue(ev)).is_err() {
                break;
            }
        }
    });

    // UI actions -> resolver / queue.
    let dispatch_cfg = cfg.clone();
    let dispatcher = tokio::spawn(async move {
        let mut next_id: JobId = 1;
        while let Some(action) = act_rx.recv().await {
            match action {
                UiAction::Resolve(url) => {
                    let sc = sc.clone();
                    let tx = ui_tx.clone();
                    tokio::spawn(async move {
                        let res = sc.resolve(&url).await.map_err(|e| format!("{e:#}"));
                        let _ = tx.send(UiMsg::Resolved(res));
                    });
                }
                UiAction::Enqueue { item, format } => {
                    let jobs =
                        queue::jobs_from_resolved(&item, format, &dispatch_cfg, &mut next_id);
                    let _ = cmd_tx.send(QueueCmd::Add(jobs));
                }
                UiAction::Remove(id) => {
                    let _ = cmd_tx.send(QueueCmd::Remove(id));
                }
                UiAction::Retry(id) => {
                    let _ = cmd_tx.send(QueueCmd::Retry(id));
                }
            }
        }
        // Dropping cmd_tx here closes the queue, which aborts running downloads.
    });

    let result = ui::run(cfg, past, act_tx, ui_rx).await;

    // UI is gone: the dispatcher ends (act_tx dropped), which closes the queue.
    let _ = dispatcher.await;
    let _ = queue_task.await;
    forward.abort();
    result
}

/// Non-interactive download used by `--cli`: resolve one link, run the normal
/// queue to completion, print a timing summary. Exit code is non-zero on any failure.
async fn run_cli(args: &[String]) -> Result<()> {
    let mut url: Option<String> = None;
    let mut out_dir: Option<std::path::PathBuf> = None;
    let mut format: Option<FormatChoice> = None;
    let mut concurrency: Option<usize> = None;
    let mut no_metadata = false;
    let mut i = 0;
    while i < args.len() {
        let take = |i: &mut usize| -> Result<String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("option needs a value\n{USAGE}"))
        };
        match args[i].as_str() {
            "--out" => out_dir = Some(take(&mut i)?.into()),
            "--format" => {
                let v = take(&mut i)?;
                format = Some(match v.as_str() {
                    "best" => FormatChoice::Best,
                    "aac" => FormatChoice::Aac,
                    "opus" => FormatChoice::Opus,
                    "mp3" => FormatChoice::Mp3,
                    "convert_mp3" => FormatChoice::ConvertMp3,
                    other => {
                        anyhow::bail!("unknown format {other:?} (best|aac|opus|mp3|convert_mp3)")
                    }
                });
            }
            "--concurrency" => {
                let v = take(&mut i)?;
                concurrency = Some(v.parse().context("--concurrency needs a number")?);
            }
            "--no-metadata" => no_metadata = true,
            other if other.starts_with("--") => anyhow::bail!("unknown option {other:?}\n{USAGE}"),
            other => {
                if url.is_some() {
                    anyhow::bail!("expected a single URL\n{USAGE}");
                }
                url = Some(other.to_string());
            }
        }
        i += 1;
    }
    let url = url.ok_or_else(|| anyhow::anyhow!("--cli needs a SoundCloud URL\n{USAGE}"))?;

    let cfg_path = config::default_path()?;
    let mut cfg: Config = config::load_from(&cfg_path)?;
    if let Some(d) = out_dir {
        cfg.output_dir = d;
    }
    if let Some(f) = format {
        cfg.default_format = f;
    }
    if let Some(c) = concurrency {
        cfg.concurrency = c.clamp(1, 8);
    }
    if no_metadata {
        cfg.metadata_lookup = false;
    }
    check_ffmpeg(&cfg.ffmpeg_path)?;

    let sc = Arc::new(ScClient::new()?);
    let t_resolve = std::time::Instant::now();
    let item = sc.resolve(&url).await?;
    let resolve_s = t_resolve.elapsed().as_secs_f64();
    let mut next_id: JobId = 1;
    let jobs = queue::jobs_from_resolved(&item, cfg.default_format, &cfg, &mut next_id);
    let total = jobs.len();
    println!(
        "resolved {:?} ({} tracks, {} skipped) in {resolve_s:.2}s; concurrency={}, metadata_lookup={}",
        item.title,
        total,
        item.skipped.len(),
        cfg.concurrency,
        cfg.metadata_lookup
    );
    for (title, reason) in &item.skipped {
        println!("skipped {title:?}: {reason}");
    }

    let history = History::new(History::default_path()?);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<QueueCmd>();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<QueueEvent>();
    let queue_task = queue::spawn(cfg, sc, history, cmd_rx, ev_tx);
    let t0 = std::time::Instant::now();
    cmd_tx.send(QueueCmd::Add(jobs)).context("queue closed")?;
    let (mut done, mut failed) = (0usize, 0usize);
    let mut bytes: u64 = 0;
    while done + failed < total {
        match ev_rx.recv().await.context("queue closed early")? {
            QueueEvent::Done(id, e) => {
                done += 1;
                let sz = std::fs::metadata(&e.path).map(|m| m.len()).unwrap_or(0);
                bytes += sz;
                println!(
                    "[{:+.1}s] done  job {id} {} ({sz} bytes)",
                    t0.elapsed().as_secs_f64(),
                    e.path.display()
                );
            }
            QueueEvent::Failed(id, e) => {
                failed += 1;
                println!("[{:+.1}s] FAIL  job {id}: {e}", t0.elapsed().as_secs_f64());
            }
            _ => {}
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    drop(cmd_tx);
    let _ = queue_task.await;
    println!(
        "RESULT resolve={resolve_s:.2}s download={secs:.2}s total={:.2}s jobs={total} done={done} failed={failed} bytes={bytes} MB/s={:.2}",
        resolve_s + secs,
        bytes as f64 / secs.max(f64::EPSILON) / 1e6
    );
    anyhow::ensure!(failed == 0, "{failed}/{total} downloads failed");
    Ok(())
}

/// Fail early (before the TUI takes over the terminal) if ffmpeg cannot be run.
fn check_ffmpeg(ffmpeg: &str) -> Result<()> {
    let ok = std::process::Command::new(ffmpeg)
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    anyhow::ensure!(
        ok,
        "ffmpeg not found (`{ffmpeg}`). Install ffmpeg or set `ffmpeg_path` in the config file."
    );
    Ok(())
}

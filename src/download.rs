//! Fetches a stream (HLS segments / progressive file) — in parallel where the
//! server allows it — and lets ffmpeg remux/tag the local result. Falls back
//! to letting ffmpeg fetch over the network when the fast path cannot be used.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use regex::Regex;
use reqwest::Url;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::Command;
use tokio::sync::{OnceCell, Semaphore};

use crate::types::Codec;

#[derive(Debug, Clone)]
pub struct DownloadSpec {
    pub input_url: String,
    /// Codec of the source stream.
    pub codec: Codec,
    /// Re-encode to mp3 instead of stream copy.
    pub convert_mp3: bool,
    /// Embedded as attached picture (skipped for opus).
    pub cover_url: Option<String>,
    /// `-metadata key=value` pairs, see `metadata::TrackMeta::ffmpeg_tags`.
    pub tags: Vec<(String, String)>,
    pub duration_ms: Option<u64>,
    /// Without extension.
    pub out_stem: PathBuf,
}

/// Number of trailing stderr lines kept for error messages.
const STDERR_TAIL: usize = 8;

/// "m4a" | "opus" | "mp3"
pub fn output_extension(codec: Codec, convert_mp3: bool) -> &'static str {
    if convert_mp3 {
        "mp3"
    } else {
        codec.extension()
    }
}

/// ffmpeg muxer name for an output extension (needed because the `.part` suffix hides it).
fn muxer_for(ext: &str) -> &'static str {
    match ext {
        "m4a" => "ipod",
        "opus" => "opus",
        _ => "mp3",
    }
}

fn is_network(input: &str) -> bool {
    let l = input.to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// Prevent a local path starting with `-` from being parsed by ffmpeg as an option.
fn safe_ffmpeg_path(p: &str) -> String {
    if !is_network(p) && p.starts_with('-') {
        format!("./{p}")
    } else {
        p.to_string()
    }
}

/// Removes a temporary file automatically on drop (including task abort/panic)
/// unless explicitly disarmed.
pub struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub fn path(&self) -> &Path {
        self.0.as_deref().expect("guard not disarmed")
    }

    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Full ffmpeg argument list (without the program name) writing to `out_path`.
pub fn build_ffmpeg_args(spec: &DownloadSpec, out_path: &Path) -> Vec<String> {
    let ext = output_extension(spec.codec, spec.convert_mp3);
    let cover = spec.cover_url.as_deref().filter(|_| ext != "opus");

    let mut a: Vec<String> = Vec::with_capacity(48);
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));

    push(&["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]);
    if is_network(&spec.input_url) {
        push(&[
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_delay_max",
            "5",
            // Abort a connection that stalls completely instead of hanging forever.
            "-rw_timeout",
            "20000000",
        ]);
    }
    let input_arg = safe_ffmpeg_path(&spec.input_url);
    push(&["-i", &input_arg]);
    if let Some(c) = cover {
        let cover_arg = safe_ffmpeg_path(c);
        push(&["-i", &cover_arg]);
    }
    push(&["-map", "0:a:0"]);
    if cover.is_some() {
        push(&[
            "-map",
            "1:v:0",
            // Re-encode instead of copy: the containers reject WebP/AVIF artwork
            // ("codec not currently supported") and copied images may lack
            // dimensions ("dimensions not set"). Decoding always yields a valid JPEG.
            "-c:v",
            "mjpeg",
            "-q:v",
            "2",
            "-disposition:v:0",
            "attached_pic",
        ]);
        if ext == "mp3" {
            push(&["-id3v2_version", "3"]);
        }
    }
    if spec.convert_mp3 {
        push(&["-c:a", "libmp3lame", "-q:a", "0"]);
    } else {
        push(&["-c:a", "copy"]);
        if spec.codec == Codec::Aac {
            // HLS delivers ADTS; the mp4 muxer needs ASC. No-op for mp4 input.
            push(&["-bsf:a", "aac_adtstoasc"]);
        }
    }

    let meta = |key: &str, val: &str| ["-metadata".to_string(), format!("{key}={val}")];
    // Drop tags inherited from the source stream, then write ours.
    push(&["-map_metadata", "-1"]);
    for (key, val) in &spec.tags {
        a.extend(meta(key, val));
    }

    a.extend(
        ["-progress", "pipe:1", "-nostats", "-f", muxer_for(ext)]
            .iter()
            .map(|s| s.to_string()),
    );
    a.push(safe_ffmpeg_path(&out_path.to_string_lossy()));
    a
}

/// Parse one line of `-progress pipe:1` output; returns progress 0..=1 for `out_time_us=`/`out_time_ms=` lines.
pub fn parse_progress_line(line: &str, duration_ms: Option<u64>) -> Option<f32> {
    let (key, val) = line.trim().split_once('=')?;
    let val = val.trim();
    match key.trim() {
        "progress" if val == "end" => Some(1.0),
        // ffmpeg's out_time_ms is (despite its name) also in microseconds.
        "out_time_us" | "out_time_ms" => {
            let us: i64 = val.parse().ok()?;
            let dur = duration_ms.filter(|d| *d > 0)?;
            let p = (us.max(0) as f64 / 1000.0) / dur as f64;
            Some(p.min(1.0) as f32)
        }
        _ => None,
    }
}

/// `<stem>.<ext>`, or `<stem> (N).<ext>` with the first N that does not exist yet.
fn unique_path(stem: &Path, ext: &str) -> PathBuf {
    let first = candidate_path(stem, "", ext);
    if !first.exists() {
        return first;
    }
    (1..)
        .map(|n| candidate_path(stem, &format!(" ({n})"), ext))
        .find(|p| !p.exists())
        .expect("infinite iterator")
}

fn candidate_path(stem: &Path, suffix: &str, ext: &str) -> PathBuf {
    let mut s = stem.as_os_str().to_os_string();
    s.push(suffix);
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

#[cfg(test)]
fn part_path(out_path: &Path) -> PathBuf {
    let mut s = out_path.as_os_str().to_os_string();
    s.push(".part");
    PathBuf::from(s)
}

static PART_SEQ: AtomicU64 = AtomicU64::new(0);

/// Globally unique temp path for an in-progress ffmpeg output so concurrent jobs
/// sharing an output stem never collide on `.part` or `.cover.<ext>`.
fn unique_part_path(stem: &Path, ext: &str) -> PathBuf {
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut s = stem.as_os_str().to_os_string();
    s.push(format!(".{ext}.{pid}.{seq}.part"));
    PathBuf::from(s)
}

/// Atomically publish `part` to `<stem>.<ext>` or `<stem> (N).<ext>` without
/// overwriting any existing file (eliminates TOCTOU races between concurrent jobs).
async fn finalize_unique(part: &Path, stem: &Path, ext: &str) -> Result<PathBuf> {
    for n in 0u64.. {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!(" ({n})")
        };
        let target = candidate_path(stem, &suffix, ext);
        match tokio::fs::hard_link(part, &target).await {
            Ok(()) => {
                let _ = tokio::fs::remove_file(part).await;
                return Ok(target);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            // Filesystems without hard-link support (e.g. FAT32/exFAT): fall back to rename.
            Err(_) => {
                let fallback = unique_path(stem, ext);
                tokio::fs::rename(part, &fallback).await.with_context(|| {
                    format!("could not move download to {}", fallback.display())
                })?;
                return Ok(fallback);
            }
        }
    }
    unreachable!("infinite iterator")
}

static LOG_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[\w#:/ ]+ @ 0x[0-9a-f]+\]\s*").unwrap());

/// Readable error from ffmpeg's stderr: last lines, without `[ipod @ 0x...]` prefixes,
/// consecutive duplicates removed.
fn ffmpeg_error_message(stderr: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for l in stderr.lines() {
        let l = LOG_PREFIX.replace_all(l.trim(), "").trim().to_string();
        if !l.is_empty() && lines.last() != Some(&l) {
            lines.push(l);
        }
    }
    let start = lines.len().saturating_sub(STDERR_TAIL);
    (!lines.is_empty()).then(|| lines[start..].join(" | "))
}

async fn run_ffmpeg(
    ffmpeg: &str,
    args: &[String],
    duration_ms: Option<u64>,
    progress: &(impl Fn(f32) + Send),
) -> Result<()> {
    let mut child = Command::new(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("could not start ffmpeg ({ffmpeg})"))?;

    let stdout = child.stdout.take().expect("stdout piped");
    let mut stderr = child.stderr.take().expect("stderr piped");

    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(p) = parse_progress_line(&line, duration_ms) {
            progress(p);
        }
    }

    let status = child.wait().await.context("waiting for ffmpeg failed")?;
    let err_text = stderr_task.await.unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    // Put ffmpeg's own message first: the UI only has room for one line.
    match ffmpeg_error_message(&err_text) {
        Some(msg) => bail!("{msg} (ffmpeg exited with {status})"),
        None => bail!("ffmpeg exited with {status}"),
    }
}

/// Run ffmpeg, report progress, return the final file path. Writes to a `.part` temp file first.
/// Largest accepted artwork file.
const MAX_COVER_BYTES: usize = 20 * 1024 * 1024;

/// Redirect policy that caps hop count and forbids HTTPS -> HTTP downgrades.
fn safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else if attempt.previous().iter().any(|u| u.scheme() == "https")
            && attempt.url().scheme() != "https"
        {
            attempt.error("refusing HTTPS to HTTP redirect downgrade")
        } else {
            attempt.follow()
        }
    })
}

static COVER_HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(crate::sc::client_id::USER_AGENT)
        .redirect(safe_redirect_policy())
        .tcp_nodelay(true)
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_default()
});

/// File extension for supported image data, detected from its magic bytes.
fn image_extension(data: &[u8]) -> Option<&'static str> {
    match data {
        [0xFF, 0xD8, 0xFF, ..] => Some("jpg"),
        [0x89, b'P', b'N', b'G', ..] => Some("png"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("webp"),
        [
            _,
            _,
            _,
            _,
            b'f',
            b't',
            b'y',
            b'p',
            b'a',
            b'v',
            b'i',
            b'f',
            ..,
        ] => Some("avif"),
        _ => None,
    }
}

/// Successfully fetched artwork by URL, with in-flight deduplication via
/// `OnceCell`. Every track of a set usually shares one cover, so concurrent
/// tracks await a single HTTP download instead of fetching it N times.
type CoverEntry = (Arc<Vec<u8>>, &'static str);
type CoverCell = Arc<OnceCell<Option<CoverEntry>>>;
type CoverCache = Mutex<HashMap<String, CoverCell>>;
static COVER_CACHE: LazyLock<CoverCache> = LazyLock::new(|| Mutex::new(HashMap::new()));
const COVER_CACHE_MAX: usize = 64;
const COVER_CACHE_MAX_ITEM_BYTES: usize = 4 * 1024 * 1024;

/// Fetch and decode cover bytes with streamed size cap (never buffers > MAX_COVER_BYTES).
async fn fetch_cover_bytes(url: &str) -> Option<CoverEntry> {
    if !url.to_ascii_lowercase().starts_with("https://") {
        return None;
    }
    let mut resp = COVER_HTTP
        .get(url)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_COVER_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(
        resp.content_length()
            .map(|n| (n as usize).min(MAX_COVER_BYTES))
            .unwrap_or(0),
    );
    while let Some(chunk) = resp.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_COVER_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let ext = image_extension(&bytes)?;
    Some((Arc::new(bytes), ext))
}

/// Get cover bytes from cache or fetch once across concurrent callers.
/// Failed or oversized (>4 MiB) fetches are evicted so transient errors can
/// retry and cache memory stays strictly bounded.
async fn get_cover_cached(url: &str) -> Option<CoverEntry> {
    let cell = {
        let mut cache = COVER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = cache.get(url) {
            existing.clone()
        } else {
            if cache.len() >= COVER_CACHE_MAX {
                cache.clear();
            }
            let c = Arc::new(OnceCell::new());
            cache.insert(url.to_string(), c.clone());
            c
        }
    };
    let res = cell
        .get_or_init(|| async { fetch_cover_bytes(url).await })
        .await
        .clone();
    // Evict failed or oversized entries so memory stays bounded and transient
    // failures are not permanently cached.
    let should_evict = match &res {
        None => true,
        Some((data, _)) => data.len() > COVER_CACHE_MAX_ITEM_BYTES,
    };
    if should_evict {
        let mut cache = COVER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.get(url).is_some_and(|c| Arc::ptr_eq(c, &cell)) {
            cache.remove(url);
        }
    }
    res
}

/// Warm the cover cache in the background (e.g. concurrently with media download).
pub async fn prefetch_cover(url: &str) {
    let _ = get_cover_cached(url).await;
}

/// Download artwork next to `part` (`<part>.cover.<ext>`). `None` if it is missing,
/// too large or not an image; the download then simply goes on without a cover.
async fn fetch_cover(url: &str, part: &Path) -> Option<PathBuf> {
    let (data, ext) = get_cover_cached(url).await?;
    let mut name = part.as_os_str().to_os_string();
    name.push(format!(".cover.{ext}"));
    let path = PathBuf::from(name);
    tokio::fs::write(&path, &*data).await.ok()?;
    Some(path)
}

// ---------------------------------------------------------------- fast fetch
//
// ffmpeg's HLS demuxer fetches segments (and progressive files) sequentially
// over one connection, which caps a track at roughly one throttled connection's
// throughput. SoundCloud's CDN serves full segments and byte ranges, so we
// fetch them concurrently (bounded) and write them to a local file in order;
// ffmpeg then only remuxes/tags locally. Anything we do not recognise
// (encrypted/master playlists, byte-range segments, no Range support, a
// different host, ...) is an error here and the caller falls back to the
// original ffmpeg-network path — the fast path must never produce a file the
// slow path would not have produced.

/// Per-request timeout for one segment/chunk.
const SEGMENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Retries per segment/chunk (with short backoff) before giving up to the fallback.
const SEGMENT_ATTEMPTS: usize = 3;
/// Hard caps so a hostile/broken playlist cannot fill the disk or OOM.
const MAX_MEDIA_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_PART_BYTES: usize = 64 * 1024 * 1024;
const MAX_HLS_PARTS: usize = 20_000;
const MAX_PLAYLIST_BYTES: usize = 64 * 1024 * 1024;
/// Initial Range probe size for progressive files (reused as the first chunk,
/// avoiding a wasted 1-byte RTT while staying below typical small-file sizes).
const PROBE_RANGE_END: u64 = 65_535;
/// Global cap on simultaneous CDN media requests across all concurrent tracks.
const GLOBAL_MEDIA_MAX: usize = 64;
/// Max simultaneous hedged (backup) requests to prevent hedge storms.
const MAX_HEDGED_INFLIGHT: usize = 4;

/// Parallelism per track for segments/chunks. Overridable for benchmarking via
/// `SUPRPULL_SEGMENT_CONCURRENCY` (clamped 1..=64); default 16 — over HTTP/1.1
/// keep-alive with the queue's 3 parallel downloads that uses up to 48 warm
/// TCP connections, bypassing CloudFront's per-TCP-connection throttling.
fn segment_concurrency() -> usize {
    std::env::var("SUPRPULL_SEGMENT_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16)
        .clamp(1, 64)
}

fn hedging_enabled() -> bool {
    std::env::var_os("SUPRPULL_NO_HEDGE").is_none()
}

/// Multi-TCP persistent HTTP/1.1 pool for media segments and ranges.
///
/// Using HTTP/1.1 instead of HTTP/2 is intentional: with HTTP/2 a single
/// `reqwest::Client` multiplexes all concurrent segment fetches onto ONE TCP
/// connection, which SoundCloud's CloudFront edge throttles to ~1.8 MB/s.
/// HTTP/1.1 gives each concurrent segment its own persistent keep-alive TCP
/// socket (reused across segments and tracks), multiplying aggregate throughput.
static MEDIA_HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    let mut b = reqwest::Client::builder()
        .user_agent(crate::sc::client_id::USER_AGENT)
        .redirect(safe_redirect_policy())
        .tcp_nodelay(true)
        .no_gzip()
        .pool_max_idle_per_host(GLOBAL_MEDIA_MAX)
        .pool_idle_timeout(Duration::from_secs(90))
        .connect_timeout(Duration::from_secs(10));
    if std::env::var_os("SUPRPULL_HTTP2").is_none() {
        b = b.http1_only();
    } else {
        b = b.http2_adaptive_window(true);
    }
    // No total timeout: a whole track may legitimately take longer. Each
    // segment/chunk request carries its own timeout.
    b.build().unwrap_or_default()
});

static GLOBAL_MEDIA_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(GLOBAL_MEDIA_MAX));
static HEDGE_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(MAX_HEDGED_INFLIGHT));
/// Global EWMA of successful segment latency (ms) and sample count for tail hedging.
static SEGMENT_EWMA_MS: AtomicU64 = AtomicU64::new(0);
static SEGMENT_SAMPLES: AtomicU64 = AtomicU64::new(0);

fn record_segment_ms(ms: u64) {
    let ms = ms.max(1);
    let n = SEGMENT_SAMPLES.fetch_add(1, Ordering::Relaxed);
    if n == 0 {
        SEGMENT_EWMA_MS.store(ms, Ordering::Relaxed);
        return;
    }
    let mut prev = SEGMENT_EWMA_MS.load(Ordering::Relaxed);
    loop {
        // EWMA with alpha = 1/4: responsive without overreacting to one outlier.
        let next = (prev.saturating_mul(3) + ms) / 4;
        match SEGMENT_EWMA_MS.compare_exchange_weak(
            prev,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => prev = actual,
        }
    }
}

fn hedge_delay() -> Option<Duration> {
    if !hedging_enabled() || SEGMENT_SAMPLES.load(Ordering::Relaxed) < 4 {
        return None;
    }
    let ewma = SEGMENT_EWMA_MS.load(Ordering::Relaxed);
    if ewma == 0 {
        return None;
    }
    let ms = ewma.saturating_mul(3).clamp(1_200, 6_000);
    Some(Duration::from_millis(ms))
}

/// Parts of a simple VOD HLS playlist: optional fMP4 init segment + media segments,
/// concatenated in order they form the media file ffmpeg would demux.
#[derive(Debug, PartialEq)]
struct HlsParts {
    init: Option<String>,
    segments: Vec<String>,
}

/// Parse a media playlist. `Err` for anything outside the simple shape
/// (master playlist, encryption, byte-range segments, missing init URI, ...):
/// the caller then falls back to ffmpeg. Segment URLs must be https and on the
/// playlist's own host (SoundCloud's signed playlists satisfy both).
fn parse_hls_playlist(text: &str, base: &Url) -> Result<HlsParts> {
    let host = base.host_str().context("playlist URL without host")?;
    let resolve = |uri: &str| -> Result<String> {
        let u = base.join(uri).context("invalid segment URL in playlist")?;
        if u.scheme() != "https" || u.host_str() != Some(host) {
            bail!("segment URL outside the playlist host");
        }
        Ok(u.to_string())
    };
    let mut parts = HlsParts {
        init: None,
        segments: Vec::new(),
    };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            if rest.starts_with("EXT-X-STREAM-INF")
                || rest.starts_with("EXT-X-KEY")
                || rest.starts_with("EXT-X-BYTERANGE")
                || rest.starts_with("EXT-X-DISCONTINUITY")
            {
                bail!(
                    "unsupported HLS feature: {}",
                    rest.split(':').next().unwrap_or(rest)
                );
            }
            if let Some(map) = rest.strip_prefix("EXT-X-MAP:") {
                let uri = map
                    .split("URI=\"")
                    .nth(1)
                    .and_then(|s| s.split('"').next())
                    .context("EXT-X-MAP without URI")?;
                parts.init = Some(resolve(uri)?);
            }
            continue;
        }
        parts.segments.push(resolve(line)?);
        if parts.segments.len() > MAX_HLS_PARTS {
            bail!("playlist has too many segments");
        }
    }
    if parts.segments.is_empty() {
        bail!("playlist has no segments");
    }
    Ok(parts)
}

/// Parse `Content-Range: bytes <start>-<end>/<total>` (total may be `*` -> None).
fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes ")?.trim();
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((
        start.trim().parse().ok()?,
        end.trim().parse().ok()?,
        total.trim().parse().ok(),
    ))
}

/// GET one part with retries; verifies status, streamed size cap, and (for ranged) exact span.
async fn fetch_part(url: &str, range: Option<(u64, u64)>) -> Result<(Vec<u8>, Option<u64>)> {
    let expected_len = range.map(|(s, e)| (e - s + 1) as usize);
    let max_len = expected_len.unwrap_or(MAX_PART_BYTES).min(MAX_PART_BYTES);
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..SEGMENT_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(200 << attempt)).await;
        }
        let _slot = GLOBAL_MEDIA_SLOTS
            .acquire()
            .await
            .context("media slot semaphore closed")?;
        let t0 = Instant::now();
        let mut req = MEDIA_HTTP.get(url).timeout(SEGMENT_TIMEOUT);
        if let Some((s, e)) = range {
            req = req.header(reqwest::header::RANGE, format!("bytes={s}-{e}"));
        }
        let res: Result<(Vec<u8>, Option<u64>)> = async {
            let mut resp = req.send().await?.error_for_status()?;
            let total = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .and_then(|(_, _, t)| t);
            if let Some((s, e)) = range {
                if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                    bail!("server ignored Range request (HTTP {})", resp.status());
                }
                let cr = resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range)
                    .context("missing/invalid Content-Range")?;
                if (cr.0, cr.1) != (s, e) {
                    bail!(
                        "Content-Range mismatch: got {}-{}, wanted {s}-{e}",
                        cr.0,
                        cr.1
                    );
                }
            }
            if resp.content_length().is_some_and(|n| n > max_len as u64) {
                bail!("segment exceeds size cap");
            }
            let cap = resp
                .content_length()
                .map(|n| (n as usize).min(max_len))
                .or(expected_len)
                .unwrap_or(0);
            let mut buf = Vec::with_capacity(cap);
            while let Some(chunk) = resp.chunk().await? {
                if buf.len() + chunk.len() > max_len {
                    bail!("segment exceeds size cap");
                }
                buf.extend_from_slice(&chunk);
            }
            Ok((buf, total))
        }
        .await;
        drop(_slot);
        match res {
            Ok(v) => {
                if let Some((s, e)) = range
                    && v.0.len() as u64 != e + 1 - s
                {
                    last_err = Some(anyhow::anyhow!("short ranged response"));
                    continue;
                }
                record_segment_ms(t0.elapsed().as_millis() as u64);
                return Ok(v);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("segment fetch failed")))
}

/// Tail-latency hedged wrapper around `fetch_part`: if a segment takes longer
/// than 3× the running EWMA latency, launch a backup request on another socket
/// and take whichever finishes first, cancelling the slower one.
async fn fetch_part_hedged(url: &str, range: Option<(u64, u64)>) -> Result<(Vec<u8>, Option<u64>)> {
    let Some(delay) = hedge_delay() else {
        return fetch_part(url, range).await;
    };
    let primary = fetch_part(url, range);
    tokio::pin!(primary);
    tokio::select! {
        res = &mut primary => return res,
        _ = tokio::time::sleep(delay) => {}
    }
    let Ok(_hedge_permit) = HEDGE_SLOTS.try_acquire() else {
        return primary.await;
    };
    let backup = fetch_part(url, range);
    tokio::pin!(backup);
    tokio::select! {
        res = &mut primary => match res {
            Ok(v) => Ok(v),
            Err(_) => backup.await,
        },
        res = &mut backup => match res {
            Ok(v) => Ok(v),
            Err(_) => primary.await,
        },
    }
}

/// Download `url` (HLS playlist or progressive file) to `dest`, fetching
/// segments/chunks concurrently and writing strictly in order via a bounded
/// reorder buffer. On any error `dest` is removed and the caller is expected to
/// fall back to ffmpeg over the network.
pub async fn fetch_media(url: &str, dest: &Path, progress: impl Fn(f32) + Send) -> Result<()> {
    if !is_network(url) {
        bail!("not a network URL");
    }
    let result = fetch_media_inner(url, dest, &progress).await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(dest).await;
    } else {
        progress(1.0);
    }
    result
}

async fn fetch_media_inner(url: &str, dest: &Path, progress: &(impl Fn(f32) + Send)) -> Result<()> {
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }
    // SoundCloud's CDN rejects HEAD (405), so probe with GET:
    // - a `.m3u8` path is fetched as a playlist directly;
    // - anything else gets a 64 KiB Range probe. A 206 answer gives the total
    //   size AND the first 64 KiB (written immediately, zero wasted RTT); a 200
    //   answer means no Range support and is streamed straight to disk.
    let parsed = Url::parse(url).context("invalid media URL")?;
    if parsed.path().to_ascii_lowercase().ends_with(".m3u8") {
        let mut resp = MEDIA_HTTP
            .get(url)
            .timeout(SEGMENT_TIMEOUT)
            .send()
            .await?
            .error_for_status()?;
        let final_url = resp.url().clone();
        // Read with the cap enforced while streaming, not after loading all.
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if bytes.len() + chunk.len() > MAX_PLAYLIST_BYTES {
                bail!("playlist too large");
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8(bytes).context("playlist is not text")?;
        return fetch_hls(&text, &final_url, dest, progress).await;
    }
    let mut resp = MEDIA_HTTP
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes=0-{PROBE_RANGE_END}"))
        .timeout(SEGMENT_TIMEOUT)
        .send()
        .await?;
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ctype.contains("mpegurl") {
        bail!("HLS playlist at non-.m3u8 URL");
    }
    if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        let cr = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            .context("206 without a usable Content-Range")?;
        let total = cr.2.context("206 without total size")?;
        if cr.0 != 0 || cr.1 < cr.0 || cr.1 >= total || total == 0 || total > MAX_MEDIA_BYTES {
            bail!("unusable Content-Range {}-{}/{total}", cr.0, cr.1);
        }
        let expected = (cr.1 - cr.0 + 1) as usize;
        if expected > MAX_PART_BYTES {
            bail!("probe chunk exceeds size cap");
        }
        let mut first = Vec::with_capacity(expected);
        while let Some(chunk) = resp.chunk().await? {
            if first.len() + chunk.len() > expected {
                bail!("probe response exceeded Content-Range");
            }
            first.extend_from_slice(&chunk);
        }
        if first.len() != expected {
            bail!("short probe response ({} of {expected} bytes)", first.len());
        }
        fetch_ranged_from(url, first, total, dest, progress).await
    } else {
        let resp = resp.error_for_status()?;
        let total = resp.content_length().context("no usable length")?;
        stream_body(resp, total, dest, progress).await
    }
}

async fn fetch_hls(
    text: &str,
    base: &Url,
    dest: &Path,
    progress: &(impl Fn(f32) + Send),
) -> Result<()> {
    let parts = parse_hls_playlist(text, base)?;
    let mut urls: Vec<String> = Vec::with_capacity(parts.segments.len() + 1);
    if let Some(init) = &parts.init {
        urls.push(init.clone());
    }
    urls.extend(parts.segments);
    let total = urls.len() as f32;
    let conc = segment_concurrency();
    // Sliding-window backpressure: allows out-of-order completion (eliminating
    // head-of-line blocking) while bounding reorder-buffer memory to O(conc).
    let window = Arc::new(Semaphore::new(conc.saturating_mul(3).max(8)));

    let file = tokio::fs::File::create(dest).await?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let mut written: u64 = 0;
    let mut reorder: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
    let mut next_write: usize = 0;
    let mut done: usize = 0;

    let mut inflight = futures::stream::iter(urls.into_iter().enumerate())
        .map(|(idx, u)| {
            let window = window.clone();
            async move {
                let permit = window
                    .acquire_owned()
                    .await
                    .context("window semaphore closed")?;
                let (data, _) = fetch_part_hedged(&u, None).await?;
                // Transfer the permit until `next_write` flushes this segment.
                permit.forget();
                Ok::<(usize, Vec<u8>), anyhow::Error>((idx, data))
            }
        })
        .buffer_unordered(conc);

    while let Some(part) = inflight.next().await {
        let (idx, data) = part?;
        done += 1;
        progress(done as f32 / total);
        reorder.insert(idx, data);
        while let Some(buf) = reorder.remove(&next_write) {
            written += buf.len() as u64;
            if written > MAX_MEDIA_BYTES {
                bail!("media exceeds size cap");
            }
            writer.write_all(&buf).await?;
            next_write += 1;
            window.add_permits(1);
        }
    }
    writer.flush().await?;
    Ok(())
}

/// Progressive file with Range support (total and initial chunk already known
/// from the probe): write `first` and fetch the remainder concurrently out of
/// order, writing strictly in order via a reorder buffer.
async fn fetch_ranged_from(
    url: &str,
    first: Vec<u8>,
    total: u64,
    dest: &Path,
    progress: &(impl Fn(f32) + Send),
) -> Result<()> {
    if total == 0 || total > MAX_MEDIA_BYTES {
        bail!("unusable total size {total}");
    }
    let file = tokio::fs::File::create(dest).await?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    writer.write_all(&first).await?;
    let mut written = first.len() as u64;
    progress(written as f32 / total as f32);
    if written >= total {
        writer.flush().await?;
        if written != total {
            bail!("downloaded {written} of {total} bytes");
        }
        return Ok(());
    }

    let remaining = total - written;
    let url = url.to_string();
    let conc = segment_concurrency();
    // Aim for ~512 KiB–1 MiB chunks, bounded by `conc` so small files don't
    // spawn tiny requests while larger files saturate the pool.
    let n_chunks = conc
        .min(((remaining - 1) / (512 * 1024) + 1) as usize)
        .max(1);
    let chunk = remaining.div_ceil(n_chunks as u64).max(1);
    let offset = written;
    let ranges: Vec<(usize, u64, u64)> = (0..n_chunks)
        .map(|i| {
            let s = offset + i as u64 * chunk;
            let e = (offset + (i as u64 + 1) * chunk - 1).min(total - 1);
            (i, s, e)
        })
        .filter(|(_, s, e)| s <= e)
        .collect();

    let mut reorder: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
    let mut next_write: usize = 0;
    let mut downloaded = written;

    let mut inflight = futures::stream::iter(ranges)
        .map(|(idx, s, e)| {
            let url = url.clone();
            async move {
                let (b, t) = fetch_part_hedged(&url, Some((s, e))).await?;
                if t.is_some_and(|t| t != total) {
                    bail!("total size changed between chunks");
                }
                Ok::<(usize, Vec<u8>), anyhow::Error>((idx, b))
            }
        })
        .buffer_unordered(conc);

    while let Some(part) = inflight.next().await {
        let (idx, data) = part?;
        downloaded += data.len() as u64;
        progress(downloaded as f32 / total as f32);
        reorder.insert(idx, data);
        while let Some(buf) = reorder.remove(&next_write) {
            writer.write_all(&buf).await?;
            written += buf.len() as u64;
            next_write += 1;
        }
    }
    writer.flush().await?;
    if written != total {
        bail!("downloaded {written} of {total} bytes");
    }
    Ok(())
}

/// No Range support: stream the (already in-flight probe) response to disk,
/// honouring the size cap while streaming and verifying the byte count.
async fn stream_body(
    mut resp: reqwest::Response,
    total: u64,
    dest: &Path,
    progress: &(impl Fn(f32) + Send),
) -> Result<()> {
    if total == 0 || total > MAX_MEDIA_BYTES {
        bail!("unusable total size {total}");
    }
    let file = tokio::fs::File::create(dest).await?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let mut written: u64 = 0;
    while let Some(chunk) = resp.chunk().await? {
        written += chunk.len() as u64;
        if written > MAX_MEDIA_BYTES {
            bail!("media exceeds size cap");
        }
        writer.write_all(&chunk).await?;
        progress(written as f32 / total as f32);
    }
    writer.flush().await?;
    if written != total {
        bail!("downloaded {written} of {total} bytes");
    }
    Ok(())
}

pub async fn run(
    spec: &DownloadSpec,
    ffmpeg: &str,
    progress: impl Fn(f32) + Send,
) -> Result<PathBuf> {
    let ext = output_extension(spec.codec, spec.convert_mp3);
    if let Some(parent) = spec.out_stem.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("could not create {}", parent.display()))?;
    }

    let mut part_guard = TempFileGuard::new(unique_part_path(&spec.out_stem, ext));

    let mut spec_now = spec.clone();
    // Fetch remote artwork ourselves: ffmpeg's image2 demuxer cannot read images from
    // servers that omit Content-Length (SoundCloud's CDN) and sees them as 0x0.
    let mut _cover_guard: Option<TempFileGuard> = None;
    spec_now.cover_url = match spec.cover_url.as_deref() {
        _ if ext == "opus" => None,
        Some(url) if is_network(url) => {
            let tmp = fetch_cover(url, part_guard.path()).await;
            let s = tmp.as_ref().map(|p| p.to_string_lossy().into_owned());
            _cover_guard = tmp.map(TempFileGuard::new);
            s
        }
        other => other.map(str::to_string),
    };
    let result = loop {
        let args = build_ffmpeg_args(&spec_now, part_guard.path());
        match run_ffmpeg(ffmpeg, &args, spec_now.duration_ms, &progress).await {
            Ok(()) => break Ok(()),
            // Artwork is optional and the most fragile input (404, odd formats, missing
            // dimensions...), so any failure with a cover gets one retry without it.
            // If the audio itself is broken, the second attempt reports that.
            Err(_) if spec_now.cover_url.is_some() => spec_now.cover_url = None,
            Err(e) => break Err(e),
        }
    };
    drop(_cover_guard);
    result?;

    let final_path = finalize_unique(part_guard.path(), &spec.out_stem, ext).await?;
    part_guard.disarm();
    progress(1.0);
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(codec: Codec, convert: bool, cover: bool) -> DownloadSpec {
        DownloadSpec {
            input_url: "https://cf-hls-media.sndcdn.com/playlist.m3u8".into(),
            codec,
            convert_mp3: convert,
            cover_url: cover.then(|| "https://i1.sndcdn.com/artworks-x-t500x500.jpg".into()),
            tags: vec![
                ("title".into(), "My / Title".into()),
                ("artist".into(), "Artist".into()),
                ("album".into(), "Set".into()),
                ("track".into(), "4".into()),
            ],
            duration_ms: Some(10_000),
            out_stem: PathBuf::from("/music/x"),
        }
    }

    fn has_seq(args: &[String], seq: &[&str]) -> bool {
        args.windows(seq.len())
            .any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
    }

    #[test]
    fn extensions() {
        assert_eq!(output_extension(Codec::Aac, false), "m4a");
        assert_eq!(output_extension(Codec::Opus, false), "opus");
        assert_eq!(output_extension(Codec::Mp3, false), "mp3");
        assert_eq!(output_extension(Codec::Opus, true), "mp3");
        assert_eq!(output_extension(Codec::Aac, true), "mp3");
    }

    #[test]
    fn args_aac_with_cover() {
        let out = PathBuf::from("/music/x.m4a.part");
        let a = build_ffmpeg_args(&spec(Codec::Aac, false, true), &out);
        assert_eq!(
            &a[..5],
            ["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]
        );
        assert!(has_seq(
            &a,
            &["-reconnect", "1", "-reconnect_streamed", "1"]
        ));
        assert!(has_seq(
            &a,
            &["-i", "https://i1.sndcdn.com/artworks-x-t500x500.jpg"]
        ));
        assert!(has_seq(
            &a,
            &[
                "-map", "0:a:0", "-map", "1:v:0", "-c:v", "mjpeg", "-q:v", "2"
            ]
        ));
        assert!(has_seq(&a, &["-disposition:v:0", "attached_pic"]));
        assert!(has_seq(&a, &["-c:a", "copy", "-bsf:a", "aac_adtstoasc"]));
        assert!(!a.contains(&"-id3v2_version".to_string()));
        assert!(has_seq(&a, &["-metadata", "title=My / Title"]));
        assert!(has_seq(&a, &["-metadata", "artist=Artist"]));
        assert!(has_seq(&a, &["-metadata", "album=Set"]));
        assert!(has_seq(&a, &["-metadata", "track=4"]));
        assert!(has_seq(&a, &["-map_metadata", "-1"]));
        assert!(has_seq(
            &a,
            &["-progress", "pipe:1", "-nostats", "-f", "ipod"]
        ));
        assert_eq!(a.last().unwrap(), "/music/x.m4a.part");
    }

    #[test]
    fn args_mp3_copy_with_cover() {
        let a = build_ffmpeg_args(&spec(Codec::Mp3, false, true), Path::new("o.mp3.part"));
        assert!(has_seq(&a, &["-id3v2_version", "3"]));
        assert!(has_seq(&a, &["-c:a", "copy"]));
        assert!(!a.contains(&"-bsf:a".to_string()));
        assert!(has_seq(&a, &["-f", "mp3"]));
    }

    #[test]
    fn args_convert() {
        let a = build_ffmpeg_args(&spec(Codec::Opus, true, true), Path::new("o.mp3.part"));
        assert!(has_seq(&a, &["-c:a", "libmp3lame", "-q:a", "0"]));
        assert!(has_seq(&a, &["-map", "1:v:0"]));
        assert!(has_seq(&a, &["-id3v2_version", "3"]));
        assert!(has_seq(&a, &["-f", "mp3"]));
        assert!(!a.contains(&"-bsf:a".to_string()));
    }

    #[test]
    fn args_opus_skips_cover() {
        let mut s = spec(Codec::Opus, false, true);
        s.tags.retain(|(k, _)| k != "album" && k != "track");
        s.input_url = "/tmp/local.opus".into();
        let a = build_ffmpeg_args(&s, Path::new("o.opus.part"));
        assert_eq!(a.iter().filter(|x| *x == "-i").count(), 1);
        assert!(!a.contains(&"1:v:0".to_string()));
        assert!(!a.contains(&"-reconnect".to_string()));
        assert!(
            !a.iter()
                .any(|x| x.starts_with("album=") || x.starts_with("track="))
        );
        assert!(has_seq(
            &a,
            &["-c:a", "copy", "-map_metadata", "-1", "-metadata"]
        ));
        assert!(has_seq(&a, &["-f", "opus"]));
    }

    #[test]
    fn progress_parsing() {
        let d = Some(10_000);
        assert_eq!(parse_progress_line("out_time_us=5000000", d), Some(0.5));
        assert_eq!(parse_progress_line("out_time_ms=2500000", d), Some(0.25));
        assert_eq!(parse_progress_line("out_time_us=99000000", d), Some(1.0));
        assert_eq!(parse_progress_line("out_time_us=N/A", d), None);
        assert_eq!(parse_progress_line("out_time_us=-5", d), Some(0.0));
        assert_eq!(parse_progress_line("out_time_us=5000000", None), None);
        assert_eq!(parse_progress_line("out_time=00:00:05.000000", d), None);
        assert_eq!(parse_progress_line("progress=continue", d), None);
        assert_eq!(parse_progress_line("progress=end", None), Some(1.0));
        assert_eq!(parse_progress_line("garbage", d), None);
    }

    #[test]
    fn unique_paths() {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/b/test-tmp/download/unique");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stem = dir.join("A - B");
        assert_eq!(unique_path(&stem, "mp3"), dir.join("A - B.mp3"));
        std::fs::write(dir.join("A - B.mp3"), b"").unwrap();
        assert_eq!(unique_path(&stem, "mp3"), dir.join("A - B (1).mp3"));
        std::fs::write(dir.join("A - B (1).mp3"), b"").unwrap();
        assert_eq!(unique_path(&stem, "mp3"), dir.join("A - B (2).mp3"));
    }

    #[tokio::test]
    async fn finalize_unique_never_overwrites() {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/b/test-tmp/download/finalize");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stem = dir.join("Track");

        let p1 = unique_part_path(&stem, "m4a");
        let p2 = unique_part_path(&stem, "m4a");
        assert_ne!(p1, p2);
        std::fs::write(&p1, b"first").unwrap();
        std::fs::write(&p2, b"second").unwrap();

        let f1 = finalize_unique(&p1, &stem, "m4a").await.unwrap();
        let f2 = finalize_unique(&p2, &stem, "m4a").await.unwrap();
        assert_eq!(f1, dir.join("Track.m4a"));
        assert_eq!(f2, dir.join("Track (1).m4a"));
        assert_eq!(std::fs::read(&f1).unwrap(), b"first");
        assert_eq!(std::fs::read(&f2).unwrap(), b"second");
        assert!(!p1.exists() && !p2.exists());
    }

    #[test]
    fn temp_file_guard_cleans_up_unless_disarmed() {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/b/test-tmp/download/guard");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p1 = dir.join("drop_me.part");
        std::fs::write(&p1, b"x").unwrap();
        {
            let _g = TempFileGuard::new(p1.clone());
        }
        assert!(!p1.exists());

        let p2 = dir.join("keep_me.part");
        std::fs::write(&p2, b"x").unwrap();
        {
            let mut g = TempFileGuard::new(p2.clone());
            g.disarm();
        }
        assert!(p2.exists());
    }

    #[test]
    fn ffmpeg_path_guards_leading_dash() {
        assert_eq!(safe_ffmpeg_path("-weird.m4a"), "./-weird.m4a");
        assert_eq!(safe_ffmpeg_path("/tmp/-weird.m4a"), "/tmp/-weird.m4a");
        assert_eq!(
            safe_ffmpeg_path("https://example.com/-a"),
            "https://example.com/-a"
        );
    }

    #[test]
    fn hls_playlist_parsing() {
        let base: Url = "https://cdn.example.com/a/b/playlist.m3u8?sig=1"
            .parse()
            .unwrap();
        let text = "#EXTM3U\n#EXT-X-VERSION:7\n\
            #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:10,\nseg0.m4s\n\
            #EXTINF:10,\nhttps://cdn.example.com/a/b/seg1.m4s?x=2\n#EXT-X-ENDLIST\n";
        let p = parse_hls_playlist(text, &base).unwrap();
        assert_eq!(
            p.init.as_deref(),
            Some("https://cdn.example.com/a/b/init.mp4")
        );
        assert_eq!(p.segments.len(), 2);
        assert_eq!(p.segments[0], "https://cdn.example.com/a/b/seg0.m4s");
        assert_eq!(p.segments[1], "https://cdn.example.com/a/b/seg1.m4s?x=2");

        // Anything unusual must fall back to ffmpeg, not be half-parsed.
        for bad in [
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\nseg.m4s\n",
            "#EXTM3U\n#EXT-X-BYTERANGE:100@0\nseg.m4s\n",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n",
            "#EXTM3U\n#EXT-X-DISCONTINUITY\nseg.m4s\n",
            "#EXTM3U\nhttps://other.example.com/seg.m4s\n",
            "#EXTM3U\nhttp://cdn.example.com/seg.m4s\n",
            "#EXTM3U\n#EXT-X-ENDLIST\n",
        ] {
            assert!(parse_hls_playlist(bad, &base).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn content_range_parsing() {
        assert_eq!(
            parse_content_range("bytes 0-99/202200"),
            Some((0, 99, Some(202200)))
        );
        assert_eq!(parse_content_range("bytes 5-5/*"), Some((5, 5, None)));
        assert_eq!(parse_content_range("bytes abc"), None);
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }

    #[test]
    fn image_magic() {
        assert_eq!(image_extension(&[0xFF, 0xD8, 0xFF, 0xE0, 0]), Some("jpg"));
        assert_eq!(image_extension(b"\x89PNG\r\n\x1a\n"), Some("png"));
        assert_eq!(image_extension(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(image_extension(b"\0\0\0\x1cftypavif"), Some("avif"));
        assert_eq!(image_extension(b"<html>not found</html>"), None);
        assert_eq!(image_extension(b""), None);
    }

    /// SoundCloud's image CDN sends no Content-Length, which made ffmpeg read the
    /// artwork as 0x0. Needs network + ffmpeg: `cargo test -- --ignored cdn_cover`.
    #[tokio::test]
    #[ignore = "needs network and ffmpeg"]
    async fn cdn_cover_is_embedded() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp/cdn_cover");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.m4a");
        let st = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "sine=d=1", "-c:a", "aac"])
            .arg(&input)
            .status()
            .unwrap();
        assert!(st.success());
        let spec = DownloadSpec {
            input_url: input.to_string_lossy().into_owned(),
            codec: Codec::Aac,
            convert_mp3: false,
            cover_url: Some(
                "https://i1.sndcdn.com/artworks-2dsGsvkPytF773PW-vzenGA-t500x500.jpg".into(),
            ),
            tags: vec![("title".into(), "t".into())],
            duration_ms: Some(1000),
            out_stem: dir.join("out"),
        };
        let p = run(&spec, "ffmpeg", |_| {}).await.unwrap();
        let probe = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v", "-show_entries"])
            .args([
                "stream=width,height:stream_disposition=attached_pic",
                "-of",
                "csv=p=0",
            ])
            .arg(&p)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&probe.stdout).trim(), "500,500,1");
        // The temporary cover file is cleaned up.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".cover."))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn error_message_cleanup() {
        let stderr = "[ipod @ 0x55bbf7406e40] dimensions not set\n\
            [out#0/ipod @ 0x55bbf7406e41] Could not write header (incorrect codec parameters ?): Invalid argument\n\
            [out#0/ipod @ 0x55bbf7406e41] Could not write header (incorrect codec parameters ?): Invalid argument\n\n";
        assert_eq!(
            ffmpeg_error_message(stderr).unwrap(),
            "dimensions not set | Could not write header (incorrect codec parameters ?): Invalid argument"
        );
        assert_eq!(ffmpeg_error_message(" \n"), None);
    }

    /// `fetch_media` against a loopback HTTP server: ranged (206) and
    /// range-ignoring (200) progressive files must both arrive byte-exact.
    /// Ignored because it binds a socket: `cargo test -- --ignored fetch_media_loopback`.
    #[tokio::test]
    #[ignore = "needs loopback socket"]
    async fn fetch_media_loopback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn({
            let payload = payload.clone();
            async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        return;
                    };
                    let payload = payload.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let norange = req.contains("/norange.mp3");
                        let range = req.lines().find_map(|l| {
                            let v = l.to_ascii_lowercase();
                            let v = v.strip_prefix("range: bytes=")?.trim();
                            let (a, b) = v.split_once('-')?;
                            let b: String = b.chars().take_while(|c| c.is_ascii_digit()).collect();
                            Some((a.trim().parse().ok()?, b.parse().ok()?))
                        });
                        let (status, body, extra) = match range.filter(|_| !norange) {
                            Some((s, e)) if e < payload.len() => (
                                "206 Partial Content",
                                &payload[s..=e],
                                format!("Content-Range: bytes {s}-{e}/{}\r\n", payload.len()),
                            ),
                            _ => ("200 OK", &payload[..], String::new()),
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Type: audio/mpeg\r\n{extra}\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    });
                }
            }
        });

        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp/fetch-media");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["file.mp3", "norange.mp3"] {
            let dest = dir.join(name);
            fetch_media(&format!("http://{addr}/{name}"), &dest, |_| {})
                .await
                .unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), payload, "{name}");
        }
        server.abort();
    }

    /// End-to-end with real ffmpeg on locally generated input (no network).
    #[tokio::test]
    #[ignore = "needs ffmpeg"]
    async fn run_real_ffmpeg() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/b/test-tmp/download/run");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.m4a");
        let cover = dir.join("cover.jpg");
        let cover_webp = dir.join("cover.webp");
        for args in [
            vec![
                "-f",
                "lavfi",
                "-i",
                "sine=d=3",
                "-c:a",
                "aac",
                input.to_str().unwrap(),
            ],
            vec![
                "-f",
                "lavfi",
                "-i",
                "testsrc=s=64x64",
                "-frames:v",
                "1",
                cover.to_str().unwrap(),
            ],
            vec![
                "-f",
                "lavfi",
                "-i",
                "testsrc=s=64x64",
                "-frames:v",
                "1",
                "-c:v",
                "libwebp",
                cover_webp.to_str().unwrap(),
            ],
        ] {
            let st = std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-y"])
                .args(args)
                .status()
                .unwrap();
            assert!(st.success());
        }

        let mut s = DownloadSpec {
            input_url: input.to_string_lossy().into_owned(),
            codec: Codec::Aac,
            convert_mp3: false,
            cover_url: Some(cover.to_string_lossy().into_owned()),
            tags: vec![
                ("title".into(), "Title".into()),
                ("artist".into(), "Artist".into()),
                ("album".into(), "Album".into()),
                ("track".into(), "1/9".into()),
                ("date".into(), "2003-06-02".into()),
                ("genre".into(), "Electronic".into()),
            ],
            duration_ms: Some(3000),
            out_stem: dir.join("out/Artist - Title"),
        };
        let seen = std::sync::Mutex::new(Vec::new());
        let p = run(&s, "ffmpeg", |p| seen.lock().unwrap().push(p))
            .await
            .unwrap();
        assert_eq!(p, dir.join("out/Artist - Title.m4a"));
        assert!(p.exists());
        assert!(!part_path(&p).exists());
        assert_eq!(*seen.lock().unwrap().last().unwrap(), 1.0);

        // A WebP cover (rejected by the mp4 muxer as-is) is converted to JPEG and embedded.
        s.cover_url = Some(cover_webp.to_string_lossy().into_owned());
        s.out_stem = dir.join("out/webp");
        let pw = run(&s, "ffmpeg", |_| {}).await.unwrap();
        let probe = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v", "-show_entries"])
            .args([
                "stream=codec_name:stream_disposition=attached_pic",
                "-of",
                "csv=p=0",
            ])
            .arg(&pw)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&probe.stdout).trim(), "mjpeg,1");
        s.cover_url = Some(cover.to_string_lossy().into_owned());
        s.out_stem = dir.join("out/Artist - Title");

        // Same name again -> " (1)"; broken cover -> retried without cover; convert to mp3.
        let p2 = run(&s, "ffmpeg", |_| {}).await.unwrap();
        assert_eq!(p2, dir.join("out/Artist - Title (1).m4a"));
        s.cover_url = Some(dir.join("missing.jpg").to_string_lossy().into_owned());
        s.convert_mp3 = true;
        let p3 = run(&s, "ffmpeg", |_| {}).await.unwrap();
        assert_eq!(p3, dir.join("out/Artist - Title.mp3"));

        // Broken input -> error with ffmpeg's message, no leftovers.
        s.input_url = dir.join("nope.m4a").to_string_lossy().into_owned();
        let err = run(&s, "ffmpeg", |_| {}).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("ffmpeg exited"), "{msg}");
        assert!(msg.contains("No such file"), "{msg}");
        assert!(!dir.join("out/Artist - Title (1).mp3.part").exists());
    }
}

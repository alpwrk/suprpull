# suprpull

A terminal UI for downloading SoundCloud tracks and sets.

## Install

You need Rust 1.89 or newer ([rustup.rs](https://rustup.rs)) and `ffmpeg` in `$PATH`
(or set `ffmpeg_path` in the config). Everything is installed to `~/.local/bin`, no root needed.

### Quick install

```sh
curl -fsSL https://raw.githubusercontent.com/alpwrk/suprpull/main/install.sh | sh
```

### From a clone

```sh
git clone https://github.com/alpwrk/suprpull.git
cd suprpull
./install.sh
```

To update later, run `git pull && ./install.sh` in the clone, or rerun the quick install.

If `~/.local/bin` is not in your `$PATH`, the script says so; add
`export PATH="$HOME/.local/bin:$PATH"` to your shell profile.

### Uninstall

```sh
curl -fsSL https://raw.githubusercontent.com/alpwrk/suprpull/main/install.sh | sh -s -- --uninstall
```

or `./install.sh --uninstall` in the clone. Config, history and cache are kept.

## Usage

Run `suprpull` (or `cargo run --release` in the clone).

Paste a link and press Enter, then choose a format in the popup.

For scripts/benchmarks there is a non-interactive mode using the same
pipeline as the TUI:

```sh
suprpull --cli <url> [--out DIR] [--format best|aac|opus|mp3|convert_mp3]
                     [--concurrency N] [--no-metadata]
```

`SUPRPULL_SEGMENT_CONCURRENCY` (1–64, default 16) tunes how many HLS
segments / file chunks of one track are fetched in parallel over persistent
HTTP/1.1 connections (up to 64 globally); `SUPRPULL_NO_HEDGE=1` disables
tail-latency backup requests; `SUPRPULL_HTTP2=1` switches the media pool back
to HTTP/2; `SUPRPULL_DEBUG=1` prints when a track falls back to the plain
ffmpeg fetch. See [BENCHMARKS.md](BENCHMARKS.md) for before/after
measurements.

| Key | Action |
|---|---|
| `Enter` | resolve link / confirm format |
| `Tab` | switch focus between input and list |
| `1` / `2` (list) or `F1` / `F2` | queue / history tab |
| `↑` `↓` `j` `k` | move selection |
| `d` | remove job |
| `r` | retry failed job |
| `o` | open folder |
| `q` (empty input or list) | quit |
| `Esc` | clear input / close popup |

## How it works

1. Scrapes the public web `client_id` from soundcloud.com's JS bundles and caches it
   (refreshed when `__sc_version` changes or the API answers 401/403).
2. Resolves the link via `api-v2.soundcloud.com/resolve` (short links, private links and sets work).
   Set tracks that arrive as stubs are loaded via `/tracks?ids=`.
3. Skips tracks that are region-blocked or only available as a Go+ preview.
4. Picks a transcoding (AAC, Opus or MP3) and requests the signed stream URL. The
   media is then fetched download-manager style — HLS segments or byte ranges of a
   progressive file in parallel (bounded), written in order — while the MusicBrainz
   lookup runs concurrently; ffmpeg finally remuxes/tags the local file with
   title/artist/album/track number and cover art. Anything the fast fetcher does
   not recognise (encrypted playlists, byte-range segments, cross-host URLs, …)
   falls back to ffmpeg fetching over the network as before.

## Metadata

Every file is tagged with title, artist, genre, date and cover from SoundCloud, plus
`publisher_metadata` when the uploader provides it (real artist, album, ISRC, composer, ℗ line, label).

With `metadata_lookup = true` (default), suprpull also asks [MusicBrainz](https://musicbrainz.org):
by ISRC first, otherwise by artist and title (promo noise like `[FREE DL]` is stripped, and
`Artist - Title` uploads are split). A match is only applied when it is certain: same title and
artist, search score ≥ 90 and at most 3 s length difference. It then adds album, album artist,
track number, original release date, MusicBrainz ids and the cover from the Cover Art Archive.
Requests are limited to one per second, as MusicBrainz asks. When a set is downloaded, the set
stays the album and keeps its cover, so all files belong together.

| Tag | m4a | opus | mp3 |
|---|---|---|---|
| title, artist, album, album artist, track, date, genre, composer, copyright | ✔ | ✔ | ✔ |
| cover | ✔ | – | ✔ |
| label, ISRC, MusicBrainz ids | – | ✔ | ✔ |

## Files

| File | Path |
|---|---|
| Config | `~/.config/suprpull/config.toml` (created on first start) |
| History | `~/.local/share/suprpull/history.jsonl` |
| client_id cache | `~/.cache/suprpull/client_id.json` |
| Downloads | `~/Music/suprpull/` by default |

Config keys: `output_dir`, `default_format` (`best`, `aac`, `opus`, `mp3`, `convert_mp3`),
`concurrency` (1–8), `ffmpeg_path`, `metadata_lookup` (true/false), `musicbrainz_contact`
(optional URL or e-mail for the MusicBrainz User-Agent).

## Disclaimer

This uses SoundCloud's unofficial web API, which is against SoundCloud's terms of use.
Use it only for personal use and for content you are allowed to download.

## License

MIT, see [LICENSE](LICENSE).

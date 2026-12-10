# Download-speed benchmarks

Measured 2026-12-10 against <https://soundcloud.com/kwjb/sets/war>
(11 tracks, all AAC-HLS fMP4, 48,457,267 bytes total) into a demo folder,
using the `--cli` mode (same resolve/queue/download pipeline as the TUI).
Hardware/network vary; the CDN throttles per connection and its aggregate
throughput fluctuates several-fold between runs, so headline numbers are
**interleaved A/B rounds** (before/after alternating), not single runs.

## What changed

Before: each job serially (1) waited for the rate-limited MusicBrainz lookup
(~1.1 s/request, held across the request), then (2) fetched a signed stream
URL, then (3) let ffmpeg fetch the HLS playlist **sequentially over one
connection**, re-downloading the same set artwork per track.

After:

- The stream URL is fetched first; MusicBrainz enrichment and the media
  download then run **concurrently** (MusicBrainz' 1 req/s etiquette is
  unchanged — it is simply off the download's critical path).
- The media itself is fetched download-manager style: HLS init+segments (or
  ranged chunks of a progressive file) are fetched with bounded parallelism
  (8 in flight per track, `SUPRPULL_SEGMENT_CONCURRENCY` overrides, clamped
  1–32) and written strictly in order. ffmpeg then only remuxes/tags the
  local file (~0.1 s/track).
- Anything outside the simple, verified shape (encrypted/master playlists,
  byte-range segments, cross-host or non-https segment URLs, sizes above
  caps, Range mismatches, …) aborts the fast path and falls back to the
  original ffmpeg-over-the-network fetch. Retries are bounded (3/segment).
- Artwork is fetched once per URL and cached (bounded); playlist-stub
  hydration fetches its chunks concurrently; the ffmpeg fallback gained
  `-rw_timeout` so a stalled connection aborts instead of hanging.

## Results (download phase, seconds; lower is better)

Full playlist, default settings (metadata lookup on, concurrency 3):

| run | before | after |
|---|---|---|
| first pair of runs | 43.80 | 25.86 |
| interleaved round 1 | 55.02 | 47.04 |
| interleaved round 2 | 67.64 | 40.50 |
| interleaved mean | 61.33 | 43.77 (**1.40×**) |

Full playlist, `--no-metadata`, 3 interleaved rounds: before 28.83 / 32.99 /
24.91 (mean 28.91) vs after 25.69 / 24.94 / 18.57 (mean 23.07, **1.25×**;
the after build won every round). With metadata lookup the win is larger
because enrichment no longer serialises in front of each download:
the before build spent ~10 s of the first default run on it.

Single song (335 s track, 6.8 MB, no metadata), 3 interleaved rounds:
before 7.72 / 7.28 / 6.08 (mean 7.03) vs after 4.77 / 4.30 / 4.51
(mean 4.53, **1.55×**). 16-way segment parallelism (4.33 mean) was within
noise of 8-way, so 8 is the default (≤24 concurrent connections at the
default job concurrency of 3).

Exploratory protocol probes (single track, direct ffmpeg vs fetching the
playlist's segments concurrently in Python): ffmpeg sequential 9.56 s
(0.71 MB/s); `-http_multiple 1` 9.26 s (no gain — already automatic in
ffmpeg 9.1); concurrent segment fetch 8-way 5.23 s + 0.13 s local remux,
16-way 3.62 s + remux. The CDN rejects `HEAD` (405), so the fast path probes
with GET (`Range: bytes=0-0` for progressive files).

## Correctness of the fast path

All 11 playlist files produced by the optimized build match the original
build's files in byte size and ffprobe duration; tags and the 500×500
attached cover are present; decoded-audio MD5 (`ffmpeg -f md5`) is identical
for spot-checked tracks (container bytes differ by 2 muxer timestamp bytes).
`convert_mp3` through the fast path was verified end-to-end. Unit tests
cover the HLS parser's rejection cases and `Content-Range` parsing; a
loopback integration test covers ranged and non-ranged progressive fetches
(`cargo test -- --ignored fetch_media_loopback`), and the existing
real-ffmpeg tests still pass.

## Reproducing

```sh
cargo build --release
./target/release/suprpull --cli https://soundcloud.com/kwjb/sets/war --out /tmp/opencode/suprpull-demo
# variants: --no-metadata, --concurrency 1, --format convert_mp3,
#           SUPRPULL_SEGMENT_CONCURRENCY=16, SUPRPULL_DEBUG=1 (prints fallbacks)
```

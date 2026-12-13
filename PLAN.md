# Performance, Quality & Stability Improvement Plan

Branch: `perf-quality-stability` (worktree `.claude/worktrees/perf-quality-stability`)  
Base commit: `2296b0d` (`main`)

## Working Rules
- Implement one logical improvement at a time.
- Add or update unit/integration tests for every change.
- Run `cargo test --workspace` and `cargo clippy --workspace --all-targets` before every commit.
- For performance or compression/quality changes, run `cargo harness` against baseline measurements and commit only verified improvements (or revert/skip if measurements show no gain or a regression).
- Never break wire compatibility with protocol v2 (existing fixtures in `fixtures/proto/*.bin` must stay green).

## Baseline Measurements

- `cargo test --workspace`: pass (0 failures)
- `cargo clippy --workspace --all-targets -- -D warnings`: pass (0 warnings)
- `cargo harness --only game-1440p60 --jpeg-quality 90 --seconds 5 --load 0 --check` (localhost):
  `60.0 fps | latency p50 2.3 / p95 4.8 ms | encode/decode 1.2 / 0.5 ms | 492 Mbit/s | CPU 7.1% | Min PSNR 37.1 dB | 0 missing | audio 234/234 exact (p95 0.2 ms)`
- `cargo harness --only game-1440p60 --jpeg-quality 90 --link 940 --seconds 5 --load 0 --check` (940 Mbit/s):
  `60.0 fps | latency p50 9.8 / p95 10.0 ms | encode/decode 0.6 / 0.1 ms | 492 Mbit/s | CPU 8.0% | Min PSNR 37.1 dB | 0 missing | audio 234/234 exact (p95 8.4 ms)`

---

## Phase 1 — Stability & Reliability

- [x] **1.1 Probe already-loaded FFmpeg before loading from disk** (`crates/media/src/ffmpeg.rs`)
  - Check already-loaded libraries in the host process (`RTLD_NOLOAD` on Unix, `GetModuleHandleW` on Windows) for all supported versions before falling back to disk paths. Prevents loading FFmpeg 7 into an OBS 33 (FFmpeg 8) process when both exist on the machine.
- [x] **1.2 Mid-stream hardware decode recovery & software fallback** (`crates/media/src/video.rs`, `crates/engine/src/receiver/video.rs`)
  - Allow `VideoDecoder` to recover after a GPU driver reset, sleep/wake, or mid-stream format/HDR change (`frames_out > 0`) by reopening the hardware decoder once and falling back to software on repeated keyframe decode failures instead of requesting keyframes forever.
- [x] **1.3 Hardware encoder fallback on `initialize_encoders()` failure** (`crates/plugin/src/encoding.rs`)
  - When "Automatic" encoder selection is used and the first preferred hardware encoder fails `create`/`initialize_encoders()`, iterate through remaining compatible encoders in `PREFERRED` (and finally any compatible encoder) before giving up.
- [x] **1.4 Resilient `Pacer` panic recovery** (`crates/engine/src/pacer.rs`)
  - Wrap `run(&shared)` in a restart loop (honoring `queue.stop`, matching Decision D7) so a single panic doesn't permanently freeze video for the source's lifetime.
- [x] **1.5 Eliminate detached connect/probe threads in `race()` and `Attempt::start()`** (`crates/engine/src/receiver.rs`)
  - Replace up to 32 detached `teleport-connect` / `teleport-try` threads per attempt with non-blocking `socket2` sockets polled on the existing thread (`poll` / `WSAPoll`), eliminating detached threads that can outlive `Receiver::drop` / plugin unload and reducing thread churn during periodic Wi-Fi→wired checks.
- [x] **1.6 Remove real-time OBS thread lock contention on `Sender::push_video` / `push_audio`** (`crates/engine/src/sender.rs`)
  - Track active video receiver count and audio track mask with atomics for zero-lock fast-path early return, and switch `conns` from `Mutex<Vec<Arc<Conn>>>` to `RwLock<Vec<Arc<Conn>>>` so real-time audio/video pushes don't block each other or UI snapshots.
- [x] **1.7 `MainReadback` dynamic unsupported-format fallback & `CONVERTER` cleanup** (`crates/obs/src/readback.rs`, `crates/plugin/src/program.rs`, `crates/plugin/src/lib.rs`)
  - Signal fallback to `RawCanvasOutput` if OBS switches to a non-8-bit/HDR canvas while `MainReadback` is running; clean up cached `CONVERTER` on `obs_module_unload`; also subscribe to main `video_reset` where appropriate.
- [x] **1.8 Audio timeline & receiver read-path hardening** (`crates/engine/src/audio_timeline.rs`, `crates/plugin/src/receiver.rs`)
  - Audit and tighten `MixerWatch` / `AudioTimeline` snapshot consistency and verify all virtual-time simulation tests pass (`cargo harness --simulate`).

---

## Phase 2 — Performance

- [x] **2.1 `MainReadback`: cache scale shader params & auto-tune `map_after`** (`crates/obs/src/readback.rs`)
  - Cache `Draw`/`image`/`base_dimension`/`base_dimension_i` pointers per scale effect instead of querying them every frame inside OBS's render callback.
  - Add bounded adaptive adjustment of `map_after` (or measure and keep safe defaults) when `held` exceeds threshold.
- [x] **2.2 Network & framing hot path** (`crates/proto/src/secure.rs`, `crates/engine/src/sender.rs`, `crates/engine/src/util.rs`)
  - Kept `READ_BUFFER = 8 KiB` (verified 64 KiB caused `BufReader` double-copies on 20 KiB strips; 8 KiB bypasses `BufReader` cleanly).
  - Implemented zero-copy `write_vectored` batching in `Conn::write_loop` + `SecureWriter::write_vectored` Noise chunk packing (no extra wait when queue has 1 item).
  - Replaced 50 ms `accept_loop` sleep polling with `poll_accept` (`poll`/`WSAPoll`) to eliminate 0–50 ms connect/failover jitter.
- [x] **2.3 Avoid double `proto::encode_video` for GOP cache & eliminate immediate-mode H.264/HEVC `OwnedFrame` copy** (`crates/proto/src/frame.rs`, `crates/engine/src/sender.rs`, `crates/engine/src/receiver.rs`, `crates/engine/src/receiver/video.rs`, `crates/plugin/src/receiver.rs`)
  - Share one encoded buffer between live send and GOP cache, lazily materializing the `catch_up`-flagged copy via `proto::set_video_catch_up` only when a late joiner or keyframe retry needs it.
  - Pass `&FrameRef` directly to `FrameSink::video` in `stream_decode_worker` (`present_ref`), so immediate-mode OBS and test/harness sinks skip the intermediate `OwnedFrame` copy and paced mode copies once straight into `Pacer`'s spare pool.
- [x] **2.4 Codec & conversion micro-optimizations** (`crates/media/src/crew.rs`, `crates/media/src/convert.rs`, `crates/media/src/jpeg.rs`, `crates/proto/src/frame.rs`, `crates/plugin/src/bridge.rs`)
  - `Crew::Batch`: atomic `finished_count` / `panicked` + targeted `notify_one()` only when the caller waits for the completed index or all work finishes.
  - Parallelize per-strip packed 4:2:2 (`YUY2`/`UYVY`/`YVYU`) splitting like `Nv12`.
  - Fast read-only opacity scan in `encode_alpha` before allocating/extracting RGBA/BGRA alpha into scratch buffer.
  - Bulk little-endian `f32` copy in `proto::encode_audio` and `bridge::output_audio`.
- [x] **2.5 Direct `libjpeg` strip-decode C wrapper** (`crates/media/src/jpeg/planar.c`, `crates/media/src/jpeg/planar.rs`, `crates/media/src/strips.rs`, `crates/media/src/jpeg.rs`, `crates/media/src/jpeg/parts.rs`)
  - Reuse parsed DQT/DHT tables across strips and frames via a 33-byte `[SOI, SOF0, SOS]` mini-header and a two-segment zero-copy `jpeg_source_mgr` that reads strip entropy bytes directly without copying them or double-parsing headers via `tj3DecompressHeader`.
  - Verified bit-exact with TurboJPEG across all 8-bit formats and odd dimensions; `cargo harness` localhost latency dropped 2.3/4.8 -> 1.8/4.4 ms and CPU dropped 7.1% -> 6.4% (940 Mbit/s CPU 8.0% -> 7.4%).

---

## Phase 3 — Quality

- [x] **3.1 Full-packet cubic/Hermite audio drift resampling** (`crates/engine/src/audio_timeline.rs`)
  - Replaced mid-packet linear interpolation in `stretch()` with full-packet 4-point Catmull-Rom cubic Hermite interpolation (preserving exact endpoints, constants, and linear ramps; >50 dB SNR at 4 kHz and >25 dB at 10 kHz; reduces ±1-sample pitch step on 1024 frames from 1.56% to 0.098%). Verified with 10,000 simulated streams (`--simulate 10000 --seed 42`).
- [x] **3.2 Unpremultiply BGRA alpha on `AnySourceFilter` ("Keep Transparency")** (`crates/media/src/frame.rs`, `crates/plugin/src/sender.rs`, `crates/plugin/src/any_source.rs`)
  - Added division-free fixed-point `OwnedFrame::copy_from_unpremultiplied` (verified bit-exact against integer rounding across all 65,536 `(c, a)` pairs) and wired `AnySourceFilter` "Keep Transparency" to unpremultiply `obs_view`'s premultiplied BGRA in a single pass via `push_owned_video`, eliminating dark halos on soft semi-transparent edges.
- [x] **3.3 Screen-tuned chroma AC & DC static Huffman tables** *(evaluated & skipped)* (`crates/media/src/jpeg/planar.c`)
  - Measured exact Annex K.2 optimal static DC0/DC1/AC1 tables across `game-1440p`, `game-1080p`, `card-1440p`, gradients, and noise at Q85–Q95: standard ITU-T T.81 tables are already within ±0.1% on gameplay (`game-1440p Q90`: DC0 -0.08%, DC1 +0.10%, AC1 +0.01%, net +0.03%; Q85 net +0.42% regression), only saving ~1.5% on synthetic test cards. Left standard DC and chroma AC tables unchanged per measurement-first rule.
- [x] **3.4 Broader CBR filler stripping & smoother adaptive bitrate** (`crates/engine/src/sender/filler.rs`, `crates/engine/src/sender/bitrate.rs`)
  - Extended `filler::picture` to strip terminal filler NALs with both 4-byte (`00 00 00 01`) and 3-byte (`00 00 01`) Annex B start codes across P-slices, IDR keyframes, and AUD/VPS/SPS/PPS/SEI-prefixed access units (avoiding stray trailing zero bytes and removing wasted CBR keyframe padding).
  - Lowered adaptive `Bitrate` floor (`MIN_KBPS`) from 8 Mbit/s to 4 Mbit/s with an intermediate 8 Mbit/s drain tier (`12 -> 8 -> 4 Mbit/s`) so congested Wi-Fi links can adapt cleanly without continuous frame drops. Kept JPEG `Governor`'s existing `capacity_kbps` hold-only invariant unchanged so bandwidth underestimates cannot falsely cut quality.
- [x] **3.5 Encoder preset improvements & `AnySourceFilter` H.264/HEVC / AV1 evaluation** (`crates/plugin/src/encoding.rs`)
  - Added Linux VAAPI (`ffmpeg_vaapi_tex`, `ffmpeg_vaapi`, `obs_vaapi_hevc`, `ffmpeg_hevc_vaapi`) and legacy NVENC (`jim_nvenc`, `jim_hevc_nvenc`) hardware encoders ahead of software `obs_x264` in `PREFERRED` so Linux AMD/Intel hosts don't fall back to CPU encoding in Automatic mode.
  - Enabled single-frame `psycho_aq` and bumped NVENC preset `p2` -> `p3` (keeping `ull`, `multipass=disabled`, `lookahead=false`), and aligned the UI bitrate slider floor to 4 Mbps.
  - Deferred AV1 (needs `avcodec_find_decoder_by_name("av1")` for HW decode, OBU framing, and cannot be hardware-encode tested on macOS) and `AnySourceFilter` encoded outputs (needs live OBS runtime testing) as clean follow-ups.

---

## Final Verification Summary

- `cargo test --workspace`: **pass** (all unit, integration, loopback, media, proto golden fixtures, and xtask tests pass, 0 failures)
- `cargo clippy --workspace --all-targets -- -D warnings`: **pass** (0 warnings)
- `cargo build --release -p obs-teleport-rs`: **pass**
- `cargo harness --simulate 50000 --seed 42`: **50,000 / 50,000 virtual streams passed**
- `cargo harness` (`game-1440p60`, Q90, 5 s, `--load 0 --check`):
  - **940 Mbit/s** (most deterministic): `60.0 fps | latency p50 9.7 / p95 9.9 ms (baseline 9.8 / 10.0) | CPU 7.3% (baseline 8.0%, -8.8%) | Min PSNR 37.1 dB | 0 missing | audio 234/234 exact (p95 7.9 ms vs baseline 8.4 ms)`
  - **Localhost** (best observed after Item 2.5): `60.0 fps | latency p50 1.8 / p95 4.4 ms (baseline 2.3 / 4.8) | decode 0.4 ms (baseline 0.5) | CPU 6.4% (baseline 7.1%) | Min PSNR 37.1 dB | 0 missing | audio 234/234 exact (p95 0.2 ms)`
- Multi-scenario `cargo harness` (`--seconds 5 --load 0 --check`):
  - `jpeg-1080p60-paired`: pass (`59.9 fps | 3.5 / 4.7 ms | CPU 4.9% | 39.8 dB | 0 missing | 234/234 exact`)
  - `jpeg-overlay-alpha`: pass (`60.0 fps | 2.5 / 5.3 ms | CPU 4.2% | 42.9 dB | 0 missing | 234/234 exact`)
  - `slow-receiver`: pass (`22.8 fps | 35.8 / 44.8 ms | CPU 1.6% | 39.7 dB | 234/234 exact`)
  - `hevc-game-1440p60`: pass (`60.4 fps | 11.2 / 12.5 ms | CPU 0.7% | 40.3 dB | 0 missing | 234/234 exact`)
  - `h264-game-1440p60`: pass (`60.4 fps | 11.4 / 15.0 ms | CPU 0.9% | 39.0 dB | 0 missing | 234/234 exact`)

---

## Iteration 2 — 2.5 GbE 1440p60 Upgrades (Bandwidth-Safe)

### Baseline on 2.5 GbE (`--link 2350 --seconds 5 --load 0 --check`)
- `game-1440p60` Q90: `60.0 fps | latency p50 4.5 / p95 4.7 ms | encode/decode 0.7 / 0.1 ms | 492 Mbit/s | CPU 6.1% | Min PSNR 37.1 dB | audio 234/234 exact (p95 2.9 ms)`
- `game-1440p60` Q95: `60.0 fps | latency p50 6.4 / p95 6.7 ms | encode/decode 0.8 / 0.2 ms | 749 Mbit/s | CPU 7.7% | Min PSNR 41.0 dB | audio 234/234 exact (p95 4.6 ms)`

### Empirical Pre-Check (1440p60 True RGB PSNR vs Full-Res Ground Truth)
- `I420 Q90`: `498 Mbit/s (21.2% of 2.5G)` | game `34.00 dB` | card `21.25 dB`
- `I420 Q95`: `757 Mbit/s (32.2% of 2.5G)` | game `35.48 dB` | card `21.26 dB`
- `I444 Q85`: `456 Mbit/s (19.4% of 2.5G)` | game `34.24 dB` | card `33.28 dB`
- `I444 Q90`: `597 Mbit/s (25.4% of 2.5G)` | game `35.85 dB` | card `37.00 dB` (**+15.7 dB on UI/text, beats I420 Q95 on gameplay for 160 Mbit/s less bandwidth!**)
- `I444 Q95`: `920 Mbit/s (39.2% of 2.5G)` | game `39.35 dB` | card `41.64 dB`
- Lossless NV12 horizontal-delta entropy floor: `1,405 Mbit/s` (real LZ4 would approach/exceed 2.5 GbE on noisy games while still losing 75% chroma) → **Item 3 (Lossless LZ4) skipped**.

### Iteration 2 Items

- [x] **4.1 Extend `planar.c` screen-tuned encoder to 4:4:4 & 4:2:2 + opt-in Full-Chroma 4:4:4 capture** (`crates/media/src/jpeg/planar.c`, `crates/media/src/jpeg/planar.rs`, `crates/media/src/jpeg.rs`, `crates/obs/src/readback.rs`, `crates/plugin/src/program.rs`)
  - Extended `planar.c` (`teleport_planar_encode`) to 4:4:4 (`Subsamp::None`) and 4:2:2 (`Subsamp::Sub2x1`) with screen-tuned quantization & `screen_ac` Huffman tables (4:2:0 bit-for-bit unchanged; 1440p60 I444 Q90 hits 36.96 dB gameplay / 39.77 dB UI at 641 Mbit/s = 27% of 2.5 GbE).
  - Added GPU `ReadbackFormat::I444` conversion using OBS's built-in `Planar_Y`/`Planar_U`/`Planar_V` techniques in `MainReadback` and an opt-in "Full colour (4:4:4)" toggle under Show Advanced (off by default; automatically preserved if OBS's global Color Format is already `I444`).
- [x] **4.2 Harden `MainReadback` ("Faster Frame Capture") for 1440p60** (`crates/obs/src/readback.rs`, `crates/plugin/src/program.rs`, `crates/plugin/src/sender.rs`, `crates/plugin/src/encoding.rs`)
  - Preserves OBS's native `I444` output format in `MainReadback` (instead of silently downgrading to NV12), supports dynamic format switches between `Nv12` and `I444` in `stage()`, and fixes `Route::apply` so changing `FAST_CAPTURE_AFTER` or `FAST_CAPTURE_FULL_CHROMA` restarts `MainReadback` cleanly while a receiver is connected.
- [x] **4.3 Fast lossless strip codec (LZ4)** *(evaluated & skipped)*
  - Empirical measurement proved NV12 lossless horizontal-delta entropy is already 1,405 Mbit/s on `game-1440p60` (risking 2.5 GbE saturation on grainy games while still suffering 4:2:0 chroma blur), whereas 4:4:4 JPEG Q90 achieves higher true RGB PSNR (+15.7 dB on UI/text) at 597 Mbit/s (25% of 2.5 GbE).
- [x] **4.4 >1 Gbps burst stability & CPU efficiency** (`crates/engine/src/receiver.rs`, `crates/engine/src/receiver/jpeg.rs`, `crates/engine/src/util.rs`, `crates/proto/src/frame.rs`, `crates/media/src/jpeg/parts.rs`, `crates/media/src/convert.rs`, `crates/media/src/jpeg.rs`)
  - **4.4a** Added Windows-only 1 MiB `SO_RCVBUF` floor (`util::tune_recv_buffer`) to avoid Winsock's 64 KiB initial window ramp on 2.5 GbE; deliberately left `SO_SNDBUF` and Unix autotuning untouched to avoid sender-side kernel bufferbloat that would hurt audio priority and frame dropping.
  - **4.4b** Added lock-free bounded `BufferPool` (`crossbeam_channel`, 96 slots, 256 KiB cap) with `proto::read_message_with` and `PartDecoder::with_recycler` to recycle `VideoPart` and `Audio` payload buffers instead of allocating ~3,800×/sec at 1440p60 (verified A/B on 2.5 GbE Q95: p50 6.5 -> 6.4 ms, CPU 8.55% -> 8.45%, larger benefit on Windows `HeapAlloc`).
  - **4.4c** Added NEON (`aarch64`) and baseline SSE2 (`x86_64`) SIMD kernels for NV12 UV deinterleave, packed 4:2:2 split, and RGBA/BGRA opacity scans with exhaustive tail-width unit tests (`0..=67`).
  - **4.4d** Evaluated `Pacer` (`pick_delay`): `LEAD_NS = 4 ms` / `MARGIN_NS = 2 ms` / `STEP_NS = 5 ms` already settles cleanly on 2.5 GbE (and drops automatically when paired with `MainReadback`); left unchanged to preserve macOS/Windows timer jitter resilience.

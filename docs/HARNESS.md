# Test harness

`cargo harness` streams a test card through the real `Sender` and `Receiver`
over localhost and writes a report that people and agents can both read.
Use it to check that a change keeps the stream correct, and to compare speed
and quality before and after.

```bash
cargo harness                                   # every scenario, 5 s each
cargo harness --only jpeg-4k60 --seconds 10     # one scenario, longer
cargo harness --load 0                          # on an idle machine (see below)
cargo harness --link 940                        # over gigabit Ethernet (see below)
cargo harness --only game-1440p60 --jpeg-quality 95 --link 940
cargo harness --list                            # scenario names
cargo harness --check                           # exit 1 if a correctness check fails
cargo harness --clip 120                        # also keep 120 received frames in a row
cargo harness --soak 8h --link 940              # one scenario for hours (see "Long runs")
cargo harness --soak 2h --fast --cpu 50         # hours of frames in less time, half the CPU
cargo harness --chaos 20m --seed 7              # faults every few seconds (see "Long runs")
cargo harness --scenario display-change --check # one fixed sequence at 1440p60
cargo harness --overlap --chaos 5m --seed 13 --check
cargo harness --simulate 1000000 --seed 42     # virtual time, no sockets or OBS
cargo harness --sync 60s --link 250             # audio-only receiver in sync with video (below)
cargo harness --rate                            # adaptive JPEG quality against a link that halves (below)
```

Use `--jpeg-quality 1` through `--jpeg-quality 100` to compare picture
quality, latency and bandwidth on the same scene. The default is 90.
This sets the ceiling in `--rate` and leaves H.264, HEVC and the separate
`--sync` test unchanged. Use separate `--out` directories for each run.
The usual `--check` thresholds still apply. A low setting can fail the
picture quality check, and a high setting can fill the link.

For a repeatable comparison of JPEG size and detail without the network,
run `cargo test --release -p harness game_jpeg_bandwidth_and_detail -- --ignored --nocapture`.
This counts every byte of 480 frames of each game scenario at qualities
90, 95 and 100. It decodes the same three samples as the live harness,
checks their stamps and RGB PSNR, and reports minimum luma SSIM on the
original 8-bit planes. SSIM uses 8×8 windows every four pixels. A score of
1 means identical luma. The test also checks that the default video rate
stays below 940 Mbit/s for this scene.

The report goes to `harness-report/` (gitignored):

| File | For |
|---|---|
| `index.html` | People: summary table, checks, latency over time and histogram, sampled frames |
| `summary.md` | A quick read; CI appends it to the run page |
| `report.json` | Tools and agents: every number, check and image path |
| `<scenario>/<frame>-*.png` | Sent, received and difference (×8 heat map, black is identical) frames, full view and 1:1 crops |
| `<scenario>/clip/*.png` | With `--clip <frames>`: that many frames in a row as received, from a quarter of the way in, scaled like the full views. Copying them costs the receiver time, so compare latency only from runs without it |

## Gameplay screenshots

The [README](../README.md#picture) uses two frames from
[SuperTuxKart 2.x GP with 24% handicap and road tracks](https://commons.wikimedia.org/wiki/File%3ASuperTuxKart_2.x_GP_with_24%25_handicap_and_road_tracks_%28open_source_Mario_Kart-like_Linux_game%29.webm)
by [kimden STK](https://www.youtube.com/@kimdenstk),
[CC BY 3.0](https://creativecommons.org/licenses/by/3.0/).
Save the original 2560×1440 WebM as `game.webm`. The two timestamps
match frames 150 and 300 in the [eight-second benchmark](PERFORMANCE.md#1440p60-at-default-settings-2026-12-12).
The comparison starts with the decoded recording. It measures the extra
loss from Teleport's JPEG encoder and decoder. It excludes network
timing, playback, scaling in OBS and any stream encoder.

From the repository root, extract NV12 frames, run the production JPEG
codec at quality 90 and export full-resolution PNGs. The harness writes
the source, the received picture and an 8× error map beside each frame.
The crops and the full-size screenshot use lossless RGB, with no scaling.

```bash
frames=$(mktemp -d)
for time in 47.5 50; do
  ffmpeg -v error -i game.webm -ss "$time" -frames:v 1 -pix_fmt nv12 -f rawvideo "$frames/$time.nv12"
  TELEPORT_GAME_FRAME="$frames/$time.nv12" cargo test --release -p harness gameplay_screenshot -- --ignored --nocapture
done
ffmpeg -y -v error -i "$frames/50.received.png" -pix_fmt rgb24 -pred mixed -compression_level 9 assets/readme/stk-1440p-received.png
crop() {
  for stage in source received difference; do
    ffmpeg -y -v error -i "$frames/$1.$stage.png" -vf "crop=$3" -pix_fmt rgb24 -pred mixed -compression_level 9 "assets/readme/stk-$2-$stage.png"
  done
}
crop 50 hud 400:225:2150:15
crop 47.5 drift 480:270:982:660
crop 47.5 trees 480:270:1342:180
```

## Synthetic samples

The harness sent this synthetic scene at 1080p60 with the 1.7.0 JPEG
encoder at quality 90. The animation is a recompressed 720 × 378 preview
at 30 fps.

<p align="center">
  <img src="../assets/readme/game-1080p60.webp" width="720" alt="A fast pan across a grassy game-like scene with coloured shapes and HUD panels, as received">
</p>

These full-size crops show the 1.8.0 encoder at quality 90. The
full 1440p frame measured 37.1 dB RGB PSNR. The last column amplifies
the difference 8×, with identical pixels shown in black.

| Sent | Received | Difference ×8 |
|---|---|---|
| ![Sent 1440p crop](../assets/readme/game-1440p60-source.png) | ![Received 1440p crop](../assets/readme/game-1440p60-received.png) | ![Difference ×8](../assets/readme/game-1440p60-difference.png) |

To regenerate the synthetic samples with the current build, run these
commands from the repository root.

```bash
cargo harness --only game-1080p60 --only game-1440p60 --seconds 8 --clip 120 --out /tmp/teleport-media
ffmpeg -framerate 60 -i /tmp/teleport-media/game-1080p60/clip/%06d.png \
  -vf "fps=30,crop=960:504:0:0,scale=720:-2:flags=area" \
  -c:v libwebp_anim -quality 60 -compression_level 6 -loop 0 assets/readme/game-1080p60.webp
for k in source received difference; do
  cp /tmp/teleport-media/game-1440p60/000240-crop-$k.png assets/readme/game-1440p60-$k.png
done
```

The crop drops the frame-index band at the bottom.

## What it does

The test card has colour bars, a smooth gradient, 2 px and 8 px
checkerboards, a zone plate and 3 px red/blue stripes, so blocking, blur,
ringing and chroma loss show up. It scrolls 8 px per frame. A band at the
bottom carries the frame index as 32 blocks with a checksum, which survives
JPEG. The receiving side reads it from every frame to count missing, repeated
and out-of-order frames without a side channel.

Each scenario starts a sender and a receiver, waits for the handshake, then
pushes frames at a fixed rate from one thread the way OBS's video thread
does. It records:

- latency from push to hand-off (same process clock) for every frame;
- how long `push_video` blocks the caller;
- the engine's own statistics: transit, decode, the sender's encode time,
  Mbit/s;
- the process's CPU use over the run, as % of the whole machine, as Task Manager shows it (Unix only);
- PSNR of three sampled frames against the frame that was sent, plus alpha
  PSNR when the format has alpha.

The Mbit/s column samples video bytes received in the last second of
the stream. A frame either side of the window can move the reading by
about 1.7% at 60 fps. A saturated link also caps the reading. Compare
several runs and check the delivered frame rate and latency alongside it.

While scenarios run, `--load` (default 1) keeps that many cores busy in child
processes, as OBS's own rendering does on a streaming machine. On an idle
machine the cores slow down between frames, and a frame cut into strips
wakes several cold cores: latency and CPU % come out about twice as high
(on Apple silicon). `--load 0` measures that worst case. Compare reports made
with the same load; the summary states it.

Over localhost a frame crosses in microseconds, but on a real network its
bytes take time: a 1440p game frame is about 1 MB, 9 ms on gigabit
Ethernet. `--link <Mbit/s>` puts a relay between receiver and sender that
passes the sender's bytes at that payload rate, as a NIC serialises them;
gigabit Ethernet carries about 940 Mbit/s of TCP payload, 2.5 GbE about
2350. Latency then includes wire time and audio waiting behind video. The
relay spins to keep time, so CPU % is higher than without it. Each JPEG
scenario's line ends with the link capacity the receiver's reports
estimated ("link estimate 947 Mbit/s", `link_estimate_mbps` in
report.json); over the relay it should read within a few percent of
`--link`.

Scenarios show one of two scenes. The test card (bars, gradients, fine
checkerboards, chroma stripes) makes banding, blocking and chroma loss easy
to see. The game scene (textured terrain with grain, outlined sprites, thin
lines, HUD text, in a fast pan off the 8-pixel grid) costs about as much to
code as a busy game frame; its PSNR limit is 34 dB instead of 35, because
the grain lowers PSNR without visible loss.

| Scenario | What it covers |
|---|---|
| `jpeg-1080p60` | OBS's default output, NV12 |
| `jpeg-1080p60-paired` | The same with Noise encryption |
| `game-1080p60` | The shipped defaults (NV12, quality 90, Open) on the game scene: the headline number |
| `jpeg-1440p60`, `game-1440p60` | The same at 2560×1440, card and game scene; `game-1440p60 --link 940` is the 1440p goal in PERFORMANCE.md |
| `game-4k60` | The game scene in I420 4K at 60 fps |
| `jpeg-4k30` | I420 4K: encode and decode throughput |
| `jpeg-4k60` | I420 4K at 60 fps: the most a single frame costs |
| `jpeg-overlay-alpha` | BGRA with a transparency ramp: the alpha path |
| `slow-receiver` | A receiver that can show only 25 of 60 fps: it must drop, not queue |
| `h264-1080p60`, `h264-game-1080p60`, `hevc-game-1080p60`, `h264-game-1440p60`, `hevc-game-1440p60` | macOS only: H.264/HEVC from Apple's hardware encoder through FFmpeg, capped at the plugin's default 100 Mbps |
| `h264-nvenc-game-1440p60`, `hevc-nvenc-game-1440p60` | Only where NVIDIA's encoder opens: NVENC at 100 Mbps CBR with the plugin's low-latency settings (preset p2, `ull` tune, zero latency, no lookahead, no multipass, no B-frames) |

The H.264/HEVC scenarios stand in an FFmpeg encoder for OBS's (the media
crate's `encode` feature, harness only) with the plugin's default settings: a
keyframe every 2 s, no B-frames, real-time. OBS's own VideoToolbox encoder
uses the same hardware, so its encode delay is close to, not the same as,
these numbers. FFmpeg 7's `constant_bit_rate` fails to open on an M-series
Mac, so the bitrate is capped rather than constant.

`TELEPORT_HARNESS_ENCODER_OPTIONS` adds FFmpeg encoder options to every
H.264/HEVC scenario, after its own, to try settings without rebuilding:
`TELEPORT_HARNESS_ENCODER_OPTIONS=preset=p1,g=240`. `g` is the keyframe
interval in frames.

### NVIDIA on Windows

The NVENC scenarios need a PC with an NVIDIA GPU and OBS installed; they
use OBS's FFmpeg, which has NVENC. In PowerShell:

1. Install the build tools once:
   `winget install Rustlang.Rustup Kitware.CMake NASM.NASM LLVM.LLVM Git.Git`,
   plus Visual Studio Build Tools with "Desktop development with C++".
2. `git clone https://github.com/fredriklaason/obs-teleport-rs` and `cd` into it.
3. Put OBS's folder first on the path for this window, so the harness loads
   OBS's FFmpeg: `$env:PATH = "C:\Program Files\obs-studio\bin\64bit;" + $env:PATH`
4. Run, over a modelled gigabit link:
   `cargo harness --seconds 10 --link 940 --only game-1440p60 --only h264-nvenc-game-1440p60 --only hevc-nvenc-game-1440p60`
5. Optionally try the fastest preset:
   `$env:TELEPORT_HARNESS_ENCODER_OPTIONS = "preset=p1"` and run step 4 again
   with `--out harness-report-p1`.
6. Send `harness-report\summary.md` (and `harness-report-p1\summary.md`).

If the NVENC scenarios are missing from the run, the harness did not find
OBS's FFmpeg or NVENC did not open: check step 3 and the NVIDIA driver.

## Checks and baselines

Checks are correctness and stability rules that hold on any machine:
encryption matches the mode, the first picture within 500 ms, ≥ 95 % of frames delivered (or, when
overloaded as in `slow-receiver`, at least 1 in 20 shown), no reordering or repeats, every
stamp readable, PSNR ≥ 35 dB (34 dB on the game scene, 35 dB for alpha), and latency p95 under 250 ms. `--check` fails on
them.

Frames before the first one shown are reported as skipped at start, apart
from frames missing while streaming. The first H.264 decode in a process
builds Apple's hardware session (about 80 ms cold, 7–30 ms after), and the
receiver skips the frames queued behind it to reach the live picture; that
delays the start and is not a loss while streaming.

Every scenario also sends audio the way OBS's mixer does: 48 kHz stereo in
1024-sample packets on exact timestamps, from its own thread. Packet `n` is a
continuous tone whose first sample is `n`, so the receiver names each packet
and compares it sample for sample. Audio checks: every packet arrives, in
order, once and bit-exact (also in `slow-receiver`, where video is meant to
drop); consecutive timestamps, mapped to the receiver's clock, step less than
1 ms beyond their spacing; and push-to-hand-off latency p95 is under 50 ms.
Latency counts from the push, not the nominal capture time: macOS wakes a
sleeping thread up to 5 ms late, and that delay is the harness's. A scenario can carry a known issue (`Scenario::known_issue`): it is
still reported as FAIL, with the reason, but does not fail `--check`. Remove
the marker with the fix.

Speed depends on the machine, so it is compared against a baseline from the
same machine instead:

```bash
git stash && cargo harness --out harness-report/before && git stash pop
cargo harness --baseline harness-report/before/report.json
```

Each metric gets "better", "worse" or "same". A change counts only when it
exceeds both a percentage and an absolute floor (for example latency p95:
25 % and 2 ms), so jitter on small numbers is ignored. Quality is compared in
dB (0.5 dB). `--fail-on-regression` exits 1 on any "worse".

## Long runs

A scenario run lasts seconds; streams last hours. Two modes cover that.
Both share the sender, receiver and link of a scenario run, push from one
thread on the same schedule (a video frame more than one interval late is
skipped, as OBS skips it; audio is never skipped), and keep nothing per
frame for the whole run: each frame's push time and timestamp sit in a
ring of 16,384 slots keyed by its stamp, and what arrives is tallied into
windows. A frame counts as lost once it is 120 frames behind the newest
shown, or 600 behind the newest pushed, without being shown. The frame
stamp has 24 bits, so `--soak` refuses more than 72 h.

Both write `summary.md`, `report.json` and an `index.html` showing the
summary to `--out`, and exit 1 with `--check` if a check fails, 2 if the
stream never started.

### `--soak <duration>`

`cargo harness --soak 1h --link 940 --only game-1440p60` streams one
scenario (default `game-1440p60`) for `8h`, `30m`, `90s` or plain seconds,
and appends a row per minute to `soak.csv`, flushed, so a killed run keeps
every finished minute:

- latency p50 / p95 / p99 / max (push to hand-off);
- frames pushed, shown, lost, reordered, repeated, unreadable, shown while
  disconnected, and dropped by the sender;
- Mbit/s (mean of the engine's 1 s readings), resident memory, the
  sender's queue peak for the receiver, the receiver's median
  arrival-to-hand-off time;
- clock offset: what the receiver maps a timestamp to, minus the true
  capture time (one process has one clock, so any offset is the
  estimator's error), the minute's mean and largest. Over `--link` the
  sender's clock runs 100 ppm fast for the whole run, as two PCs' clocks
  drift apart, so this is the check that the delay a connection picks
  does not creep: uncorrected, 100 ppm is 360 ms an hour;
- audio packets, packets missing between received ones (and the engine's
  own gap count), damaged and reordered packets, the largest timestamp
  step, and audio-to-video drift: the minute's mean video offset minus
  its mean audio offset;
- frames pushed per second, and the harness's CPU use as a share of all
  cores.

The checks, with their limits as constants at the top of
`crates/harness/src/soak.rs`:

| Check | Limit |
|---|---|
| No frame lost, reordered, repeated or unreadable (loss allowed in `slow-receiver`) | 0 |
| Worst minute's p95 against the median minute p95 of the first 5 minutes | 1.5 × or +5 ms, whichever is more; judged after 5 minutes |
| Resident memory slope after minute 10, least squares over a sample every 10 s | ≤ 8 MiB/h; judged with 10 minutes of trend |
| Clock offset error, largest (sender clock 100 ppm fast over `--link`) | ≤ 2 ms |
| Audio complete, in order and sample-exact | 0 missing, damaged or reordered |
| Audio timestamp step; audio-to-video drift per minute | < 1 ms; ≤ 1 ms |

The slope, not the difference between two readings, judges memory: the
allocator moves resident memory by a few MiB either way, and a leak shows
as a trend. CI runs a 60 s soak so the code keeps working (too short for
the latency and memory checks); `.github/workflows/soak.yml` runs an hour
every night over `--link 940` and uploads `soak-report`. It never gates a
push. It runs `game-1080p60`: a 4-vCPU runner has no headroom for 1440p60
JPEG in one process.

#### `--fast [--cpu <percent>]`

A real-time soak needs a day to push a day of frames. Most faults that
build up over a stream (a buffer or decoder leaked per frame, a counter
that wraps, queue bookkeeping, the parts of a frame in strips) depend on
how many frames have passed, not on how long that took, so `--fast` pushes
video as fast as the machine allows while the harness process uses at most
`--cpu` percent of all cores (default 50), leaving the rest to whatever
else runs.

The rate starts at the scenario's and moves once a second: down by 0.7 ×
when the engine drops a frame, the sender queues more than 50 ms or CPU
passes the budget; held above 85 % of the budget or when the push thread
falls behind; otherwise up by 1.15 ×, to at most 2,000 fps. Each frame is
stamped with the time it was pushed, as OBS stamps it. Audio, the clock
estimate, keepalives and memory stay in real time, so faults that depend
on time still need a real-time soak.

Two checks change. A frame may be lost when the engine reports dropping
it (a moment of overshoot before the rate backs off); a lost frame the
engine did not report fails the run, as does a reorder or repeat. And
CPU gets a check: the busiest minute's mean at most 5 points over the
budget. The summary gives the frames pushed as time at the scenario's
rate ("6 h of 60 fps video in 2 h"). The 24-bit frame stamp ends a fast
run after 16.7 million frames, whatever `--soak` says. `--fast` reads
CPU time with `getrusage`, so it runs on Linux and macOS.

### `--chaos <duration> [--seed N]`

`--xqc` is an alias for `--chaos`. Try `cargo harness --xqc 20m --seed 7`.

`cargo harness --chaos 20m` streams each scenario for the duration
(default `game-1080p60`, and `h264-game-1080p60` where VideoToolbox
exists; `--only` picks others) and fires a fault every 2 to 6 s, drawn
from a generator seeded with `--seed` (default: the time, printed). The
same seed draws the same faults with the same parameters; when they fire
follows the clock.

Chaos always runs through the link, at `--link` or 940 Mbit/s, which
relays whole protocol messages so it can break them. Faults:

| Fault | What happens |
|---|---|
| `audio-buffer` | The sender holds audio back by 2, 4, 6 or 10 OBS blocks (43–213 ms) for 3 s while video continues, then releases the backlog in order |
| `link-cut` | The link sends half of the next video message and closes both sides |
| `link-stall` | No sender byte passes for 200 ms to 2 s |
| `link-slow` | The link carries 30 % of its rate for 2 to 5 s |
| `receiver-restart` | The `Receiver` is dropped and a new one started |
| `sender-restart` | The `Sender` is dropped and a new one started on another port; the link follows it (and H.264/HEVC opens a new encoder) |
| `resolution` | The picture changes between the scenario's size, 1280×720 and 960×540 |
| `pixel-format` | NV12, I420 and BGRA with alpha (JPEG only: the FFmpeg encoder takes NV12) |
| `timestamp-restart` | Video timestamps jump back 10 to 30 s (never below 1 s: early in a run, less), or forward to the clock again |
| `timestamp-jitter` | Video timestamps move by up to ±2 ms for 3 s |
| `path-dies` | The path the receiver is on passes nothing either way for 2 to 6 s, closing nothing, while a second path to the sender works |

For `path-dies` the sender is reachable over two links that share the
faults above: the receiver remembers the first and finds the second by
mDNS (announced under a made-up id on loopback). If discovery does not
find it within 5 s the run goes without this fault. Fresh audio and video
must arrive within 1 s while the path is still dead. The detail says
when the sender let the old connection go.

For the whole run the sender's clock runs 100 ppm fast or slow (picked by
the seed): the link rewrites every sender-clock time it relays (video,
part and audio timestamps, and the sender's times in each Pong), so the
receiver sees a drifting sender with no hook in the engine.

Recovery requires a new video frame and three consecutive audio packets
captured after the fault ends and delivered within 150 ms of capture.
The limit is 3 s plus the 2 s keyframe interval for H.264/HEVC. The
`path-dies` fault measures the first fresh pair on the standby path
within one second of the outage. When a run restores the original
format or clock, that transition gets its own timed recovery check
before the last ten seconds of continuous playback.
The `audio-buffer` fault also checks both streams during the last second
before the backlog drains. These checks cover transport. The
[OBS smoke test](DEVELOPMENT.md) checks what reaches the actual mix.
Throughout, frames are shown in order within a connection and once, none
between a disconnect and the next connect, the picture is never blanked
(the receiver holds its last frame for 5 s, the plugin's default, and
every fault ends well within that), audio that arrives is
sample-exact and in order, and after a quiet spell at the end the memory
in use is within 48 MiB of where it was after warming up. Frames and audio
lost around a fault are reported, not failed. The report lists, per fault,
how often it fired and its recovery p50 and max, and every failure with
its seed and time; `chaos-<scenario>.jsonl` has every fault as it
happened.

The last ten seconds must also have continuous delivery. Audio and video
gaps, including the edges of the window, and the age of delivered media
may reach 250 ms. A missing audio sequence number during that window
fails the run. Each stamped video frame must retain the captured size,
colour range and expected alpha. See [Reliability tests](RELIABILITY.md)
for overlapping faults, trace replay, Linux packet loss and OBS checks.

The memory judged is the heap in use: what is allocated and not freed,
which the allocator tells on macOS. Resident memory is reported beside it
and judged only where the heap is not read. It does not fall when memory
is freed (the allocator keeps the pages), so at the end of a run it shows
the most the run held at once, such as the video queued behind a slowed
link: seed 7 ended a minute at 157 to 216 MiB resident from 58, with
52 MiB in use from 24 and nothing leaked. Those 28 MiB are the engine's
frame pools and codec buffers, which keep the size of the largest picture
they have held, and BGRA is 8/3 of NV12. So the warm-up starts with a
second of the largest picture in each pixel format the faults switch to,
and the baseline has them.

### `--sync <duration>`

`cargo harness --scenario display-change --check # one fixed sequence at 1440p60
cargo harness --overlap --chaos 5m --seed 13 --check
cargo harness --simulate 1000000 --seed 42     # virtual time, no sockets or OBS
cargo harness --sync 60s` streams the game scene at 1440p60 with audio
to two receivers through the `--link` relay (default 940 Mbit/s): one takes
video and plays track 1, the other is audio-only and plays track 1 too.
It fails (with `--check`) if any packet after the first 8 s is stamped
more than 1 ms apart by the two, or more than 1 ms from its capture time
(sender and receivers share the process clock, so that is the truth).
`--link 250` is too slow for the video, so its pongs queue behind it: the
case one clock estimate per connection got 24 ms wrong, and one estimate
per sender gets right (docs/DESIGN.md §7). Writes `summary.md` and
`report.json`.

### `--rate`

`cargo harness --rate` streams one JPEG scenario (default
`game-1440p60`) through the `--link` relay (default 940 Mbit/s) twice:
at fixed quality, then with "Lower quality to avoid drops" enabled.
Each run has the full rate for 15 s, half of it for 30 s
(less than quality 90 needs), then the full rate for 40 s. It fails (with
`--check`) if the fixed run drops nothing in the step (the step tested
nothing), if the adapting run drops a frame after the step's first 5 s,
or if its quality is not back at the ceiling within 30 s of the link
recovering. `summary.md` has drops, latency and quality per phase;
`report.json` has every second, with the receiver's link estimate.

Counter wraparound: the engine has no sequence number on the wire.
Timestamps are u64 nanoseconds (584 years); connection generations, frame
and drop counts are u64 and only count up; Noise nonces are u64 per
connection, about 10,000 a second at most. None can wrap in a stream, so
chaos does not start them near their maximum. The harness's own frame
stamp (24 bits, 77 h at 60 fps) and audio packet index (exact below 2²⁴,
99 h) are the limits that matter, and `--soak` stays under them.

## For agents

Read `summary.md` first, then `report.json` for details. Look at the PNGs:
`*-difference.png` shows where the stream loses detail, and the `crop-*`
files show it at 1:1. When changing the engine or media code, run the
harness before and after with `--baseline` and report the deltas.

## Limits

- H.264/HEVC come from FFmpeg's encoders standing in for OBS's: Apple's on
  macOS, NVIDIA's where FFmpeg has NVENC. AMD and Intel are not covered.
- The relay stalls, slows and cuts TCP connections. The separate Linux
  [network test](RELIABILITY.md#linux-packet-loss) adds loss and jitter.
- The harness observes the engine. The [smoke tests](DEVELOPMENT.md) run
  the plugin inside libobs. On macOS, the extended tests also check raw
  mixer and rendered camera output. UI interactions and physical devices
  still need a real setup.
- The 4K scenarios need more than CI's 3- to 5-vCPU runners, where they
  drop frames, so CI leaves them out on both systems.
- Timing on shared CI runners is noisy. CI runs `--check` and uploads the
  report; only the Linux run gates the build, because the macOS VM stalls
  often enough to miss frames on unchanged code. Compare speed locally with
  a baseline.

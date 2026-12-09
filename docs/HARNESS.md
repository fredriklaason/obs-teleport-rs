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
cargo harness --list                            # scenario names
cargo harness --check                           # exit 1 if a correctness check fails
cargo harness --clip 120                        # also keep 120 received frames in a row
```

The report goes to `harness-report/` (gitignored):

| File | For |
|---|---|
| `index.html` | People: summary table, checks, latency over time and histogram, sampled frames |
| `summary.md` | A quick read; CI appends it to the run page |
| `report.json` | Tools and agents: every number, check and image path |
| `<scenario>/<frame>-*.png` | Sent, received and difference (×8 heat map, black is identical) frames, full view and 1:1 crops |
| `<scenario>/clip/*.png` | With `--clip <frames>`: that many frames in a row as received, from a quarter of the way in, scaled like the full views. Copying them costs the receiver time, so compare latency only from runs without it |

The README's picture comes from this harness. To make it again:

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
relay spins to keep time, so CPU % is higher than without it.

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
overloaded, latency stays under a second), no reordering or repeats, every
stamp readable, PSNR ≥ 35 dB, and latency p95 under 250 ms. `--check` fails on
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

## For agents

Read `summary.md` first, then `report.json` for details. Look at the PNGs:
`*-difference.png` shows where the stream loses detail, and the `crop-*`
files show it at 1:1. When changing the engine or media code, run the
harness before and after with `--baseline` and report the deltas.

## Limits

- H.264/HEVC come from FFmpeg's encoders standing in for OBS's: Apple's on
  macOS, NVIDIA's where FFmpeg has NVENC. AMD and Intel are not covered.
- Localhost, or a rate-limited relay with `--link`: no packet loss or
  jitter.
- Audio is checked through the engine only. `cargo xtask smoke` covers the
  plugin's audio glue in real libobs: a tone goes from an engine sender into
  a Teleport RS source, through OBS to a Teleport RS (Audio) filter on it, and
  back to an engine receiver, which checks every sample. OBS's mixer and the
  Tools dialog's mix taps need OBS's video and UI, so neither run covers them.
- The 4K scenarios need more than CI's 3- to 5-vCPU runners, where they
  drop frames, so CI leaves them out on both systems.
- Timing on shared CI runners is noisy. CI runs `--check` and uploads the
  report; only the Linux run gates the build, because the macOS VM stalls
  often enough to miss frames on unchanged code. Compare speed locally with
  a baseline.

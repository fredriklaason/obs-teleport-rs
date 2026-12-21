# Reliability tests

Start with the timing model for deterministic failures, the [live harness](HARNESS.md)
for real streams and the OBS smoke child for plugin behaviour. Keep each
report in its own directory. A live seed reproduces the choices given the
same available routes and encoders. Scheduling and timeout races can vary.

## Virtual time

```sh
cargo harness --simulate 1000000 --seed 42 --out harness-report/sim
cargo harness --replay fixtures/partial-mix.json
cargo harness --replay fixtures/stale-lead.json
```

Each case drives the engine's playout, delay selection and render timing
against a separate sample-count model of the OBS mixer. It chooses a rate
of 44.1, 48 or 96 kHz, initial mixer phase, clock drift up to ±500 ppm and
a display rate. Fifteen timed events change packet sizes, mixer lag,
sender buffering, timestamps, video cadence, immediate mode and connection
state. They can also stall delivery, pause video or silence the input.

During playback the simulator checks for 350 ms of missed mixer windows
or stalled render ticks while input continues. It allows three seconds
for startup, excludes missing input and timestamp discontinuities, and
accounts for intentional increases in picture delay. It compares the
predicted position of each packet in the sample queue with the picture
delay or earliest possible arrival, whichever is later. If the difference
stays above 70 ms for six seconds at the same target latency, it must
have fallen at least 5 ms from its peak in that interval. This allows
gradual sample correction.

After restoring the feed the model allows ten seconds for convergence and
checks the next ten for silent mixes, dropped packets, excess delay and
tracks diverging from the picture. It also checks sample correction,
render alignment and placements that would force OBS to add buffering.
This layer counts samples. Live tests separately check their contents.

On failure the harness saves the inputs in `failure.json` and deletes
groups of events while preserving the failure to produce `minimal.json`.
Event times are milliseconds from the start. The trace can be replayed
on another build, independently of changes to the generator.

```sh
cargo harness --minimize harness-report/sim/failure.json --out harness-report/reduced
cargo harness --replay harness-report/reduced/minimal.json
```

## Coverage-guided timing tests

On macOS or Linux, run the script from a checkout with the normal Rust and
C++ build tools. It builds libFuzzer and instruments the Rust driver and
engine with LLVM edge counters in a separate target directory. The regular
plugin build uses neither libFuzzer nor Loom.

```sh
scripts/fuzz-timing.sh -seed=42 -runs=20000
scripts/fuzz-timing.sh -runs=500000
```

The driver maps every input to a virtual stream. A six-byte header picks
sample rate, display rate, clock drift and mixer phase. Each five-byte
record selects an action, its argument and the time since the last action.
Up to 64 events share one stream and can land together. The fuzzer keeps
inputs that reach new coverage in `harness-report/fuzz/corpus/` for the
next local run. The reliability workflow runs 20,000 inputs on relevant
pull requests and 500,000 nightly.

For a failed check, replay the reduced JSON with the ordinary harness.
For a panic, use the raw artifact path printed by libFuzzer in place of
`crash-INPUT`. The latter command also writes `trace.json` before playback.
Save the JSON for regressions across builds. A seed alone cannot reproduce
a coverage-guided run with a different corpus or binary.

```sh
cargo harness --replay harness-report/fuzz/minimal.json
cargo harness --replay-fuzz harness-report/fuzz/crash-INPUT --out harness-report/replay
```

## Pacer thread schedules

```sh
cargo test -p engine --lib --features loom-tests pacer::schedules
```

This separate unit test build substitutes Loom's synchronization primitives
and thread scheduler in the video pacer. It explores a clear racing with
frame delivery followed by a replacement, and a producer racing with stop.
A stale frame after clear, a lost wakeup, a stuck join or a push accepted
after shutdown fails the test. Frames are already due. The ordinary tests
exercise timed waits and real thread scheduling separately.

## Live profiles

```sh
cargo harness --list
cargo harness --scenario game-switch --seed 42 --check --out harness-report/game
cargo harness --overlap --chaos 15m --seed 13 --check --out harness-report/bursts
cargo harness --scenario overnight-stream --seed 7 --check --out harness-report/long
```

Profiles default to `game-1440p60`, JPEG quality 90 and a 940 Mbit/s
relay. Use `--only game-1080p60 --load 0` on a small runner. Each fixed
profile warms up, runs one sequence without waiting between its actions,
then measures recovery and ten seconds of continuous output. Read
`summary.md`, `report.json` and `chaos-<workload>.jsonl` together.
The JSON lines record individual bursts. A setup error or interrupted
burst can end the run before the next line is written.

| Profile | Stimulus and additional checks |
|---|---|
| `game-switch`, `overloaded-gaming-pc` | Delay audio, interrupt video, stall the link and move timestamps back. The latter also blocks capture for up to one second. |
| `overloaded-streamer`, `recording-pressure` | Slow frame consumption and jitter capture timestamps. Recording pressure adds two busy cores. |
| `audio-buffer-staircase` | Vary sender buffering between 0 and 213 ms, stall repeatedly at the peak, release the queue and build it again. |
| `device-recovery` | Interrupt audio for 50 ms through 30 s, jump its clock both ways and independently pause video. The engine loopback suite also changes rate, channels and packet size across real silence. |
| `track-desync`, `multi-receiver` | Check five independent audio subscriptions alongside the picture. Recreate a track and picture, or stall a seventh video-only peer while requiring fresh media on the healthy one. |
| `display-change`, `alt-tab`, `scene-switch-storm` | Change frame rate, size, range and pixel format. Also jump timestamps on alt-tab or recreate the receiver on scene changes. |
| `codec-switch` | Restart through H.264, HEVC and JPEG. Requires both video encoders and fresh output at each stage. |
| `bad-wifi`, `asymmetric` | Interrupt receiver-to-sender traffic. Bad Wi-Fi also cycles bandwidth and delivery stalls. |
| `failover-under-load`, `path-flapping` | Require live media on a discovered standby while the active path is silent. The second profile repeats this three times. Missing discovery fails these named runs. |
| `router-restart`, `double-reconnect`, `shutdown-storm` | Silence all paths and restart the sender, or repeatedly cut a message and recreate both endpoints. |
| `sleep-wake` | Stop the sender for 6.5 s, expect exactly one clear after the five-second hold and recover on a new port. |
| `idle-to-motion` | Hold the scene still for 30 minutes, checking delivery with a changing stamp, then resume motion. |
| `overnight-stream` | Alternate random bursts with up to seven checked ten-second windows for eight hours. |

`--overlap` picks short sequences, with ten seconds of checked playback
between bursts. It and the overnight run omit the dedicated codec,
idle, device, sleep and long buffering tests. They skip standby-only
sequences where discovery is unavailable. Use `--chaos <duration>` to
set the overlap run length or override either long profile. Durations
include warm-up and final observation. A burst already underway finishes
before shutdown. The other named profiles have a fixed sequence.

## Inside OBS

Run on a machine with OBS installed. The smoke child loads the local build
with private sources and shuts down without installing the plugin.

```sh
cargo run --release -p xtask -- smoke --release --chaos 20s
cargo run --release -p xtask -- smoke --release --lifecycle 1000
```

The duration applies to source churn. Every tenth cycle waits for the
final subscription. Other cycles tear down while edits are pending.
The test holds properties open, changes tracks, pairing and monitoring,
and removes a filter around its delayed rename. Teardown must finish
within three seconds per cycle. Where measured, more than four extra
threads or descriptors after warm-up fails the test.

On macOS `--chaos` also runs two graphics tests, available individually
as `--multitrack` and `--camera-chaos`. Run the usual `smoke --release`
separately for the full existing smoke suite.

* Four independent stereo signals pass through raw OBS mixer callbacks.
  One track buffers and stalls while another is recreated. Holding all
  four tracks back by 100 ms must raise the delay on the video-only
  source. The picture must return to its original delay when the sound
  catches up. The final ten seconds must have continuous, correctly routed
  markers with at most 5 ms skew and no OBS-wide buffering increase.
* A synthetic camera passes through the plugin's Render Delay filter.
  Rendered output must keep changing through clock jumps, repeats and
  resets. Gaps over 100 ms fail outside the intentional 200 ms pause,
  where the measured gap must be between 150 and 300 ms. If OBS lags more
  than a tenth of its frames, as on a slow software renderer, the test
  only requires that the camera is still running after the last fault.

## Linux packet loss

```sh
cargo build --locked --release -p harness
sudo scripts/chaos-netem.sh
```

Run on Linux with iproute2, network namespace support and the NetEm
queue discipline available. The script creates a fresh network namespace
and brings up only loopback. It adds jitter, burst loss and a deep queue
over the live bad-Wi-Fi sequence. It saves kernel counters in
`harness-report/netem/netem.txt` and fails if no drops were observed.
The host's network configuration stays untouched.

## macOS bridge removal

On a Mac with Wi-Fi and local discovery available, start a temporary
VM or container that creates a bridge. With it running, check the
interface classifications and run the multi-receiver burst with
discovery enabled.

```sh
cargo test -p engine --lib print_this_machines_links -- --ignored --nocapture
cargo harness --overlap --chaos 31s --seed 7 --check --out harness-report/bridge
```

Check that the bridge is virtual and the Wi-Fi interface is wireless.
Stop the temporary VM about 20 seconds into the stream, during the
ten-second recovery window. Confirm the event log shows `multi-receiver`
and the summary shows continuous audio and video. The sender restart
in this burst normally accounts for a second connection. Losing an
unused VM bridge should cause no further reconnect. The fixed
`--scenario multi-receiver` run uses loopback only and serves as a control.

To exercise an interface appearing mid-stream, run the following and
bring the VM up at 29 seconds, then stop it at 55 seconds. A healthy
Wi-Fi stream should stay on Wi-Fi throughout the bridge change.

```sh
cargo harness --overlap --chaos 90s --seed 13 --check --out harness-report/bridge-change
```

## Two-machine checks

The profiles model the effects of scene, game, recording and hardware
changes. Use a disposable OBS profile and collection on two physical
machines to exercise drivers, the frontend and the actual network.

1. Stream 1440p60 JPEG Q90 with separate game, chat, microphone and music
   tracks. Record a flash and click on the receiver before and after each
   fault. Check channel identity, lip sync, freeze duration and the
   receiver's delay and buffering counters.
2. Launch and exit a game, switch fullscreen modes, change display refresh
   rate and start and stop a local recording. Repeat on the available
   hardware H.264 and HEVC encoders. Check output colour, frame order
   and CPU fallback when hardware is unavailable.
3. Unplug and reattach a USB camera and microphone, change the audio
   device rate, sleep and wake each host, then switch between Ethernet
   and Wi-Fi with and without a standby. Check that the selected sender
   returns, the held frame clears only after expiry and audio catches up.
4. Switch scene collections with properties open, duplicate and delete
   sources, rename a sender and restart OBS. Check saved settings, routes,
   monitoring and delay filter ownership. Also try different compatible
   plugin versions and two senders with the same display name.
5. Keep OBS logs, versions, device names, timestamps and the recording
   with the result. Redact private addresses and credentials before sharing.

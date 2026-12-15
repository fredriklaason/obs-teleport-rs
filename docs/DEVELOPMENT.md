# Development

CI runs unit tests, loopback tests between a real sender and
receiver, golden protocol fixtures, and a smoke test that loads the plugin
into OBS's own libobs. The release workflow installs every package and
smoke-tests the installed plugin on macOS, Windows x64 and Linux x86_64.

The toolchain is pinned in `rust-toolchain.toml`. For `bindgen`, install
libclang via Xcode on macOS, `libclang-dev` on Debian/Ubuntu or LLVM
on Windows.

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo xtask bundle            # target/debug/obs-teleport-rs.plugin (macOS) or target/debug/obs-teleport-rs/
cargo xtask smoke             # load the bundle into a headless libobs from the installed OBS
cargo xtask smoke --libobs /path/to/libobs
cargo xtask smoke --bundle <installed .plugin or plugin folder>
cargo xtask package           # release package for this OS in dist/
cargo harness                 # stream test patterns, write harness-report/index.html
```

`cargo harness` runs the real sender and receiver over localhost and writes a
visual report with latency charts, sampled frames and difference images. See
[the harness guide](HARNESS.md).

`cargo xtask smoke` starts libobs with a temporary config folder, loads the
plugin with `obs_open_module`/`obs_init_module`, checks every source, filter
and output type, and connects a receiver source to a sender filter on
localhost. It does not touch your OBS profile or plugin folder.

On macOS the smoke test adds 100 ms of sender audio buffering in both
playback modes. A third run stalls audio for 100 ms every 333 ms while
video continues. Each run checks for at least 50 distinct tones out of
60 in OBS's mix before the change and in the final second. Immediate
playback must also meet that threshold 0.6–1.6 s after the change.
Any new audio buffering in the receiving OBS fails the check. Run
`cargo run --release -p xtask -- smoke --release` for an optimized sender
and plugin.

Run `cargo test -p engine --lib audio_timeline` for deterministic timing
tests on any platform. The `audio_timeline::tests::chaos` cases count
silent mixer windows during repeated stalls, two increases in sender
buffering, jitter and a backlog draining. They exercise 480, 800 and
1,024 samples per packet and check that extra delay subsides when
delivery returns to normal.

The same suite runs 20,000 deterministic scheduler cases with 44.1, 48
and 96 kHz audio, clock drift up to ±500 ppm, varying mixer offsets,
sender buffering and recurring stalls. Every packet in the last eight
seconds of each 16-second case must be scheduled. The default seed is 7.
To try another sequence or replay a failure, run
`TELEPORT_AUDIO_SEED=42 cargo test -p engine --lib jitter_near_the_deadline`.

To reproduce the intermittent dropouts from 1.8.3, run
`cargo test -p engine --lib audio_timeline::tests::buffered_`. The tests
run the simulated OBS mixer at ten offsets with 95 and 110 ms of picture
delay. They check both 60 Hz packets and 1,024-sample OBS blocks with
up to 6 ms of jitter. Once playback settles, every packet must reach OBS
and every mix window must play samples.

On macOS, run `cargo xtask smoke --drift --bundle <bundle.plugin>` to
exercise clock differences and stalls for several minutes. Use the same
build profile for the test sender on both versions. The report measures
from each scheduled input timestamp to the OBS render tick and audio mix.
It also records how far behind schedule the sender got and the longest
silence inside the test signal. These can expose a missed audio window
even when all packets arrive and the ten-second medians stay steady.

Follow the [release checklist](RELEASING.md) to prepare a new version.

Building `media` needs a C compiler, CMake and, on x86_64, NASM. The
build compiles libjpeg-turbo from source with SIMD and uses its headers
for the planar JPEG encoder.

For source churn, camera timestamp faults and four simultaneous raw mixer
outputs, see [Reliability tests](RELIABILITY.md#inside-obs).

## Layout

| Path | Contents |
|---|---|
| `crates/obs-sys` | Raw libobs bindings generated from vendored OBS 32.0.0 headers (`vendor/VENDOR.md`) |
| `crates/obs` | Safe layer over libobs: sources, filters, raw outputs, properties, frontend, logging, panic guard |
| `crates/proto` | Wire protocol (version in `PROTOCOL_VERSION`) and the mDNS record |
| `crates/media` | Pixel layouts, JPEG with alpha, and H.264/HEVC decode through OBS's FFmpeg |
| `crates/engine` | Discovery, sender and receiver; no OBS dependency |
| `crates/plugin` | The OBS module (`cdylib`) |
| `crates/harness` | Visual test harness: test card, scenarios, HTML/JSON report |
| `xtask` | Bundling, release packages and the headless smoke test |
| `assets/readme` | Run `python3 assets/readme/make.py` to redraw the diagrams in light and dark |

## Performance

The [buffered playback tests](PERFORMANCE.md#the-target-moves-only-for-lasting-changes-19)
measure between two OBS render ticks, including sender readback and the
wait for playback. At 1440p60 over simulated gigabit, 1.9 picked a 37 or
38 ms target in five connections, where 1.8.8 picked 45 to 50 ms. Median
video delay ranged from 35.8 to 44.3 ms. The
[stage timings from 1.8.5](PERFORMANCE.md#where-the-50-ms-goes) show how
much of a 50 ms target went to sender readback, frame delivery and playback.

The [1.8.5 harness tests](PERFORMANCE.md#frame-delivery-in-185)
below measure from `push_video` to decoded frame hand-off over localhost
at JPEG Quality 90. They exclude OBS readback and playback. Each run lasted 8 s
on an Apple M5 Pro with one core kept busy. The 1440p row uses the
median of three runs and the others use one run each. CPU covers both
ends as a percentage of the whole 18-core machine. Game bitrates are
averages over the pan. The other rates sample the last second.

| Stream | Latency p50 / p95 | Bitrate | CPU |
|---|---|---|---|
| 1080p60, game-like scene in a fast pan | **1.23 / 1.51 ms** | 317 Mbit/s | 3.2 % |
| 1080p60, test card | 0.91 / 1.34 ms | 250 Mbit/s | 2.6 % |
| 1080p60, test card, encrypted (Paired) | 1.01 / 1.23 ms | 246 Mbit/s | 2.6 % |
| 1440p60, game-like scene | **1.75 / 1.91 ms** | 494 Mbit/s | 5.1 % |
| 4K60, game-like scene | **2.86 / 3.14 ms** | 916 Mbit/s | 9.8 % |
| 720p60 overlay with transparency | 1.64 / 1.95 ms | 324 Mbit/s | 2.9 % |

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../assets/readme/strip-streaming-dark.svg">
    <img src="../assets/readme/strip-streaming.svg" width="880" alt="Where a 1440p60 frame's time goes over gigabit, p50. Whole frames (1.1): encode 0.8 ms, about 9 ms on the wire, decode 0.8 ms, 11.0 ms in all. Strip streaming (1.2): about 45 strips, each sent as soon as it is coded and decoded as soon as it lands, so coding overlaps the wire: 10.0 ms in all">
  </picture>
</p>

The encoder works on several strips at once. Each strip can be sent and
decoded as soon as it is ready, so encoding, transit and decoding overlap.
The [design notes](DESIGN.md#jpeg-path) cover the wire format and
the [performance log](PERFORMANCE.md) includes stability tests, CPU
measurements and comparisons with older versions.

See [Which network?](SETUP.md#which-network) for simulated Ethernet
links and the [harness guide](HARNESS.md) to measure latency, quality
and recovery on your own machine.

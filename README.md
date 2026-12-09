# obs-teleport-rs

An OBS Studio plugin that sends scenes and sources from one OBS to another over
the LAN. It is a Rust rewrite of [obs-teleport](https://github.com/fzwoch/obs-teleport)
with hardware codecs, authenticated transport and a measured latency readout.
It is not wire-compatible with upstream Teleport.

Requires OBS Studio 32.0 or newer on macOS (Apple silicon and Intel), Windows
(x64, arm64) or Linux (x86_64, aarch64). Both ends must run Teleport RS.

What it does:

- Sends JPEG, HEVC or H.264 video. HEVC and H.264 use OBS's hardware
  encoders and decode through the FFmpeg that OBS ships.
- Encrypts with a pairing code when you choose Paired mode.
- Times frames with synced clocks and shows the measured latency.
- Keeps transparency with JPEG, for overlays.
- Sends extra canvases and up to six audio tracks from the program.

It has not yet been tested between two machines; see [Status](#status).

## Performance

JPEG, quality 90, sender and receiver over localhost on an Apple M5 Pro
(18 cores, one kept busy as OBS's rendering would). Latency runs from the
frame entering the sender to the decoded frame reaching OBS on the
receiver. CPU is both ends together, in % of one core.

| Stream | Latency p50 / p95 | Bitrate | CPU |
|---|---|---|---|
| 1080p60, game-like scene in a fast pan | **1.6 / 1.8 ms** | 161 Mbit/s | 58 % |
| 1080p60, test card | 1.3 / 1.6 ms | 135 Mbit/s | 44 % |
| 1080p60, encrypted (Paired) | 1.6 / 1.8 ms | 139 Mbit/s | 48 % |
| 4K60, game-like scene | **3.8 / 4.2 ms** | 499 Mbit/s | 185 % |
| 720p60 overlay with transparency | 1.8 / 2.0 ms | 165 Mbit/s | 55 % |

- **5× lower latency than 1.0.0** at 1080p60 (p95 8.0 → 1.6 ms) and 6.5×
  at 4K60 (28.6 → 4.4 ms). Each frame is coded in up to 16 strips at once
  and stitched into one standard JPEG, so 1.0.0 receivers still decode it.
- **No frame lost in 10 minutes**: 36,000 of 36,000 1080p60 frames
  arrived, in order, none repeated.
- **Busy machines**: with every core loaded, as under a game, 1080p60
  p95 stays at 10–15 ms and nothing is dropped. On a 4-vCPU Linux CI
  runner, 1080p60 p95 is 5–6 ms.
- **Bounded memory**: a sender holds at most four raw frames (12 MB at
  1080p) plus 500 ms of encoded video per receiver; a receiver decodes
  into one reused frame. A slow receiver drops frames instead of queueing.
- **Picture quality**: 35.8 dB PSNR on the game scene at quality 90 (the
  default), 42.9 dB for overlay alpha.

On a real LAN, add wire time: a 1080p frame is about 300 KB, 2.5 ms on
gigabit Ethernet. Every number comes from `cargo harness`
([docs/HARNESS.md](docs/HARNESS.md)); the log of each change is in
[docs/PERFORMANCE.md](docs/PERFORMANCE.md).

## Install

Download the package for your system from
[Releases](https://github.com/fredriklaason/obs-teleport-rs/releases) and quit
OBS first.

| System | Package | Steps |
|---|---|---|
| macOS | `…-macos-universal.zip` | Unzip, then right-click `install.command` → Open. It copies the plugin to `~/Library/Application Support/obs-studio/plugins` and clears the download quarantine. `uninstall.command` removes it. |
| Windows | `…-windows-x64-installer.exe` (or `arm64`) | Run it. It installs for all users to `C:\ProgramData\obs-studio\plugins\obs-teleport-rs` and adds an uninstaller to Apps & features. The `.zip` holds the same folder for copying by hand. |
| Linux | `…-linux-x86_64.tar.gz` (or `aarch64`) | Unpack, then run `./install.sh`. It copies the plugin to `~/.config/obs-studio/plugins`; `./install.sh --uninstall` removes it. Needs glibc 2.39 (Ubuntu 24.04 or newer). The Flatpak OBS is not supported. |

The packages are not notarized or code-signed by a publisher; see
[docs/SIGNING.md](docs/SIGNING.md) for what that means on each system.

On Windows, the firewall asks once whether OBS may accept connections when the
first sender starts. Allow it on private networks.

## Use

**Two-PC streaming in two steps.** On the gaming PC, open Tools → Teleport
RS and tick "Send this OBS's output". On the streaming PC, add a Teleport RS
source and pick the gaming PC's stream. The defaults (JPEG at quality 90,
Open, audio track 1) suit a wired home network. Every setting has a tooltip,
and each settings window has a Help button that opens this page.

**Send.** Pick one:

- Whole output: Tools → Teleport RS → "Send this OBS's output". This dialog
  also chooses the codec, the audio tracks and any extra canvases to send.
  Nothing is encoded until a receiver connects.
- One source: add the "Teleport RS" filter to it, or "Teleport RS (Video)" or
  "Teleport RS (Audio)" for one half. These filters work on async sources
  such as cameras and media.
- A scene or another sync source: add "Teleport RS (Any Source)".

Each sender has these settings:

| Setting | Meaning |
|---|---|
| Stream Name | The name receivers see; blank uses the computer's name |
| Codec (whole output only) | JPEG: lowest delay, needs wired gigabit. HEVC or H.264: OBS's hardware encoder, far less bandwidth, for Wi-Fi |
| JPEG Quality or Bitrate | JPEG quality (90: about 160 Mbit/s at 1080p60), or the HEVC/H.264 bitrate in Mbps |
| Security | Open (default; no encryption, for trusted networks) or Paired (encrypted, needs the sender's code) |
| Pairing Code | Paired mode: copy this to the receiver. Clearing the field makes a new code and disconnects every receiver. |

**Receive.** Add a "Teleport RS" source and pick the sender under Stream. In
Paired mode, paste the sender's pairing code. The source's properties show
the codec, whether the link is encrypted, and the measured latency. "Audio
Track" picks which of the sender's tracks to play. "Show frames as soon as
they arrive" skips OBS's buffering: a little sooner, but motion can stutter
and audio can drift, so leave it off for streaming.

Senders announce themselves over mDNS. If discovery is blocked on your
network, open "Show Advanced" and enter the sender's address as
`host:port` under "Manual Address". The port is in the sender's advanced
settings.

**Reporting a problem.** Teleport RS writes to OBS's own log: one line a
minute per connection with latency, frame rate, bitrate and drops, and a
summary when the connection ends (about 13 KB per hour). After a stream, use
Help → Log Files → Upload Current Log File in OBS on both computers and send
the two links. If OBS was restarted since, use Show Log Files and pick the
log from that session.

## Status

Every feature is covered by automated tests: unit
tests, loopback tests between a sender and a receiver in one process, golden
protocol fixtures, and a smoke test that loads the plugin into OBS's own
libobs. The release workflow installs every package and smokes the installed
plugin on macOS, Windows and Linux x86_64.

Not yet covered: OBS's graphics paths (views, canvases, hardware encoders)
run only inside the OBS app, so the program sender, the Any Source filter and
HEVC/H.264 have not been run end to end, nor between two machines. Report
problems as [issues](https://github.com/fredriklaason/obs-teleport-rs/issues).

## Development

The toolchain is pinned in `rust-toolchain.toml`. `bindgen` needs libclang:
Xcode on macOS, `libclang-dev` on Debian/Ubuntu, LLVM on Windows.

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
[docs/HARNESS.md](docs/HARNESS.md).

`cargo xtask smoke` starts libobs with a temporary config folder, loads the
plugin with `obs_open_module`/`obs_init_module`, checks every source, filter
and output type, and connects a receiver source to a sender filter on
localhost. It does not touch your OBS profile or plugin folder.

Releases: see [docs/RELEASING.md](docs/RELEASING.md).

Building `media` needs CMake and, on x86_64, NASM (libjpeg-turbo is built from
source with SIMD).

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

## Licence

GPL-2.0-or-later, the same as OBS Studio and upstream Teleport.

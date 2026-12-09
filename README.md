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
- Encrypts with a pairing code by default.
- Times frames with synced clocks and shows the measured latency.
- Keeps transparency with JPEG, for overlays.
- Sends extra canvases and up to six audio tracks from the program.

It has not yet been tested between two machines; see [Status](#status).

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

**Send.** Pick one:

- Whole output: Tools → Teleport RS → "Teleport Enabled". This dialog also
  chooses the audio tracks and any extra canvases to send.
- One source: add the "Teleport RS" filter to it, or "Teleport RS (Video)" or
  "Teleport RS (Audio)" for one half. These filters work on async sources
  such as cameras and media.
- A scene or another sync source: add "Teleport RS (Any Source)".

Each sender has these settings:

| Setting | Meaning |
|---|---|
| Identifier | The name receivers see |
| Codec | JPEG (any receiver, lowest delay, most bandwidth), HEVC or H.264 (hardware, far less bandwidth) |
| Quality or Bitrate | JPEG quality, or the HEVC/H.264 bitrate in Mbps |
| Security | Open (default; no encryption, for trusted networks) or Paired (encrypted, needs the sender's code) |
| Pairing Code | Paired mode: copy this to the receiver. Clearing the field makes a new code and disconnects every receiver. |

**Receive.** Add a "Teleport RS" source and pick the sender under Stream. In
Paired mode, paste the sender's pairing code. The source's properties show
the codec, whether the link is encrypted, and the measured latency. "Audio
Track" picks which of the sender's tracks to play. "Low latency (unbuffered)"
skips OBS's jitter buffer.

Senders announce themselves over mDNS. If discovery is blocked on your
network, open "Show Advanced" and enter the sender's address as
`host:port` under "Manual Address". The port is in the sender's advanced
settings.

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

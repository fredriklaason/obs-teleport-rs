<p align="center">
  <img src="assets/logo.svg" width="128" height="128" alt="Teleport RS logo">
</p>

<h1 align="center">Teleport RS</h1>

<p align="center">
  <strong>Send video and audio from one OBS to another over your local network,<br>
  with about 2&nbsp;ms of processing delay.</strong>
</p>

<p align="center">
  <a href="https://github.com/fredriklaason/obs-teleport-rs/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/fredriklaason/obs-teleport-rs?style=flat-square&color=6D4CFF"></a>
  <a href="https://github.com/fredriklaason/obs-teleport-rs/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/fredriklaason/obs-teleport-rs/ci.yml?branch=main&style=flat-square&label=CI"></a>
  <a href="https://github.com/fredriklaason/obs-teleport-rs/releases"><img alt="Downloads" src="https://img.shields.io/github/downloads/fredriklaason/obs-teleport-rs/total?style=flat-square&color=14C8E8"></a>
  <img alt="OBS 32 or newer" src="https://img.shields.io/badge/OBS-32%2B-302E31?style=flat-square&logo=obsstudio&logoColor=white">
  <img alt="Windows, macOS, Linux" src="https://img.shields.io/badge/Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-supported-2ea44f?style=flat-square">
  <a href="LICENSE"><img alt="Licence: GPL-2.0-or-later" src="https://img.shields.io/badge/licence-GPL--2.0--or--later-blue?style=flat-square"></a>
</p>

<p align="center">
  <a href="https://github.com/fredriklaason/obs-teleport-rs/releases/latest"><strong>Download</strong></a>
  &nbsp;·&nbsp; <a href="#install">Install</a>
  &nbsp;·&nbsp; <a href="#quick-start">Quick start</a>
  &nbsp;·&nbsp; <a href="#troubleshooting">Troubleshooting</a>
  &nbsp;·&nbsp; <a href="#performance">Performance</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/readme/overview-dark.svg">
    <img src="assets/readme/overview.svg" width="880" alt="On the gaming PC, Teleport RS sends OBS's program output with its audio tracks and canvases, one source with alpha, or a whole scene. It travels as JPEG, HEVC or H.264 over Ethernet or Wi-Fi, found by name, optionally encrypted: 6.4 ms end to end at 1080p60 over gigabit. On the streaming PC a Teleport RS source shows the picture, Audio Track sources give each track a fader, and the streaming PC streams and records">
  </picture>
</p>

Built for two-PC streaming: play on one computer, stream from the other,
connected by a network cable instead of a capture card.

- **As quick as a capture card, without one.** Picture and sound play on
  the streaming PC about 45 ms after the gaming PC's OBS renders the
  frame, about 30 ms with the experimental Faster Frame Capture. Coding
  and decoding take under 2 ms of that at 1080p60; the rest is the
  network, the sending OBS handing the frame over, and room to spare so
  every frame plays evenly. See [Performance](#performance).
- **Lip sync built in.** Picture and every audio track play at one fixed
  delay, the same for the whole connection, and the source can delay the
  streaming PC's microphone and camera by that same amount, so voice,
  face and gameplay line up.
- **Every audio track on its own fader.** Game, voice chat, music and
  microphone each arrive as their own source on the streaming PC, in sync
  with the picture, and alerts can go back to the gaming PC's headset.
- **No setup.** Senders show up by name on the receiving computer; no IP
  addresses or ports to type. A cable straight between the two PCs is
  found and used on its own, the faster link first.
- **Whole output or one source.** Send OBS's program output with its audio
  tracks and extra canvases, a vertical one too, or a single scene,
  camera or overlay, with transparency.
- **Rides out a bad moment.** A dropped connection freezes the last frame
  instead of flashing black, a receiver whose cable is pulled moves to
  the sender's Wi-Fi with the picture frozen for under a second (and back
  to the cable when it returns, with no freeze), JPEG can lower its quality
  instead of dropping frames when the network is busy, and HEVC or H.264
  through OBS's hardware encoders suit Wi-Fi.
- **Optional encryption** with a pairing code for shared networks.
- **Tested hard.** No frame lost in 10 minutes of 1080p60, and an
  hour-long stress test pushed 11 hours of 1080p60 frames through with
  flat memory and sample-exact audio.

Works with OBS Studio 32.0 or newer on Windows (x64, arm64), macOS (Apple
silicon and Intel) and Linux (x86_64, aarch64). Both computers need Teleport
RS. It is a Rust rewrite of [obs-teleport](https://github.com/fzwoch/obs-teleport)
and does not connect to the original plugin.

## Install

Download the package for your system from
[Releases](https://github.com/fredriklaason/obs-teleport-rs/releases) and quit
OBS first.

| System | Package | Steps |
|---|---|---|
| macOS | `…-macos-universal.zip` | Unzip, then right-click `install.command` → Open. It copies the plugin to `~/Library/Application Support/obs-studio/plugins` and clears the download quarantine. `uninstall.command` removes it. |
| Windows | `…-windows-x64-installer.exe` (or `arm64`) | Run it. It installs for all users to `C:\ProgramData\obs-studio\plugins\obs-teleport-rs` and adds an uninstaller to Apps & features, or into a portable OBS (below). The `.zip` holds the same folder for copying by hand. |
| Linux | `…-linux-x86_64.tar.gz` (or `aarch64`) | Unpack, then run `./install.sh`. It copies the plugin to `~/.local/share/obs-studio/plugins` (OBS 33 and newer) and `~/.config/obs-studio/plugins` (OBS 32); `./install.sh --uninstall` removes both. Needs glibc 2.39 (Ubuntu 24.04 or newer). The Flatpak OBS is not supported. |

**Portable OBS on Windows** (started with `--portable` or with a
`portable_mode.txt` in its folder) does not load plugins from
`C:\ProgramData`. In the installer, pick "A portable OBS Studio in this
folder" and choose the OBS folder, the one with `bin`, `data` and
`obs-plugins` in it. Or copy everything inside the zip's `portable-obs`
folder into that folder. To remove it, run
`plugins\obs-teleport-rs\uninstall.exe` in the OBS folder. Silent installs take
`/S /PORTABLE="D:\OBS"`.

The packages are not notarized or code-signed by a publisher; see
[docs/SIGNING.md](docs/SIGNING.md) for what that means on each system.

On Windows, the firewall asks once whether OBS may accept connections when the
first sender starts. Allow it on private networks.

To update, install the new package over the old one with OBS closed.

## Quick start

1. **Gaming PC:** Tools → Teleport RS → tick "Send this OBS's output".
2. **Streaming PC:** in a scene, add a source (+) → Teleport RS → pick the
   gaming PC under Stream.

That's it. The defaults (JPEG at quality 90, no encryption, audio track 1)
suit a wired home network. Hover over the help icons for tips. Each
settings window has a **Setup guide** button that opens this page.

## Two-PC streaming without a capture card

Keep OBS on the gaming PC as you use it today, with your scenes, hotkeys,
game capture and scene switching, and let the streaming PC do the stream
encode and the recording.

| PC | Does |
|---|---|
| Gaming PC | Runs your scenes as usual and sends OBS's output. |
| Streaming PC | One scene with a Teleport RS source; streams and records it with any encoder and settings. |

Compared with a capture card:

| | Teleport RS | Capture card |
|---|---|---|
| Delay on the streaming PC | About 45 ms after the gaming PC's OBS renders the frame (about 30 ms with the experimental Faster Frame Capture), fixed for the whole connection | Varies by card and mode; [measured in OBS](https://obsproject.com/forum/resources/capture-card-documentation-latency-decode-modes-formats-more.777/) at several frames for many cards |
| Audio | Every audio track as its own source with its own fader, in step with the picture | The gaming PC's sound as one mix |
| Microphone and camera on the streaming PC | Delayed to match the gameplay by the source itself | Lined up by hand with a Sync Offset |
| Picture | Any canvas size and frame rate, extra canvases (a vertical one too), single sources with transparency | What the card accepts over HDMI, one display |
| Display setup | None | Mirror or duplicate a display; HDCP can blank the picture |
| Alerts in the gaming PC's headset | Sent back over the same network | Needs a separate audio path |
| Hardware | A network cable; a €20–30 2.5 GbE adapter for 4K60 with JPEG | The card |
| On the gaming PC | OBS with your scenes, sending its output | Nothing |

What stays on the gaming PC is OBS's own rendering of your scenes; what
moves is the stream encode. Teleport RS itself is light: sender and
receiver together use about 3.5 % of an 18-core machine at 1080p60 (see
[Performance](#performance)). Browser sources such as alerts and widgets cost CPU
and GPU on the gaming PC; to spare it, add them to the streaming PC's scene
on top of the Teleport RS source instead.

Audio: the receiving source plays one of the sender's audio tracks (track 1
by default, under Audio Track), so mix everything you want on stream into
that track, or give each its own fader on the streaming PC (see
[Separate audio on the streaming PC](#separate-audio-on-the-streaming-pc)).
OBS on the gaming PC must be running for the stream to have a picture.

## Use

**Send.** Pick one:

- Whole output: Tools → Teleport RS → "Send this OBS's output". This dialog
  also chooses the codec, the audio tracks and any extra canvases to send.
  Nothing is encoded until a receiver connects.
- One source: add the "Teleport RS" filter to it, or "Teleport RS (Video)" or
  "Teleport RS (Audio)" for one half. These filters work on async sources
  such as cameras and media.
- A scene or another sync source, such as Display Capture: add "Teleport RS
  (Any Source)" under Effect Filters.

The **Stream** section shows who is receiving the stream. Click
**Refresh status** for current queue times, drops and link estimates.
Changes in Tools take effect when you click OK. Filter edits apply
automatically.

Video settings appear only on senders that can send video.

| Setting | Meaning |
|---|---|
| Stream Name | The name receivers see. Blank uses the name people know the computer by: the Mac's name as AirDrop shows it, or on Windows the device name, with a generated DESKTOP-… name shown as "Fredrik's PC" |
| Codec (whole output only) | JPEG: lowest delay, needs wired gigabit. HEVC or H.264: OBS's hardware encoder, far less bandwidth, for Wi-Fi |
| JPEG Quality or Bitrate | JPEG quality (90: about 300 Mbit/s at 1080p60, 500 at 1440p60), or the HEVC/H.264 bitrate in Mbps |
| Lower quality to avoid drops (JPEG) | Off by default. When on, JPEG Quality is the most the sender uses: when the network can't keep up, it lowers quality in steps (to 70 at the lowest) instead of dropping frames, and raises it again once the network is clear. Tools → Teleport RS shows the quality while it is lowered |
| Keyframe Interval (HEVC/H.264, under Show Advanced) | 2 s by default. Fewer keyframes lower latency and sharpen the picture; 1 s lets receivers catch up fastest, 4 s waits up to 4 s to catch up above 65 Mbps |
| Faster Frame Capture (Tools → Teleport RS, JPEG, under Show Advanced) | Experimental, off by default. Reads each frame from the GPU as soon as OBS draws it, about 14 ms sooner at 60 fps than OBS hands it to outputs, so receivers play with a shorter delay. Scales and converts it on the GPU as OBS does for its own outputs, so receivers get the same picture. Needs an 8-bit colour format; otherwise OBS's output is used and the log says why. It logs its timings once a minute: if "graphics held" stays above 1 ms or OBS reports lagged frames, raise Read Back After. OBS's output settings are not locked while it runs |
| Security | Open (default; no encryption, for trusted networks) or Paired (encrypted, needs the sender's code) |
| Pairing Code | In Paired mode, click Show, then copy the code to your receiver. Keep it off stream. Clearing the field creates a new code and disconnects every receiver. |

**Receive.** Add a "Teleport RS" source and pick the sender under Stream.
In Paired mode, paste the sender's pairing code. Click OK to connect.

- **Connection** shows the network, encryption, codec, actual audio track
  and playback timing. Latency measures capture through decoding. Playback
  delay is how long after capture the picture and sound play. Click
  **Refresh** to update the stream list and readings.
- **Playback** lets you choose an audio track and what to show on disconnect.
  Leave **Show frames immediately** off for smoother motion and local device
  sync. Turning it on reduces delay but can cause stutter on an uneven link.
- **Show Advanced** reveals manual network settings. On video sources it
  also shows the timing breakdown, frame counts for this connection and
  playback totals for the life of the source.

**Picture and sound play a fixed delay after capture.** For the first
second of a connection the source watches how late frames arrive, then
picks a delay with room to spare (the second-latest arrival, so one
held-up frame does not count, plus half a frame and 6 ms, rounded up to
5 ms steps) and keeps it for the whole
connection. Its sound and every Teleport RS Audio Track source of the same
sender play at the same delay, so the tracks stay in step with the
picture; when the picture source picks a new delay, on a reconnect or
when "Show frames immediately" changes, the tracks follow it.
The picture can only change on one of OBS's render ticks, so it lands up
to half a frame before the delay or half a frame and 3 ms after it (8 and
11 ms at 60 fps).

"On disconnect" decides what the source shows while the
connection is down, for example while the sending OBS restarts its output
after a codec change or the network drops for a moment. By default it
keeps the sender's last frame for 5 s and then shows nothing, so a short
interruption freezes the picture on stream instead of flashing black.
"Hold last frame until reconnect" keeps the picture until the sender returns.
"Show nothing" clears it immediately.

### Separate audio on the streaming PC

To mix the gaming PC's game, voice chat, music and microphone separately on
the streaming PC, each on its own fader:

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/readme/audio-tracks-dark.svg">
    <img src="assets/readme/audio-tracks.svg" width="880" alt="On the gaming PC, game, voice chat, music and microphone each go to their own track. On the streaming PC a Teleport RS source set to Audio Track None carries the picture, and one Teleport RS Audio Track source per track gives each its own fader. Each audio connection carries no video, about 3 Mbit/s. Back the other way, an alert source on the streaming PC with the Teleport RS (Audio) filter plays in the gaming PC's headset through a Teleport RS source set to Play Only on This PC, which sends it back in no track">
  </picture>
</p>

- **By track.** On the gaming PC, put each in its own audio track (Edit →
  Advanced Audio Properties) and tick those tracks in Tools → Teleport RS.
  On the streaming PC, add a "Teleport RS Audio Track" source per track,
  each with the same Stream and its own Audio Track. These connections
  carry no video, about 3 Mbit/s each, and stay in sync with the
  picture. Set the "Teleport RS" source's Audio Track to "None (video
  only)" so nothing plays twice.
- **By source.** Add the "Teleport RS (Audio)" filter to a source on the
  gaming PC (Discord, music, a microphone) and receive it with a "Teleport
  RS" source on the streaming PC. Each is its own stream.

**A microphone and camera on the streaming PC** are live, while the
gameplay they react to arrives the delay later, so voice and face come
slightly early. Under **Sync local devices with the stream**, pick a
**Microphone** and **Camera**. Teleport RS delays them to match the
incoming video. The lists show only devices: the
microphone list has Mic/Aux, Audio Input Capture, JACK Input Client and
cameras with sound, the camera list Video Capture Device, capture card,
Blackmagic and NDI sources. A microphone that OBS does not capture yet needs one of those
first (Settings → Audio → Mic/Auxiliary Audio, or an Audio Input Capture
source).

- the microphone's Sync Offset (Edit → Advanced Audio Properties) gets the
  delay added to the offset you set yourself, which is kept;
- the camera gets a Video Delay (Async) filter named Teleport RS Delay.

Both get the same amount, so however you have lined up microphone and
camera with each other stays as it is: a camera that lags the microphone
takes the difference in the microphone's Sync Offset, one that leads it in
that filter's Delay, and Teleport RS keeps both.
The delay counts from the moment the gaming PC's OBS rendered the frame;
if the voice still leads, add a frame or so for the game's capture and
the monitor to the microphone's Sync Offset and to the filter. Deleting
the Teleport RS source, or choosing None, takes back what it added. With
"Show frames immediately" on there is no fixed delay, so
the source takes back what it added. Pick a microphone or camera in one
Teleport RS source only: two sources that pick the same one each add
their delay to it.

An audio-track source needs Teleport RS of this version or newer on the
sending PC to save the bandwidth; an older sender sends its video too,
which the source drops. The Connection section flags this.

**Alerts in your headset.** To hear the streaming PC's alerts on the
gaming PC, add the "Teleport RS (Audio)" filter to the alert source on the
streaming PC and a "Teleport RS" source on the gaming PC that receives it.
In that source, tick **Play Only on This PC (Monitoring)**: it turns on the
source's Audio Monitoring and unticks all its tracks in Advanced Audio
Properties, so you hear the alerts on OBS's monitoring device (Settings →
Audio → Advanced) and the gaming PC sends them nowhere. Unticking ticks
the tracks again. Without it the alerts reach a track the gaming PC sends
back, and the stream hears them twice: the gaming PC's Tools → Teleport RS
dialog and the source's Playback section warn about it.

OBS 33 dropped "Monitor Only (mute output)": monitoring no longer keeps a
source out of the stream, only its unticked tracks do. The box works the
same on OBS 32 and 33.

## Which network?

JPEG gives the lowest delay, and above 1080p the network link sets most of
it: a 1440p frame takes 9 ms to cross gigabit Ethernet and under 4 ms on
2.5 GbE. Measured end to end with the harness's game scene (p50 / p95):

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/readme/latency-dark.svg">
    <img src="assets/readme/latency.svg" width="880" alt="End-to-end latency, p50 and p95: every stream stays well under one frame at 60 fps (16.7 ms), and 2.5 GbE roughly halves JPEG's delay. The numbers are in the table below">
  </picture>
</p>

| Stream | Gigabit Ethernet | 2.5 GbE |
|---|---|---|
| 1080p60, JPEG 90 | 6.4 / 6.6 ms, 322 Mbit/s | 2.9 / 3.1 ms |
| 1440p60, JPEG 90 | 10.0 / 10.2 ms, 508 Mbit/s | **4.3 / 4.6 ms** |
| 4K60, JPEG 90 | does not fit (963 Mbit/s) | 7.7 / 8.2 ms |
| 1440p60, HEVC | 9.1 / 10.2 ms, 16 Mbit/s | about the same |

- **1080p**: wired gigabit is plenty.
- **1440p**: gigabit works; 2.5 GbE halves the delay, or leaves room for
  JPEG Quality 95 (about 770 Mbit/s, visibly sharper).
- **4K60 with JPEG**: needs 2.5 GbE, or lower JPEG Quality.
- **Wi-Fi, powerline or 100 Mbit**: use HEVC or H.264.

2.5 GbE also leaves room for a higher JPEG Quality. The same game scene
over 2.5 GbE (p50 / p95, bandwidth, PSNR):

| Stream | Quality 90 | Quality 95 | Quality 100 |
|---|---|---|---|
| 1080p60 | 2.9 / 3.1 ms, 321 Mbit/s, 35.8 dB | 4.0 / 4.3 ms, 472 Mbit/s, 39.4 dB | 7.0 / 7.6 ms, 855 Mbit/s, 53.1 dB |
| 1440p60 | 4.4 / 4.7 ms, 509 Mbit/s, 36.5 dB | 6.4 / 6.7 ms, 753 Mbit/s, 39.8 dB | 11.2 / 11.7 ms, 1408 Mbit/s, 53.2 dB |
| 4K60 | 8.2 / 8.7 ms, 968 Mbit/s, 37.4 dB | 12.3 / 13.0 ms, 1511 Mbit/s, 40.4 dB | does not fit (needs more than 2350 Mbit/s) |

Quality 100 is close to indistinguishable from the source, at about twice
the bandwidth and delay of 95. On gigabit it fits only at 1080p60 (855
Mbit/s, 17.7 ms p95, no room for other traffic).

2.5 GbE is cheap: many gaming motherboards have it, and a USB or PCIe
adapter costs about €20–30. You don't need a 2.5 GbE switch. A cable
straight between the two PCs works, with nothing to set up: keep each
PC's normal connection for the internet, plug the cable in, and pick the
stream as usual. The receiver tries every way to reach the sender at once
and prefers wired connections over Wi-Fi, then faster links. The
**Network** row shows the link in use, for example "wired 2.5 Gbit/s".

## Troubleshooting

**The stream doesn't appear in the list.** Check that the sender is on
("Send this OBS's output" ticked, or the filter enabled) and that both
computers are on the same network, then click Refresh. Senders announce
themselves over mDNS, which some routers and VPNs block; then open "Show
Advanced" on the receiver and enter the sender's address as `host:port`
under "Manual Address". Give the sender a fixed Port in its advanced
settings so the address doesn't change.

**Windows doesn't connect.** The firewall asks once whether OBS may accept
connections. If you clicked away, allow OBS in Windows Defender Firewall for
private networks, and make sure the network is set to Private.

**"The direct cable to '…' is blocked."** Windows calls a cable between two
PCs an "Unidentified network" and treats it as public, and OBS was allowed
through the firewall on private networks only. On the sending PC, open
Settings → Network & internet → Ethernet, pick the cable's network and set
it to Private; or allow OBS Studio on public networks in Windows Defender
Firewall. Until then the receiver uses the other path it found, if any.

**The direct cable isn't used.** Each PC gives itself an address on the
cable when it is plugged in, and the sender announces itself there. If a
network adapter or security software filters those self-assigned
addresses, give each end a fixed address instead (for example 10.0.0.1
and 10.0.0.2, no gateway), and pick the cable under Network Interface on
the sender (Show Advanced).

**Stutter or dropped frames.** JPEG at quality 90 needs about 300 Mbit/s at
1080p60 and 500 Mbit/s at 1440p60, so it wants wired gigabit Ethernet, and
4K60 needs 2.5 GbE (see [Which network?](#which-network)). If the
sender's OBS log says "receiver lagging", the link or the receiving PC
can't keep up. If that happens only now and then (another download, a
busy switch), turn on "Lower quality to avoid drops". On Wi-Fi
or a 100 Mbit link, lower JPEG Quality or switch the codec to HEVC or
H.264. Leave "Show frames immediately" off.

**"Needs a pairing code" or "rejected the pairing code".** The sender uses
Paired mode: copy its pairing code into the receiver's Pairing Code field. A
receiver with a code set refuses unencrypted senders, so clear it for Open
senders.

**Reporting a problem.** Teleport RS writes to OBS's own log: one line a
minute per connection with latency, frame rate, bitrate, drops, audio
gaps and how often TCP had to resend, and a summary when the connection
ends (about 14 KB per hour). After a stream, use
Help → Log Files → Upload Current Log File in OBS on both computers and
paste both links into a
[problem report](https://github.com/fredriklaason/obs-teleport-rs/issues/new?template=bug_report.yml),
which also asks for the codec, resolution and network. If OBS was restarted
since, use Show Log Files and pick the log from that session.

## Picture

The test harness's game-like scene at 1080p60, as the receiver got it
over the default JPEG at quality 90:

<p align="center">
  <img src="assets/readme/game-1080p60.webp" width="720" alt="A fast pan across a grassy game-like scene with coloured shapes and HUD panels, as received">
</p>

The animation is scaled down and recompressed for this page. At full size,
a 1440p frame as sent and as received, 1:1, and their difference ×8
(black is identical); 36.5 dB PSNR:

| Sent | Received | Difference ×8 |
|---|---|---|
| ![Sent 1440p crop](assets/readme/game-1440p60-source.png) | ![Received 1440p crop](assets/readme/game-1440p60-received.png) | ![Difference ×8](assets/readme/game-1440p60-difference.png) |

## Performance

JPEG, quality 90, sender and receiver over localhost on an Apple M5 Pro
(18 cores, one kept busy as OBS's rendering would). Latency runs from the
frame entering the sender to the decoded frame reaching OBS on the
receiver. CPU is both ends together, as Task Manager or Activity Monitor's CPU
load shows it: % of the whole machine, all 18 cores.

| Stream | Latency p50 / p95 | Bitrate | CPU |
|---|---|---|---|
| 1080p60, game-like scene in a fast pan | **1.2 / 1.5 ms** | 322 Mbit/s | 3.4 % |
| 1080p60, test card | 1.0 / 1.2 ms | 265 Mbit/s | 2.6 % |
| 1080p60, encrypted (Paired) | 1.1 / 1.3 ms | 265 Mbit/s | 2.8 % |
| 1440p60, game-like scene | **1.7 / 2.1 ms** | 508 Mbit/s | 5.4 % |
| 4K60, game-like scene | **2.9 / 3.3 ms** | 963 Mbit/s | 10.4 % |
| 720p60 overlay with transparency | 1.7 / 2.1 ms | 324 Mbit/s | 3.1 % |

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/readme/strip-streaming-dark.svg">
    <img src="assets/readme/strip-streaming.svg" width="880" alt="Where a 1440p60 frame's time goes over gigabit, p50. Whole frames (1.1): encode 0.8 ms, about 9 ms on the wire, decode 0.8 ms, 11.0 ms in all. Strip streaming (1.2): about 45 strips, each sent as soon as it is coded and decoded as soon as it lands, so coding overlaps the wire: 10.0 ms in all">
  </picture>
</p>

- **Parallel JPEG**: each frame is coded in strips at once and stitched
  into one standard JPEG.
- **Strip streaming**: each strip goes on the wire as soon as it is coded
  and is decoded as soon as it lands, so encoding, the network and
  decoding overlap.
- **No frame lost in 10 minutes**: 36,000 of 36,000 1080p60 frames
  arrived, in order, none repeated.
- **11 hours of frames in one**: a one-hour soak pushed 2.45 million
  1080p60 frames, up to 745 a second, using under half the CPU. All but
  0.07 % arrived in order, none repeated; each missing frame was one the
  engine dropped and reported when the test briefly pushed faster than
  the machine could keep up. Memory stayed flat and audio stayed
  sample-exact (`cargo harness --soak 1h --fast`).
- **Busy machines**: with every core loaded, as under a game, 1080p60
  p95 stays at 10–15 ms and nothing is dropped. On a 4-vCPU Linux CI
  runner, 1080p60 p95 is 5–6 ms.
- **Bounded memory**: a sender holds at most four raw frames (12 MB at
  1080p) plus 500 ms of encoded video per receiver; a receiver decodes
  into reused frames and holds at most eight waiting for OBS's render
  tick, usually one or two. A slow receiver drops frames instead of
  queueing.
- **Picture quality**: 35.8 dB PSNR on the game scene at quality 90 (the
  default), 42.9 dB for overlay alpha.

On a real LAN, add wire time: on gigabit Ethernet a 1080p game frame
(about 670 KB) takes 5.7 ms and a 1440p one (about 1.06 MB) 9 ms; with
`--link 940` the harness measures 6.4 and 10.0 ms p50 end to end
(1440p60: 10.2 ms p95), and over 2.5 GbE 1440p60 measures 4.3 / 4.6 ms
p50 / p95. 4K60 at quality 90 needs more than gigabit carries: lower the
quality, use 2.5 GbE (7.7 / 8.2 ms p50 / p95), or use HEVC. HEVC from
Apple's hardware encoder at 1440p60 measures
9.1 / 10.2 ms p50 / p95 over gigabit at about 16 Mbit/s, most of it the
encoder's own time. Every number comes from `cargo harness`
([docs/HARNESS.md](docs/HARNESS.md)); the log of each change is in
[docs/PERFORMANCE.md](docs/PERFORMANCE.md).

## Development

Every change runs unit tests, loopback tests between a real sender and
receiver, golden protocol fixtures, and a smoke test that loads the plugin
into OBS's own libobs. The release workflow installs every package and
smoke-tests the installed plugin on macOS, Windows and Linux.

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
| `assets/readme` | README pictures; `python3 assets/readme/make.py` redraws the diagrams in light and dark |

## Licence

GPL-2.0-or-later, the same as OBS Studio and upstream Teleport.

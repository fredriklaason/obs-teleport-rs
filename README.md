<p align="center">
  <img src="assets/logo.svg" width="72" height="72" alt="">
</p>

<h1 align="center">Teleport RS</h1>

<p align="center">
  <strong>Play on one PC. Stream from the other.</strong><br>
  Send gameplay and sound between two copies of OBS over your local network. No capture card required.
</p>

<p align="center">
  <a href="https://github.com/fredriklaason/obs-teleport-rs/releases/latest"><strong>Download Teleport RS</strong></a>
  &nbsp;·&nbsp; <a href="#quick-start">Quick start</a>
  &nbsp;·&nbsp; <a href="#picture">Compare picture quality</a>
  &nbsp;·&nbsp; <a href="#troubleshooting">Troubleshooting</a>
</p>

<p align="center">
  <a href="assets/readme/stk-1440p-received.png"><img src="assets/readme/stk-1440p-received.png" width="880" alt="Two karts racing down a tree-lined straight in SuperTuxKart, decoded by Teleport RS at JPEG quality 90"></a><br>
  <sub>SuperTuxKart at 1440p60 · Teleport RS 1.8.0 · JPEG 90 · <a href="assets/readme/stk-1440p-received.png">Open the full 2560 × 1440 frame</a></sub>
</p>

Keep your scenes and hotkeys on the gaming PC. Use the streaming PC to mix
game audio, voice chat and music, add your camera and alerts, then stream
or record. You can also send a single scene, a camera or a transparent overlay.

## Quick start

### Install

[Download the latest release](https://github.com/fredriklaason/obs-teleport-rs/releases/latest)
for **each PC**. Close OBS before installing or updating. Both computers
need **OBS Studio 32 or newer** and **Teleport RS**. The original
[OBS Teleport](https://github.com/fzwoch/obs-teleport) uses a different protocol.

- **Windows** — Run the `windows-x64-installer.exe` or `windows-arm64-installer.exe`
  for your system. For [portable OBS](docs/SETUP.md#portable-obs-on-windows),
  select the OBS folder in the installer.
- **macOS** — Unzip `macos-universal.zip`, right-click `install.command`
  and choose **Open**. The package supports Apple silicon and Intel.
- **Linux** — Extract `linux-x86_64.tar.gz` or `linux-aarch64.tar.gz` and
  run `./install.sh`. Requires glibc 2.39 or newer. Flatpak OBS is unsupported.

See [signing and download warnings](docs/SIGNING.md) for the unsigned
packages and the [installation guide](docs/SETUP.md#install) for manual
installs and removal.

## Use

1. **On the gaming PC**, open your game scene in OBS. Check that the game
   is visible in Program and the game audio meter moves. Open **Tools → Teleport RS**,
   tick **Send this OBS's output** and click **OK**. Leave OBS running.
2. **On the streaming PC**, open **Sources → + → Teleport RS**. Choose
   the gaming PC under **Stream** and click **OK**. The source brings in
   the picture and audio track 1 together.
3. **Record a short test on the streaming PC.** Talk while you play and
   watch the recording back. Check the game sound, your voice and the
   camera before you click **Start Streaming** on that PC.

Start with wired gigabit Ethernet and **JPEG Quality 90**. Leave **Lower
quality to avoid drops** and **Show frames immediately** off for fixed
quality and buffered playback. These are the defaults. Updates keep your
saved settings.

**Open** mode is unencrypted. Use it only on a trusted network. On a
shared network, choose **Paired** on the gaming PC and paste its
**Pairing Code** into the receiving source. Keep the code off stream.

### Separate audio on the streaming PC

Want to turn down voice chat without touching the game volume? Give each
sound its own track. For example, put the game on track 1, chat on track 2
and music on track 3.

1. On the gaming PC, open **Edit → Advanced Audio Properties**. Assign
   each sound to its own track, then enable those tracks in **Tools → Teleport RS**.
2. On the streaming PC, set the picture source's **Audio Track** to
   **None (video only)** so you won't hear the same sound twice.
3. Add a **Teleport RS Audio Track** source for each track. Choose the
   same stream, select a different track for each and name the faders
   **Game**, **Chat** and **Music**.

**Camera or mic on the streaming PC?** In the picture source, pick them
under **Sync local devices with the stream**. Teleport RS uses the
picture's playback target to delay them. Leave **Show frames immediately** off for this.

The [audio guide](docs/SETUP.md#separate-audio-on-the-streaming-pc)
shows the routing diagram and how to hear alerts in your gaming headset
without sending them back to the stream.

## Picture

These close-ups come from two frames of a 1440p60 race at JPEG 90.
Open a crop to inspect it at its original size. The last column amplifies
the difference eight times. Black means the pixels match.

| Before Teleport RS | After Teleport RS | Difference ×8 |
|---|---|---|
| [![Timer and lap counter before compression](assets/readme/stk-hud-source.png)](assets/readme/stk-hud-source.png) | [![Received timer and lap counter](assets/readme/stk-hud-received.png)](assets/readme/stk-hud-received.png) | [![Differences around the HUD text](assets/readme/stk-hud-difference.png)](assets/readme/stk-hud-difference.png) |
| [![Kart drifting around a corner](assets/readme/stk-drift-source.png)](assets/readme/stk-drift-source.png) | [![Received kart and sparks](assets/readme/stk-drift-received.png)](assets/readme/stk-drift-received.png) | [![Differences around the kart and sparks](assets/readme/stk-drift-difference.png)](assets/readme/stk-drift-difference.png) |
| [![Trees and grandstand beside the track](assets/readme/stk-trees-source.png)](assets/readme/stk-trees-source.png) | [![Received trees and grandstand](assets/readme/stk-trees-received.png)](assets/readme/stk-trees-received.png) | [![Differences in the foliage and stands](assets/readme/stk-trees-difference.png)](assets/readme/stk-trees-difference.png) |

The source is [SuperTuxKart 2.x GP by kimden STK](https://commons.wikimedia.org/wiki/File%3ASuperTuxKart_2.x_GP_with_24%25_handicap_and_road_tracks_%28open_source_Mario_Kart-like_Linux_game%29.webm),
licensed under [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/).
We decoded the recording to NV12, passed the frames through Teleport RS
and saved the full frame, crops and difference maps as lossless PNGs.
[Reproduce the comparison](docs/HARNESS.md#gameplay-screenshots).

## Which network?

| What you play at | Where to start | Measured JPEG 90 video rate |
|---|---|---|
| 1080p60 | Gigabit Ethernet | 317 Mbit/s |
| 1440p60 | Gigabit Ethernet | 170 Mbit/s in the race, 494 Mbit/s in a detailed pan |
| 4K60 | 2.5 GbE | 916 Mbit/s |

These are eight-second averages for video alone. We tested the same
detailed pan at all three resolutions in 1.8.5. The race is a separate
1.8.0 test. Leave room for audio, network overhead and busier scenes.
A direct Ethernet cable between the PCs works too.

On Wi-Fi, try **HEVC** in **Tools → Teleport RS**. Start at 8 Mbps on
a busy link and try 16 Mbps if playback stays smooth.
For a link that sometimes slows down, enable **Lower bitrate to avoid
drops** and set the highest bitrate you want. Choose **H.264** if either
computer lacks HEVC support.
[Compare networks and quality settings](docs/SETUP.md#which-network).

## Performance

**Buffered playback picks a delay for each connection.** Check
**Connection → Timing** on your receiving source to see yours.

### Where the 50 ms goes

At 60 fps, **50 ms is three frames**. That was the playback target in
[five runs with 1.8.5](docs/PERFORMANCE.md#buffered-playback-in-185)
at 1440p60, JPEG 90, on one M5 Pro over simulated gigabit Ethernet.
Median video delay ranged from **48.7 to 55.1 ms** because OBS can
only change the picture on a render tick. Audio took **about 50 ms**
between OBS mixes.

We [timed each stage](docs/PERFORMANCE.md#where-the-50-ms-goes) in five
more runs. Video and audio travel in parallel, so read each column
from top to bottom.

| Time in each stage | Video | Audio |
|---|---:|---:|
| OBS prepares the frame or audio block on the sender | 21.3 ms | 14.0 ms |
| Teleport RS delivers it, including JPEG processing for video | 9.5 ms | 2.7 ms |
| Time left until the playback target | 19.2 ms | 33.3 ms |
| **Playback target** | **50 ms** | **50 ms** |

On average, the receiver had the decoded picture after **30.8 ms** and
the audio after **16.7 ms**. The time left lets it absorb uneven arrivals
and line up the sound with the picture.

### JPEG performance

In the race, 1.8.0 used **4.5% less video bandwidth** and **9.6% less
receiver CPU time per frame** than 1.7.0 at JPEG 90. In the two scenes we
tested, the overall RGB error decreased while luma SSIM, a measure of
brightness and structure, fell slightly. The [full results](docs/PERFORMANCE.md#1440p60-at-default-settings-2026-12-12)
include the preview build, JPEG 95, RGB PSNR, luma SSIM and audio sync.
See the [synthetic test scene](docs/SETUP.md#picture) for another comparison.

## Troubleshooting

| What you see or hear | What to check |
|---|---|
| The gaming PC is missing | Check **Send this OBS's output**, click **OK**, then click **Refresh** on the receiver. Allow OBS through the Windows firewall on your private network. |
| Picture with no game sound | Check that the game is on the track the sender shares and the receiving source plays. Track 1 is the default on both PCs. |
| Echo or doubled audio | If you use separate audio sources, set the picture source to **None (video only)**. For returning alerts, use **Play Only on This PC (Monitoring)**. |
| Stutter during busy scenes | Click **Refresh status** on the sender. Check the network on the receiver and leave **Show frames immediately** off. If the link fills up, try **Lower quality to avoid drops**. |

See the [full setup guide](docs/SETUP.md) for individual sources,
extra canvases, manual addresses and pairing. If you're still stuck,
[report a problem](https://github.com/fredriklaason/obs-teleport-rs/issues/new?template=bug_report.yml)
with [OBS logs from both PCs](docs/SETUP.md#troubleshooting).

## Development

[Build and test the plugin](docs/DEVELOPMENT.md) · [Run the benchmarks](docs/HARNESS.md) ·
[Design](docs/DESIGN.md) · [Changelog](CHANGELOG.md) · [Release process](docs/RELEASING.md)

## Licence

The plugin is licensed under [GPL-2.0-or-later](LICENSE), like OBS Studio and
the original Teleport. The [gameplay screenshots](#picture) are credited separately.

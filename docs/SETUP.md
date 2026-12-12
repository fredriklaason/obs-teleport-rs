# Two-PC streaming with Teleport RS

[Quick start](../README.md#quick-start) · [Install](#install) ·
[Send and receive](#use) · [Audio and sync](#separate-audio-on-the-streaming-pc) ·
[Network](#which-network) · [Troubleshooting](#troubleshooting) · [Picture](#picture)

Keep your scenes, hotkeys and game capture on the gaming PC. Start the
stream or recording from the second PC. To leave more resources for
your game, add browser sources such as alerts and widgets to the second
PC's scene, above its Teleport RS source.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../assets/readme/overview-dark.svg">
    <img src="../assets/readme/overview.svg" width="880" alt="On the gaming PC, Teleport RS sends OBS's program output with its audio tracks and canvases, one source with alpha, or a whole scene. It travels as JPEG, HEVC or H.264 over Ethernet or Wi-Fi, found by name and optionally encrypted. The harness measured 6.3 ms for 1080p60 JPEG over simulated gigabit. On the streaming PC a Teleport RS source shows the picture, Audio Track sources give each track a fader, and the streaming PC streams and records">
  </picture>
</p>

## Install

Download the package for your system from
[Releases](https://github.com/fredriklaason/obs-teleport-rs/releases) and quit
OBS first.

- **Windows** — Run the x64 or ARM64 installer. It installs for all users
  in `C:\ProgramData\obs-studio\plugins\obs-teleport-rs` and adds an
  uninstaller in Windows Settings. For manual installation, the ZIP
  includes the same plugin folder.
- **macOS** — Unzip the universal package, right-click `install.command`
  and choose **Open**. It copies the plugin to
  `~/Library/Application Support/obs-studio/plugins` and clears the
  download quarantine. Run `uninstall.command` to remove it.
- **Linux** — Extract the x86_64 or aarch64 archive and run `./install.sh`.
  It installs into `~/.local/share/obs-studio/plugins` for OBS 33 and newer
  and `~/.config/obs-studio/plugins` for OBS 32. Run `./install.sh --uninstall`
  to remove both copies. Requires glibc 2.39 or newer. Flatpak OBS is unsupported.

### Portable OBS on Windows

OBS in portable mode (started with `--portable` or with a
`portable_mode.txt` in its folder) does not load plugins from
`C:\ProgramData`. In the installer, pick "A portable OBS Studio in this
folder" and choose the OBS folder, the one with `bin`, `data` and
`obs-plugins` in it. Or copy everything inside the zip's `portable-obs`
folder into that folder. To remove it, run
`plugins\obs-teleport-rs\uninstall.exe` in the OBS folder. Silent installs take
`/S /PORTABLE="D:\OBS"`.

### Signing and updates

The packages are not notarized or code-signed by a publisher. See
[Signing](SIGNING.md) for what that means on each system.

On Windows, the firewall asks once whether OBS may accept connections when the
first sender starts. Allow it on private networks.

To update, install the new package over the old one with OBS closed.

## Use

### Send a stream

Pick the option that matches what you want to share.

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
| Stream Name | The name shown on the receiving PC. Leave it blank to use the computer name. |
| Codec (whole output only) | Use JPEG for low delay on Ethernet. Try HEVC or H.264 through an OBS hardware encoder to save bandwidth on Wi-Fi. |
| JPEG Quality or Bitrate | JPEG defaults to quality 90. For HEVC and H.264, set a target bitrate in Mbit/s. |
| Lower quality to avoid drops (JPEG) | Off by default. When frames back up, quality drops in steps to a minimum of 70 or your setting if lower. It returns to your setting when the network has room. Tools → Teleport RS shows the current quality. |
| Lower bitrate to avoid drops (HEVC/H.264) | Off by default. Uses the Bitrate setting as a ceiling. Click **Refresh status** to see the current adaptive target while a video receiver is connected. |
| Keyframe Interval (HEVC/H.264) | Under Show Advanced. The default is 2 s. A shorter interval helps a receiver recover sooner after a stall. |
| Security | Open is unencrypted and meant for trusted networks. Paired encrypts the connection and requires a code. |
| Pairing Code | In Paired mode, click Show, then copy the code to your receiver. Keep it off stream. Clearing the field creates a new code and disconnects every receiver. |

**Faster Frame Capture** is an experimental option in **Show Advanced**
for the main JPEG output. Leave it off to use normal OBS capture.
It can read a frame from the GPU about 14 ms earlier at 60 fps. It needs
an 8-bit colour format. If the format is unsupported, the plugin uses
normal capture and logs why. If the log consistently reports more than
1 ms under “graphics held” or OBS reports lagged frames, raise
**Read Back After** or turn the option off.

### Receive a stream

Add a "Teleport RS" source and pick the sender under Stream.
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

**Picture and sound play at a fixed delay after capture.** For the first
second of a connection the source watches how late frames arrive, then
picks a delay with room to spare (the second-latest arrival, so one
held-up frame does not count, plus half a frame and 6 ms, rounded up to
5 ms steps) and keeps it for the whole
connection. Its sound and every Teleport RS Audio Track source of the same
sender play at the same delay, so the tracks stay in step with the
picture. The tracks follow the new delay on reconnect or when you
change "Show frames immediately".
If the gaming PC starts buffering more audio than this delay allows,
the affected audio can briefly drop out and then play later than the
picture. The receiving PC logs "late audio" with the skipped packet count
and both delays. The sound returns to the picture delay when it can.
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

Give game sound, chat, music and your microphone separate faders in the
streaming PC’s mixer by sending their audio tracks or by sending each source.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../assets/readme/audio-tracks-dark.svg">
    <img src="../assets/readme/audio-tracks.svg" width="880" alt="On the gaming PC, game, voice chat, music and microphone each go to their own track. On the streaming PC a Teleport RS source set to Audio Track None carries the picture, and one Teleport RS Audio Track source per track gives each its own fader. Each audio connection carries no video, about 3 Mbit/s. Back the other way, an alert source on the streaming PC with the Teleport RS (Audio) filter plays in the gaming PC's headset through a Teleport RS source set to Play Only on This PC, which sends it back in no track">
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
incoming video. The microphone list includes Mic/Aux, Audio Input Capture, JACK Input Client
and cameras with sound. The camera list includes Video Capture Device,
capture cards, Blackmagic and NDI sources. A microphone that OBS does not capture yet needs one of those
first (Settings → Audio → Mic/Auxiliary Audio, or an Audio Input Capture
source).

- The microphone delay adds to the Sync Offset you set in Edit → Advanced
  Audio Properties.
- The camera gets a filter named **Teleport RS Delay**. With a separate
  microphone, this is a **Render Delay** effect filter. A jump in the
  webcam's timestamps won't empty its queue. OBS delays the picture by
  whole frames, so Teleport RS picks the nearest frame and shows the
  resulting delay under **Sync**. At 60 fps a 45 ms target gives 50 ms
  of delay, even though the filter's slider reads 67 ms.
- If you use the camera's own audio, select that camera for both devices.
  Teleport RS uses **Video Delay (Async)** and leaves its Sync Offset alone.
  It also uses this filter for an audio-capable camera with no separate
  microphone selected and for delays beyond Render Delay's range.

When you open an older scene collection, Teleport RS switches its own
filter automatically and keeps your timing adjustments. Leave any extra
Render Delay filters off unless you want their delay added too.
The delay counts from the moment the gaming PC's OBS rendered the frame.
If the voice still leads, add a frame or so for the game's capture and
the monitor to the microphone's Sync Offset and to the filter. Deleting
the Teleport RS source, or choosing None, takes back what it added. With
"Show frames immediately" on there is no fixed delay, so
the source takes back what it added. Pick a microphone or camera in one
Teleport RS source only: two sources that pick the same one each add
their delay to it.

If an older sender also sends video to an audio-only source, the
Connection section flags this. Update both PCs to save bandwidth.

**Alerts in your headset.** To hear the streaming PC's alerts on the
gaming PC, add the "Teleport RS (Audio)" filter to the alert source on the
streaming PC and a "Teleport RS" source on the gaming PC that receives it.
In that source, tick **Play Only on This PC (Monitoring)**. It turns on the
source's Audio Monitoring and unticks all its tracks in Advanced Audio
Properties, so you hear the alerts on OBS's monitoring device (Settings →
Audio → Advanced) and the gaming PC sends them nowhere. Unticking ticks
the tracks again. Without it the alerts reach a track the gaming PC sends
back, and the stream hears them twice. Tools → Teleport RS and the source's
Playback section warn about this.

In OBS 33, monitoring alone no longer keeps a source out of the stream.
The tracks must also be unticked. The box works the
same on OBS 32 and 33.

## Which network?

JPEG gives the lowest delay, and above 1080p the network link sets most of
it. A 1440p frame takes about 10 ms to cross gigabit Ethernet and about
4 ms on 2.5 GbE at the default quality.

The harness ran a game scene at 60 fps with the
[updated JPEG encoder](PERFORMANCE.md#1440p60-at-default-settings-2026-12-12)
and simulated Ethernet links. Times are median / 95th percentile from
the sender taking a frame to the receiver handing it off, before OBS
displays it. JPEG bandwidth is the mean video rate over 480 frames.
The JPEG 90 measurements use the 1.8.0 codec.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../assets/readme/latency-dark.svg">
    <img src="../assets/readme/latency.svg" width="880" alt="At 4K60, JPEG quality 90 exceeded one frame of delay over gigabit and took about 8 ms over 2.5 GbE. The table gives median and p95 latency for each stream.">
  </picture>
</p>

| Stream | Gigabit Ethernet | 2.5 GbE |
|---|---|---|
| 1080p60, JPEG 90 | 6.3 / 6.6 ms, 317 Mbit/s | 2.9 / 3.2 ms |
| 1440p60, JPEG 90 | 9.6 / 9.9 ms, 494 Mbit/s | **4.3 / 4.6 ms** |
| 4K60, JPEG 90 | 18.5 / 20.5 ms, 916 Mbit/s | 7.8 / 8.3 ms |
| 1440p60, HEVC | 8.9 / 9.9 ms, 16 Mbit/s | 8.8 / 9.5 ms |

- **1080p60** runs comfortably on wired gigabit.
- **1440p** works on gigabit. On 2.5 GbE, even JPEG Quality 95 took
  only 6.5 ms at p95.
- **4K60 with JPEG** works best on 2.5 GbE. Even when a scene fits on
  gigabit, other traffic or a more detailed picture can fill the link.
- For **Wi-Fi, powerline or 100 Mbit/s**, use HEVC or H.264.

### Choosing a bitrate

For a link that is often congested, start with HEVC at **8 Mbps**.
If the picture stays smooth, try **16 Mbps** for more detail in motion.
Check a fast camera move and a hard scene cut. Leave room for audio,
other traffic and large keyframes. A bitrate target is an average and
cannot guarantee a peak wire rate. See the [local comparison](PERFORMANCE.md).

If the connection is usually fast but sometimes slows down, try **Lower
bitrate to avoid drops** on the sending PC. Set Bitrate to the highest
target you want. Teleport RS starts at up to 16 Mbps and increases the
target after two clear seconds. It can drop to 8 Mbps or your setting if
lower. All video receivers share the encoder, so one slow video receiver
can lower the quality for everyone. Audio-only receivers do not affect it.
A sudden slowdown can still cause a freeze before the sender catches up.

The encoder must support live changes. If it does not, Teleport RS keeps
the fixed setting and logs a warning. A steady image may use much less
bandwidth than the target because the sender leaves out encoder padding.
The receiver needs no update for either change. To return to a fixed target,
untick the checkbox and click **OK**. Changing this setting restarts the
sender. Automatic adjustments during streaming do not restart it.

### JPEG quality

Here is how JPEG Quality affects the same game scene over 2.5 GbE
(p50 / p95, approximate video bandwidth and minimum RGB PSNR).
The times for 95 and 100 come from the earlier preview, which sent
the same number of bytes at those qualities.

| Stream | Quality 90 | Quality 95 | Quality 100 |
|---|---|---|---|
| 1080p60 | 2.9 / 3.2 ms, 317 Mbit/s, 36.6 dB | 4.0 / 4.1 ms, 466 Mbit/s, 40.8 dB | 7.0 / 7.1 ms, 854 Mbit/s, 53.1 dB |
| 1440p60 | 4.3 / 4.6 ms, 494 Mbit/s, 37.1 dB | 6.4 / 6.5 ms, 752 Mbit/s, 41.0 dB | 11.2 / 11.5 ms, 1408 Mbit/s, 53.2 dB |
| 4K60 | 7.8 / 8.3 ms, 916 Mbit/s, 37.8 dB | 11.9 / 12.4 ms, 1467 Mbit/s, 41.4 dB | does not fit (2849 Mbit/s) |

Quality 100 is close to indistinguishable from the source, at about twice
the bandwidth and delay of 95. On gigabit it fits only at 1080p60 in
this scene (854 Mbit/s, 19.3 ms p95, little room for other traffic).

If both PCs support 2.5 GbE, you can connect them directly without
a 2.5 GbE switch. Keep each PC's normal internet connection, plug the
cable in and pick the stream as usual. The receiver tries every way to reach the sender at once
and prefers wired connections over Wi-Fi, then faster links. The
**Network** row shows the link in use, for example "wired 2.5 Gbit/s".

## Troubleshooting

**The stream doesn't appear in the list.** Check that the sender is on
("Send this OBS's output" ticked, or the filter enabled) and that both
computers are on the same network, then click Refresh. Senders announce
themselves over mDNS, which some routers and VPNs block. If needed,
open "Show Advanced" on the receiver and enter the sender's address as `host:port`
under "Manual Address". Give the sender a fixed Port in its advanced
settings so the address doesn't change.

**Windows doesn't connect.** The firewall asks once whether OBS may accept
connections. If you clicked away, allow OBS in Windows Defender Firewall for
private networks, and make sure the network is set to Private.

**"The direct cable to '…' is blocked."** Windows calls a cable between two
PCs an "Unidentified network" and treats it as public, and OBS was allowed
through the firewall on private networks only. On the sending PC, open
Settings → Network & internet → Ethernet, pick the cable's network and set
it to Private if you trust that connection. Until then the receiver uses
the other path it found, if any.

**The direct cable isn't used.** Each PC gives itself an address on the
cable when it is plugged in, and the sender announces itself there. If a
network adapter or security software filters those self-assigned
addresses, give each end a fixed address instead (for example 10.0.0.1
and 10.0.0.2, no gateway), and pick the cable under Network Interface on
the sender (Show Advanced).

**Stutter or dropped frames.** JPEG at quality 90 needs about 300 Mbit/s at
1080p60 and 500 Mbit/s at 1440p60, so it wants wired gigabit Ethernet.
For 4K60, prefer 2.5 GbE (see [Which network?](#which-network)). If the
sender's OBS log says "receiver lagging", the link or the receiving PC
can't keep up. If that happens only now and then (another download, a
busy switch), turn on "Lower quality to avoid drops". On Wi-Fi
or a 100 Mbit link, lower JPEG Quality or switch the codec to HEVC or
H.264. Leave "Show frames immediately" off.

**"Needs a pairing code" or "rejected the pairing code".** The sender uses
Paired mode. Copy its pairing code into the receiver's Pairing Code field. A
receiver with a code set refuses unencrypted senders, so clear it for Open
senders.

**Reporting a problem.** Teleport RS writes one line per minute for each
connection to the OBS log. It includes latency, frame rate, bitrate, drops, audio
gaps and how often TCP had to resend, and a summary when the connection
ends (about 14 KB per hour). After a stream, use
Help → Log Files → Upload Current Log File in OBS on both computers and
paste both links into a
[problem report](https://github.com/fredriklaason/obs-teleport-rs/issues/new?template=bug_report.yml),
which also asks for the codec, resolution and network. If OBS was restarted
since, use Show Log Files and pick the log from that session.

## Picture

This 1080p60 animation shows the harness's game scene with the 1.7.0
JPEG encoder at quality 90, scaled down and recompressed for this page.

<p align="center">
  <img src="../assets/readme/game-1080p60.webp" width="720" alt="A fast pan across a grassy game-like scene with coloured shapes and HUD panels, as received">
</p>

These full-size crops show the 1.8.0 encoder at quality 90. The
full 1440p frame measured 37.1 dB RGB PSNR. The last column amplifies
the difference 8×, with identical pixels shown in black.

| Sent | Received | Difference ×8 |
|---|---|---|
| ![Sent 1440p crop](../assets/readme/game-1440p60-source.png) | ![Received 1440p crop](../assets/readme/game-1440p60-received.png) | ![Difference ×8](../assets/readme/game-1440p60-difference.png) |

See the [real gameplay comparison](../README.md#picture) or [recreate the synthetic samples](HARNESS.md#synthetic-samples).

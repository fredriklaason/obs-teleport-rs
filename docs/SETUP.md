# Two-PC streaming with Teleport RS

[Quick start](../README.md#quick-start) · [Install](#install) ·
[Send and receive](#use) · [Audio and sync](#separate-audio-on-the-streaming-pc) ·
[Network](#which-network) · [Troubleshooting](#troubleshooting) · [Picture](../README.md#picture)

Keep your scenes, hotkeys and game capture on the gaming PC. Start the
stream or recording from the second PC. To leave more resources for
your game, add browser sources such as alerts and widgets to the second
PC's scene, above its Teleport RS source.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../assets/readme/overview-dark.svg">
    <img src="../assets/readme/overview.svg" width="880" alt="On the gaming PC, Teleport RS sends OBS's program output with its audio tracks and canvases, one source with alpha, or a whole scene. It travels as JPEG, HEVC or H.264 over Ethernet or Wi-Fi, found by name and optionally encrypted. For 1080p60 JPEG over simulated gigabit, median time from encoder input to decoded frame was 6.3 ms before OBS playback. On the streaming PC a Teleport RS source shows the picture, Audio Track sources give each track a fader, and the streaming PC streams and records">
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

To send everything this OBS shows, open **Tools → Teleport RS**, tick
**Send this OBS's output** and click **OK**. The same dialog chooses the
codec, the audio tracks and any extra canvases. Nothing is encoded until a
receiver connects.

You can also send just a part of it:

- One source: add the "Teleport RS" filter to it, or "Teleport RS (Video)" or
  "Teleport RS (Audio)" for one half. These filters work on async sources
  such as cameras and media.
- A scene or another sync source, such as Display Capture: add "Teleport RS
  (Any Source)" under Effect Filters.

The **Stream** section shows who is receiving the stream, what to do next
if nobody is, and why if sending could not start. Click **Refresh status**
for current queue times, drops and link estimates. Changes in Tools take
effect when you click OK. Filter edits apply automatically.

Only the settings that apply are shown. The last five in this table are
under **Show Advanced**.

| Setting | Meaning |
|---|---|
| Stream Name | The name shown on the receiving PC. Leave it blank to use the computer name, or for a filter the source's name and the computer name, like "Webcam (Gaming PC)". |
| Codec (whole output only) | Use JPEG for low delay on Ethernet. Try HEVC or H.264 through an OBS hardware encoder to save bandwidth on Wi-Fi. |
| JPEG Quality or Bitrate | JPEG defaults to quality 90. For HEVC and H.264, set a target bitrate in Mbit/s. |
| Separate audio tracks (whole output only) | Off sends track 1, the normal stream mix. Turn it on to choose which tracks to send, for [separate faders](#separate-audio-on-the-streaming-pc) on the other PC. |
| Pairing Code | Shown while Security is Paired. Click Show, then copy the code to your receiver. Keep it off stream. Clearing the field creates a new code and disconnects every receiver. |
| Security | Open is unencrypted and meant for trusted networks. Paired encrypts the connection and requires a code. |
| Encoder (HEVC/H.264) | Automatic picks a hardware encoder and falls back if it fails. |
| Lower quality to avoid drops (JPEG) | Off by default. When frames back up, quality drops in steps to a minimum of 70 or your setting if lower. It returns to your setting when the network has room. Tools → Teleport RS shows the current quality. |
| Lower bitrate to avoid drops (HEVC/H.264) | Off by default. Uses the Bitrate setting as a ceiling. Click **Refresh status** to see the current adaptive target while a video receiver is connected. |
| Keyframe Interval (HEVC/H.264) | The default is 2 s. A shorter interval helps a receiver recover sooner after a stall. |

**Faster Frame Capture** (in **Show Advanced**, on by default) reads the
main JPEG output straight from the GPU instead of waiting for OBS's
normal capture, so receivers play the stream sooner (about 37 instead
of 45-50 ms at 1080p60 and 1440p60 over gigabit in our tests). It needs an
8-bit colour format. If the format is unsupported (including after a
mid-stream video reset), or reading back keeps OBS's render waiting on
the GPU, the plugin falls back to normal capture for the session and
logs why; receivers raise their delay to match. If OBS reports lagged
frames that go away with the option off, raise **Read Back After** or
turn it off. A choice saved before 1.9 is kept.

When **Faster Frame Capture** is on, **Full colour (4:4:4)** (off by
default) captures and sends full chroma resolution instead of 4:2:0,
keeping small coloured HUD text and thin UI lines noticeably sharper. It
uses around 630 Mbit/s at 1440p60 JPEG 90 in our detailed pan, so it is
best suited to 2.5 GbE. If OBS's own output format is already I444,
Faster Frame Capture preserves 4:4:4 automatically. Changing these
settings takes effect when you click OK.

**Skip still areas that only flicker (experimental)** (in **Show Advanced**,
off by default, JPEG only) skips tiles that changed by at most 2 brightness
levels and refreshes them roughly every 2 seconds. Areas that are completely
unchanged are always skipped automatically; turning this on saves additional
bandwidth and CPU on static-camera games (such as MOBAs and strategy games)
where capture or anti-aliasing noise flickers by a level, at the cost of
slowly moving soft gradients trailing by one brightness level.

### Receive a stream

Open **Tools → Teleport RS**, pick the sender under **Receive a stream**
and click **Add to current scene**. This adds a "Teleport RS" source scaled
to fit your canvas, at once and without OK. If the stream is paired, paste
its pairing code first. A stream you already receive in another scene is
added as the same source, so it keeps one connection.

You can also add a "Teleport RS" source under **Sources → +** and pick the
sender under **Stream** there. Use **Transform → Fit to Screen** if the two
PCs use different resolutions.

In the source's properties:

- **Check**, the first line under **Connection**, says what is wrong and
  what to do about it, or **Good**. It looks for a slow cable, JPEG on Wi-Fi, frames
  dropped in the last minute, a blocked direct cable, a missing audio
  track, extra audio buffering and an outdated version on either PC.
- **Connection** shows the network, encryption, codec, actual audio track
  and playback timing. In the **Timing** row, **latency** is the median
  time from capture through decoding. **Playback delay** is the target
  time from capture to playback. Both start at capture, so don't add them. Click
  **Refresh** to update the stream list and readings.
- **Playback** lets you choose an audio track or split the sound into
  [separate faders](#separate-audio-on-the-streaming-pc).
- **Show Advanced** reveals manual network settings. On video sources it
  also has **On disconnect** and **Show frames immediately**. Leave the
  latter off for smoother motion and local device sync. Turning it on
  reduces delay but can cause stutter on an uneven link. Below them are
  the timing breakdown, frame counts for this connection and playback
  totals for the life of the source.

**Buffered playback picks a target for each connection.** The source
normally takes about 0.6 seconds to choose a delay on a fast local
JPEG connection and a second otherwise. A burst of late frames or audio
packets at startup can make it measure again. It ignores the frame with
the longest delay, adds headroom and rounds
up to the next millisecond. It also checks how late the sound arrives
(from a sender of version 1.8.8 or later) and picks a target both can meet,
so picture and sound stay together from the start. The target stays fixed
for the connection unless how late frames arrive changes for good: when
every frame comes about the same amount later for three seconds (the
sender's Faster Frame Capture falling back to normal capture), or frames
keep coming later for ten seconds, it rises once to cover them, and the
sound follows. Sound that keeps arriving too late for it raises it
once in the same way. A stall (a loading screen, a busy PC, a network hiccup)
does not move it; those frames are shown late or skipped. A raised target
comes back down after a minute of frames on time, or after up to eight
minutes if it came down recently, never below the first pick. It moves at
most three times at first and once per 20 minutes after that.
For example, if **Timing** shows **16 ms latency** and **37 ms playback
delay**, the typical frame is already decoded 16 ms after capture.
That leaves about **21 ms** for the receiver to absorb uneven arrivals,
line up with an OBS render tick and wait for the sound. See the
[measured targets](PERFORMANCE.md#the-target-moves-only-for-lasting-changes-19)
and the [stage timings from 1.8.5](PERFORMANCE.md#where-the-50-ms-goes).

OBS updates the picture once per frame. At 60 fps, the source aims for
a render tick up to 8.3 ms before or 11.3 ms after the target. A stall
can delay the picture further. Audio tracks from the same sender follow
the picture's target, including after a reconnect or a change to
**Show frames immediately**.

If OBS on the gaming PC starts buffering more sound, audio can briefly
drop out or play late. When the extra buffering persists, the receiving
PC delays the picture to match, even if you receive the sound on separate
[audio tracks](#separate-audio-on-the-streaming-pc). It returns to the
normal delay when the buffering clears. Automatic adjustment for this
stops at 250 ms, so sound can still lag behind the picture beyond that.
See the [OBS measurements](PERFORMANCE.md#starting-and-staying-in-sync).

**On disconnect** (in **Show Advanced**) decides what the source shows while the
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
    <img src="../assets/readme/audio-tracks.svg" width="880" alt="On the gaming PC, game, voice chat, music and microphone each go to their own track. On the streaming PC a Teleport RS source set to Audio Track None carries the picture, and one Teleport RS Audio Track source per track gives each its own fader. Each 48 kHz stereo track uses about 3.1 Mbit/s for audio alone. Back the other way, an alert source on the streaming PC with the Teleport RS (Audio) filter plays in the gaming PC's headset through a Teleport RS source set to Play Only on This PC, which sends it back in no track">
  </picture>
</p>

- **By track.** On the gaming PC, put each in its own audio track (Edit →
  Advanced Audio Properties). In Tools → Teleport RS, turn on **Separate
  audio tracks**, tick those tracks and click OK. On the streaming PC, open
  the "Teleport RS" source's properties, click **Split into separate faders**
  and then OK. This adds a "Teleport RS Audio Track" source for each track
  to every scene that shows the picture, and sets the picture's Audio Track
  to "None (video only)" so nothing plays twice. Rename them as you like.
  These connections carry no video. Each 48 kHz stereo track uses about
  3.1 Mbit/s before network overhead.
- **By source.** Add the "Teleport RS (Audio)" filter to a source on the
  gaming PC (Discord, music, a microphone) and receive it with a "Teleport
  RS" source on the streaming PC. Each is its own stream.

**A microphone and camera on the streaming PC** are live, while the
gameplay they react to arrives the delay later, so voice and face come
slightly early. Under **Sync local devices with the stream**, pick a
**Microphone** and **Camera**, then click **OK**. Both keep the delay
picked when the connection settles, even if playback adjusts later.
Reconnecting picks a new delay.

To match the current playback delay, click **Resync** just below
**Delay mic and camera**. This takes effect immediately and keeps your
own timing adjustments. The camera may blink once if OBS needs to
change its delay. If the dialog was open while connecting, click
**Refresh** after the picture starts.

The microphone list includes Mic/Aux, Audio Input Capture, JACK Input Client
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
  resulting delay under **Sync**. For example, at 60 fps the nearest
  match to a 45 ms target is three frames (50 ms). The slider reads
  67 ms because OBS counts the frame being written to the filter too.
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
the Teleport RS source, or choosing None, takes back what it added.
Turning off **Delay mic and camera** takes it back too but keeps your
choices, so turning it on again restores the delay. With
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

At 1440p60, the median time to encode, transfer and decode a JPEG 90
frame was **9.6 ms** on simulated gigabit Ethernet and **4.5 ms** on
simulated 2.5 GbE. These times exclude OBS capture and playback.
The [roughly 37 ms between OBS render ticks](PERFORMANCE.md#the-target-moves-only-for-lasting-changes-19)
already includes that work.

The [1.8.5 harness tests](PERFORMANCE.md#frame-delivery-in-185) used
the same detailed pan at 60 fps. Times are median / 95th percentile.
JPEG rates average all 480 frames and exclude audio and network overhead.
The HEVC test used VideoToolbox with a 100 Mbps cap. Its video rate was
16 Mbit/s in the last second of each run.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../assets/readme/latency-dark.svg">
    <img src="../assets/readme/latency.svg" width="880" alt="At 4K60, JPEG quality 90 exceeded one frame of delay over gigabit and took about 8 ms over 2.5 GbE. The table gives median and p95 times through decoding, before OBS playback.">
  </picture>
</p>

| Stream | Gigabit Ethernet | 2.5 GbE |
|---|---|---|
| 1080p60, JPEG 90 | 6.3 / 6.5 ms, 317 Mbit/s | 3.0 / 3.1 ms |
| 1440p60, JPEG 90 | 9.6 / 9.9 ms, 494 Mbit/s | **4.5 / 4.7 ms** |
| 4K60, JPEG 90 | 18.4 / 20.5 ms, 916 Mbit/s | 7.6 / 8.4 ms |
| 1440p60, HEVC | 9.4 / 10.4 ms | 9.4 / 10.4 ms |

- **1080p60** runs comfortably on wired gigabit.
- **1440p** works on gigabit. On 2.5 GbE, even JPEG Quality 95 took
  only 6.7 ms at p95.
- **4K60 with JPEG** works best on 2.5 GbE. Even when a scene fits on
  gigabit, other traffic or a more detailed picture can fill the link.
- For **Wi-Fi, powerline or 100 Mbit/s**, use HEVC or H.264.

If both PCs support 2.5 GbE, you can connect them directly without
a 2.5 GbE switch. Keep each PC's normal internet connection, plug the
cable in and pick the stream as usual. The receiver tries all available
connections at once. It prefers wired connections over Wi-Fi, then
faster links. A cable plugged in while a stream is running is used the
next time it connects. Check the **Network** row to see which link it uses.

### Choosing a bitrate

For a link that is often congested, start with HEVC at **8 Mbps**.
If the picture stays smooth, try **16 Mbps** for more detail in motion.
Check a fast camera move and a hard scene cut. Leave room for audio,
other traffic and large keyframes. A bitrate target is an average and
cannot guarantee a peak wire rate. See the [local comparison](PERFORMANCE.md).

If the connection is usually fast but sometimes slows down, try **Lower
bitrate to avoid drops** (in **Show Advanced**) on the sending PC. Set Bitrate to the highest
target you want. Teleport RS starts at up to 16 Mbps and increases the
target after two clear seconds. It can drop to 4 Mbps or your setting if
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

Start with **90**. If small text or fine details look soft, try **95**
and check for dropped frames during a busy scene. At 1440p60, **100**
used 1,408 Mbit/s in our test, almost twice as much as 95. Use 2.5 GbE
if you want to try it at that resolution.

We measured the same detailed pan in 1.9.1 at 60 fps for eight seconds,
sending every strip of every frame. These rates are averages for video
alone. Allow extra room for audio, network overhead and other traffic.

| Stream | Quality 90 | Quality 95 | Quality 100 |
|---|---:|---:|---:|
| 1080p60 | 324 Mbit/s | 473 Mbit/s | 854 Mbit/s |
| 1440p60 | 502 Mbit/s | 761 Mbit/s | 1,408 Mbit/s |
| 4K60 | 921 Mbit/s | 1,479 Mbit/s | 2,849 Mbit/s |

At quality 100, only 1080p60 fit on gigabit Ethernet in this test.
At 4K60, even 2.5 GbE was too slow for quality 100.

On **2.5 GbE at 1440p60**, if coloured HUD text or thin UI outlines are
what look soft, turning on **Faster Frame Capture → Full colour (4:4:4)**
at quality 90 (~630 Mbit/s) preserves much more colour detail than raising
4:2:0 quality to 100 (1,408 Mbit/s), while staying under a third of the
link.

[Compare gameplay screenshots](../README.md#picture) or
[see the timing and picture quality measurements](PERFORMANCE.md#jpeg-90-in-191).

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

**Stutter or dropped frames.** Click **Refresh** on the receiver and read
the **Check** line first. Try wired gigabit Ethernet. In our
detailed pan, JPEG 90 averaged 324 Mbit/s at 1080p60 and 502 Mbit/s at
1440p60. The rate changes with the scene.
For 4K60, prefer 2.5 GbE (see [Which network?](#which-network)). If the
sender's OBS log says "receiver lagging", the link or the receiving PC
can't keep up. If that happens only now and then (another download, a
busy switch), turn on "Lower quality to avoid drops" under Show Advanced. On Wi-Fi
or a 100 Mbit link, lower JPEG Quality or switch the codec to HEVC or
H.264. Leave "Show frames immediately" off.

**"Needs a pairing code" or "rejected the pairing code".** The sender uses
Paired mode. Copy its pairing code into the Pairing Code field, which the
receiving source shows when the stream needs one. A receiver with a code set refuses unencrypted senders, so clear it for Open
senders.

**"Sender OBS added ~… ms of audio buffering."** OBS on the sending (gaming) PC
increases its own audio buffering whenever a local audio source stalls (common
during game launches/switches with Application Audio Capture or virtual audio
drivers) and never shrinks it until OBS restarts. Teleport RS detects this
automatically, keeps sound playing without adding global buffering to the
streaming PC's OBS, and in buffered mode re-syncs the picture up to 250 ms
to stay in lip-sync. Use **Resync** if you want the local mic and camera
to follow the new delay. Restart OBS on the
sending PC to return to baseline delay, and check the sending PC's OBS log for
`adding ... milliseconds of audio buffering (source: ...)` to see which source
triggered it.

**The sound cut out but the receiver says 0 packet gaps.** The count checks
the timestamps of incoming audio. A packet can arrive intact after OBS
has already mixed that part of the stream. Search the receiving PC's OBS log
for `audio queue ran`. That line estimates how much audio OBS was missing
when it mixed, and gives the packet age and playback target. At 48 kHz,
even a few missing samples can silence a whole 21 ms block.

**Reporting a problem.** Teleport RS writes one line per minute for each
connection to the OBS log. It includes latency, frame rate, bitrate, drops, audio
packet gaps and how often TCP had to resend, and a summary when the connection
ends (about 14 KB per hour). After a stream, use
Help → Log Files → Upload Current Log File in OBS on both computers and
paste both links into a
[problem report](https://github.com/fredriklaason/obs-teleport-rs/issues/new?template=bug_report.yml),
which also asks for the codec, resolution and network. If OBS was restarted
since, use Show Log Files and pick the log from that session.

# Performance log

The goal and the measured steps toward it. Unless noted, measurements use
`cargo harness` on one machine (Apple M-series, 18 cores, macOS),
`--seconds 8`, with the load stated. Latency is from `push_video` to the receiver handing
the frame on, p95. CPU is both ends together in % of the whole machine
(all 18 cores), as Task Manager shows it. Add a row for each change that moves a number, and keep
the old rows.

## JPEG 90 in 1.9.1

On a 1440p60 pan, Teleport used about a quarter less CPU and got
sound through sooner. Video took the same time to arrive. Most of that
time was the frame crossing the gigabit link. The faster codec leaves
more CPU for the game and OBS.

### Delivery

Measured on 2026-12-19, M5 Pro, release builds, one busy core. Five
pairs of runs, alternating which build went first. Each run used eight
seconds per scene, the defaults and a 940 Mbit/s relay. Both builds
used the same [relay](HARNESS.md#what-it-does). For the control, use
v1.9.0 with just `crates/harness/src/link.rs` from 1.9.1. The old
relay spent CPU waiting, and that would have counted as a saving in
the plugin.

Each cell gives the median of the five runs for 1.9.0 → 1.9.1. CPU
includes both ends and the relay, as a share of the whole machine.
The times cover delivery to the receiver, before OBS playback.

| Scene, 60 fps | CPU | Video p95 (ms) | Audio p95 (ms) |
|---|---:|---:|---:|
| 1080p pan | 3.07 → 2.35 % | 6.24 → 6.28 | 3.60 → 1.70 |
| 1440p pan | 4.83 → 3.60 % | 9.50 → 9.53 | 5.48 → 1.82 |
| 1440p test card | 3.41 → 2.54 % | 7.03 → 6.93 | 3.85 → 1.75 |
| 4K pan | 9.18 → 6.84 % | 19.76 → 20.06 | 10.99 → 4.83 |

Each build delivered 9,600 of 9,600 frames and 7,500 of 7,500 audio
packets, sample-exact. At 1440p the pan used 24–28 % less CPU in the
individual pairs. Its median audio p99 fell from 6.86 to 1.97 ms.
The five p99s for 1.9.1 ranged between 1.96 and 2.05 ms. At 4K
the picture still takes more than a frame interval on gigabit.
Use 2.5 GbE for headroom.

```sh
cargo harness --seconds 8 --load 1 --link 940 --check \
  --only game-1080p60 --only game-1440p60 --only jpeg-1440p60 --only game-4k60
```

### Detail and bandwidth

The [full-frame test](HARNESS.md#test-harness) encodes every strip.
The detailed 1440p pan rose from 494 to 502 Mbit/s. Minimum RGB PSNR
on the three sampled frames rose from 37.15 to 37.91 dB, and minimum
luma SSIM from 0.9658 to 0.9702. The [race crops](../README.md#picture)
use the same source frames as before. RGB PSNR rose 0.62 dB on the
timer, 0.50 dB on the kart and 0.43 dB on the trees.

We also ran the same seven game recordings through both versions of
the production encoder and decoder with default tile skipping. The
private test set has one 1440p race and six 1080p clips, 480 NV12
frames each. Total video bytes fell 0.9 %. Individual rates ranged
from 4.0 % lower to 1.1 % higher. The mean gain in PSNR was 0.77 dB
on luma, 0.36 dB on Cb and 0.33 dB on Cr.

To check how much survives streaming, we compared each final encode
against the original recording scaled to 1080p. We used the same
Lanczos scaler and x264 veryfast at 8 Mbit/s CBR, one thread, one
second of buffer and a two-second keyframe interval. Mean VMAF rose
0.83 points across the seven clips, with gains from 0.06 to 1.47.
These are small changes. Before that last encode, one game lost
0.02 VMAF points. The recordings and test programs are separate from
the repository.

We then tried six other eight-second excerpts from three of the
recordings at the same settings. All six gained after x264, averaging
0.38 VMAF points. Total picture bytes fell 4.0 %.

### CPU with OBS rendering the game

We also played two of the recordings through two local instances
of OBS 33.0.3. We ran three pairs per game, 20 seconds each, alternating
the order over the same simulated gigabit link. Both versions showed
every measured picture with continuous sound.

| Recording | Combined CPU time per frame | Change |
|---|---:|---:|
| SuperTuxKart, 1440p60 | 15.44 → 10.94 ms | −29 % |
| CS:GO, 1080p60 | 11.52 → 9.18 ms | −20 % |

These are medians of the two OBS processes' total CPU time per
rendered frame. They include uploading the recording, rendering
and playing it. Several cores can work at once, so these numbers
do not measure the delay between the two PCs.

### Starting and staying in sync

Two OBS instances on this Mac sent and played a picture with a
timestamp and sound with a sample counter. We read the marker on
render ticks and the samples in the OBS mix. This includes OBS
buffering and excludes the display and speakers.

In eight pairs of starts under load, the first picture appeared a
median 1,042 → 645 ms after connection. The first sound reached the
mix in 1,026 → 641 ms. Both played the first two seconds without
audio breaks. The shorter startup needs JPEG and an initial clock
round trip of at most 2 ms. A burst can delay that start while the
receiver measures again.

We also ran a video-only source alongside a separate Teleport Audio
Track. Another source in the sender made OBS add buffering while
playing. We compared median delays for picture and sound over five
seconds once the sender had settled.

| Extra buffering on the sender | Gap in 1.9.0 | Gap in 1.9.1 |
|---:|---:|---:|
| 64 ms | 53.6 ms | 7.7 ms |
| 106 ms | 92.9 ms | 5.6 ms |
| 191 ms in steps | 193.1 ms | 0.5 ms |

The picture is sampled once per 16.7 ms render tick. All three gaps
fell below one tick. Brief breaks still occurred as the sender changed
its buffer. Automatic compensation stops at 250 ms.

### Short sound dropouts after an earlier stall

OBS needs 1,024 samples to mix a block. At 48 kHz, getting the last few
samples late can silence 21.3 ms even if every packet arrives in order.
The receiver used to count a previous missed block again after the sound
had caught up. A second short pause several seconds later could then
cost three fresh packets and leave about 64 ms of silence.

We fed a continuous sample counter through two OBS processes on the
same Mac at 1440p60, JPEG 90, through a 940 Mbit/s relay. We held one
audio packet every six seconds, seven times per run. With a normal
clock, the original 1.9.1 candidate lost 21 or 64 ms on affected
blocks. The fixed Mac package lost one 21.3 ms block at each pause.
It submitted every audio packet to OBS and the mix stayed continuous
between pauses.

We also repeated a ten-minute run with a −500 ppm clock offset in the
relay and 60 and 150 ms stalls at 200 and 400 seconds. The original
candidate had two extra interruptions, 63.9 and 21.3 ms. In the fixed
package the only interruptions were at the two stalls, 42.7 and 151.1 ms.
We measured median picture and sound delays of 38.4 and 38.7 ms. The two
runs had different host load and mixer timing. They do not predict how
often a dropout will occur between two physical PCs.

The receiver cannot fill a block OBS has already mixed. In a separate
run of the original candidate under CPU load with no deliberate network
stall, a packet reached OBS about 7 ms after the mixer had finished.
It left one silent block with no packet loss. The
[OBS log](SETUP.md#troubleshooting) now reports a short audio queue
separately from gaps in incoming packet timestamps.

### One connection

After 1.9.4 a receiver no longer tries the sender's other addresses while
it is connected. Measured on 2026-12-23 with 1.9.4 on loopback: one link
with two addresses, as a cable with IPv4 and IPv6 is, carried 60 fps JPEG
and sound and passed nothing for 0.4 to 2.5 s, four times per length.

| Stalls of 0.7 s or longer | Connection replaced | Sound lost |
|---|---:|---:|
| Other address known (1.9.4) | 2 of 20 | 0.83 s and 1.53 s |
| No other address (as now) | 0 of 20 | none |

Shorter stalls lost nothing either way. The failover measurements below
are of code that has since been removed.

### Returning to a better network path

After a move back to a better connection, 1.9.0 kept a copy of the
standby video for as long as that connection lasted. The receiver
now hands those messages directly to the media loop and releases
the queue as it catches up.

We ran `cargo harness --scenario failover-under-load --seed 42 --check`
four times per build on the same Mac with the same relay. Each run
used the 1440p60 game pan at 940 Mbit/s. These are medians for the
whole test process, measured by the Mac allocator.

| Heap in use | After warm-up | After switching back |
|---|---:|---:|
| 1.9.0 | 138.2 MiB | 183.7 MiB |
| 1.9.1 | 147.4 MiB | 143.9 MiB |

The test measures live allocations. The allocator can keep freed pages
resident. Four more runs of `path-flapping` on 1.9.1, with three
outages per run, ended within 6 MiB of the warm-up reading.

## The target moves only for lasting changes (1.9)

The 1.9 candidate below raised its target after 1.5 s of late frames and
doubled the wait before each lowering for good, and gave the sound 5 ms
over the latest packet sampled. Simulated through `Timing`, loading
screens every 3 minutes (frames 80 ms late for 3 s) held its target at
95 ms from minute 18 of a 3-hour stream, a receiver busy for 2 s every 4
minutes at 55 ms, and an unchanged jumpy link moved it four times in two
minutes. Now (docs/DESIGN.md §7) it rises on a level shift (3 s of late
frames needing within 6 ms of each other) or after 10 s of other
lateness, comes down after a clean minute (doubling to at most 8),
moves at most 3 times and then once per 20 minutes, and the sound gets
10 ms over its fastest packet sampled. In the same simulations: loading
screens, the busy receiver and the jumpy link move nothing in 3 hours
(42 ms throughout, 0 moves); three hours mixing those with a link
hiccup every 37 s, a slow minute and the raw output taking over move it
three times. The reviewer's sound case (one packet in four 10 ms late
for 1.5 s every 10 s, after settle) picks 39 ms and loses no window at
any of 10 mixer phases, as 1.8.8's 45 ms; the candidate's 31 ms lost 34
a minute.

Measured 2026-12-15 as below (the same driver, with a
`--split-audio` mode added), 1.8.8, the candidate and this build
interleaved, each run started at a 1-minute load of 6 or less, 20 s per
connection:

| | Connections | Target | Video delay | Audio delay | Frames shown | Sound interruptions | Moves |
|---|---|---|---|---|---|---|---|
| 1440p gigabit, 1.8.8 | 5 | 45-50 | 47.4 (43.7-54.2) | 50.0 | 4,626 / 4,628 | 1 | 0 |
| 1440p gigabit, candidate | 5 | 36-39 | 33.5 (31.7-46.4) | 36.0 | 4,624 / 4,626 | 0 | 0 (lead stepped in once) |
| 1440p gigabit, now | 5 | 37-38 | 39.6 (35.8-44.3) | 37.0 | 4,623 / 4,625 | 0 | 0 |
| 1440p localhost, 1.8.8 | 5 | 40-45 | 36.8 (35.2-52.4) | 40.0 | 4,629 / 4,629 | 0 | 0 |
| 1440p localhost, candidate | 5 | 32-33 | 31.3 (27.8-39.9) | 32.0 | 4,624 / 4,624 | 0 | 0 |
| 1440p localhost, now | 5 | 37 | 36.5 (30.4-36.8) | 37.0 | 4,626 / 4,626 | 0 | 0 |
| 1080p gigabit, 1.8.8 | 5 | 45 | 48.8 (39.7-53.2) | 45.0 | 4,627 / 4,627 | 0 | 0 |
| 1080p gigabit, candidate | 5 | 33-36 | 28.3 (25.7-42.0) | 35.0 | 4,627 / 4,627 | 0 | 0 |
| 1080p gigabit, now | 5 | 37 | 37.2 (31.5-39.0) | 37.0 | 4,626 / 4,626 | 0 | 0 |
| 1080p localhost, 1.8.8 | 5 | 40-45 | 39.1 (35.1-46.2) | 40.0 | 4,625 / 4,628 | 0 | 0 |
| 1080p localhost, candidate | 5 | 32 | 30.2 (26.6-32.4) | 32.0 | 4,625 / 4,628 | 0 | 0 (lead stepped in once) |
| 1080p localhost, now | 5 | 36-37 | 33.1 (27.8-35.7) | 37.0 | 4,621 / 4,625 | 1 (receiving OBS lagged 2 frames) | 0 |

The sound sets the target in every connection of this build: 36-38 ms,
22-23 ms of hold and transit plus the 10 ms and 5 ms. That costs 1-2 ms
over the candidate on gigabit and 4-5 ms on localhost, and it is 8-13 ms
under 1.8.8 at 1080p and 1440p over gigabit. In the candidate the audio
lead stepped in on 2 of 20 connections (sound needing 37.5 and 39.3 ms
against targets of 32 and 38); in this build on none.

- **A mid-stream fallback to OBS's raw output** (forced 8 s in, 1440p
  gigabit, the sender the candidate's, five runs each): this build rose
  2.7-3.2 s after the fallback, once, to 46-51 ms, and showed 1,225,
  1,210, 1,224, 1,224 and 1,224 of about 1,224 frames; the candidate rose
  1.1 s after it in two to four steps (to 47-49 ms); a 1.8.8 receiver
  (picking 30-35 from the candidate sender's faster frames) stayed put.
- **A picture source with no sound and an Audio Track source beside it**
  (three connections each): the candidate's picture source picked from
  the picture alone (32-35 ms); this build's counted the track's sound
  (37-38 ms, "sound 37 ms" in the log), and the track followed it.
- **Ten minutes** (1440p gigabit, the sender's clock 500 ppm slow, the
  link stalled 60 ms at 200 s and 150 ms at 400 s; the candidate's
  sender, as the fault relay predates frames in tiles): picked 38 ms; the
  sound needed 40-42 ms, the audio lead stayed in for 10 s and the target
  rose once, 21 s in, to 43 ms, then never moved again. Two interruptions,
  one at each stall; 35,706 / 35,722 frames. The candidate's runs in the
  section below picked 38-40 and in one moved six times (54-250 ms).

## One target for picture and sound, Faster Frame Capture on (1.9)

Measured 2026-12-15 on the M5 Pro with two headless OBS 33.0.3
processes (OpenGL, one clock), the plugin loaded in both as a user runs
it (a lab driver that is not in the repository): the sender's canvas carries a
marker of its render tick's time, its mix a sample-counter ramp, and the
receiver decodes both, so video delay is receiver tick minus sender tick
and audio delay is receiver mix minus sender mix. Each connection is a
fresh receiving OBS (its own render-tick phase), 20 s, game scene
panning, JPEG 90, audio stamped 3 ms early as OBS's mix is. "Gigabit"
is a relay that releases the sender's bytes at 940 Mbit/s. Candidate
and main ran interleaved, each run started at a 1-minute load average of
6.4 or less (one ten-minute run at 6.8). Video delay is the median of each connection's median and
moves with the tick phase by up to ±8.3 ms; the target does not.

| | Connections | Target | Video delay | Audio delay | Frames shown | Sound interruptions |
|---|---|---|---|---|---|---|
| 1440p gigabit, 1.8.8 | 15 | 45-50 | 51.3 (41.8-56.4) | 50.0 | 13,854 / 13,882 | 7 |
| 1440p gigabit, new | 5 | 38-39 | 41.8 (30.9-45.9) | 38.0 | 4,624 / 4,624 | 0 |
| 1440p localhost, 1.8.8 | 15 | 40-45 | 41.2 (33.3-52.6) | 40.0 | 13,874 / 13,878 | 1 |
| 1440p localhost, new | 10 | 32-34 (61 once) | 30.7 (25.8-55.2) | 32.0 | 9,201 / 9,253 | 2 |
| 1080p gigabit, 1.8.8 | 15 | 45-50 | 40.0 (37.3-51.4) | 45.0 | 13,815 / 13,883 | 6 |
| 1080p gigabit, new | 10 | 35-36 | 36.2 (28.3-41.4) | 36.0 | 9,249 / 9,249 | 0 |
| 1080p localhost, 1.8.8 | 10 | 40-45 | 38.8 (32.5-42.9) | 40.0 | 9,228 / 9,259 | 4 |
| 1080p localhost, new | 10 | 32-33 (66 once) | 33.9 (24.2-63.9) | 32.2 | 9,223 / 9,253 | 0 |

The sound sets the new target everywhere: at 1440p over gigabit the
picture needs 31-33 ms and the sound 38-39. The sending OBS hands audio
over in 1,024-sample blocks (21.3 ms), and on a busy link it waits a few
milliseconds behind JPEG bytes already in the socket, so sound cannot
play much earlier than that. Every missing frame and every interruption,
in either build, came in a run where one of the OBS processes lagged
frames as the machine got busier during it (load up to 9); the two
targets of 61 and 66 ms were busy starts. A third new 1440p gigabit run,
started at load 7.7 and left out, picked 37-40 with every frame shown.

- **The sound has less slack.** 1.8.8 picked from the picture alone in
  5 ms steps, which at 1440p left the sound about 17 ms to spare. The new
  target leaves the latest sound sampled 5 ms (the audio lead's margin
  and cushion). A stall of 10-20 ms in delivering sound that 1.8.8 rode
  out can now cost one 21.3 ms mixing window. One mixed-version run
  under machine load (both OBS processes lagged frames) lost one window
  on one connection and four on another.
- **A mid-stream fallback to OBS's raw output** (forced 8 s into the
  connection, 1440p gigabit, five runs each): a 1.8.8 receiver kept its
  target and lost 248, 0, 0, 18 and 9 of about 987 frames for the rest
  of the run; the new receiver raised its target 1.1-1.2 s after the
  fallback, in one to three steps (to 45-51 ms), and lost 1, 0, 0, 0 and
  0; the final build lost 0, 0, 0, 0 and 3 of 1,224. Its sound followed
  without an interruption, except once in the final build (96 ms, as
  the sending OBS lagged a frame). In one earlier run the sending OBS's
  own mix had a gap at that time, which the receiver played as sent.
- **Sender OBS audio buffering** (the ramp handed to OBS 25 ms late, so
  the sender's OBS buffers 42.7 ms; two runs of three connections each):
  1.8.8 video 83.7 and 85.4 ms, audio 83.0 and 80.7; new 78.3 and 83.5,
  80.4 and 79.8. Both re-sync the picture to the sound, alternating
  between two targets 10 ms apart as before.
- **GPU load beside the sending OBS** (a Metal compute load sized to
  about 8 ms every 16.7 ms; two runs of three each): 1.8.8 picked 55
  (once 70) and showed every frame. With the load at its heavier sizes
  the stall guard turned Faster Frame Capture off in both new runs and
  the target rose within seconds, in up to four steps, to 48-56 ms
  (5,547 / 5,551 frames); at the lighter sizes it stayed on and the
  target stayed at 36-39 ms (5,533 / 5,550 frames, 3 interruptions as
  the receiving OBS lagged frames).
- **Mixed versions** (1440p gigabit, five connections each): a new
  receiver of a 1.8.8 sender picks from the picture (45-47 ms, raised
  once or twice by 1-3 ms as frames came later; one busy start at 80),
  in two runs with 2 and 6 sound interruptions, both while both OBS
  processes lagged frames (1.8.8 receivers lost sound just as often in
  the matrix runs that got that busy); a 1.8.8 receiver of a new sender
  picks 35 ms, as it would with Faster Frame Capture turned on, with no
  audio interruption or step.

**Ten-minute runs** (1440p gigabit through a relay that runs the
sender's clock 500 ppm fast or slow and stalls the link for 60 ms at
200 s and 150 ms at 400 s; one connection each, one run at a time,
4 minutes apart):

| Run | Target | Sound interruptions | Frames shown |
|---|---|---|---|
| 1.8.8, +500 ppm | 50 | 9 (2 at the stalls) | 35,692 / 35,726 |
| 1.8.8, -500 ppm | 50 | 51 (both OBS lagged ~60 frames) | 35,558 / 35,726 |
| 1.8.8, +500 ppm | 50 | 5 (2 at the stalls) | 35,710 / 35,726 |
| new, +500 ppm | 38 | 6 (2 at the stalls) | 35,673 / 35,725 |
| new, -500 ppm | 40, then 54-250 and back to 55 | 15 (13 in two load spikes) | 35,537 / 35,723 |
| new, -500 ppm | 39 | 2 (at the stalls) | 35,708 / 35,724 |

The stalls cost one interruption each in every run, the length of the
stall plus up to a mixing window. In the second new run the machine got
busy 342 s in and frames arrived over 200 ms late for seconds; the
target rose to the 250 ms cap, came down 14 s later and again 20 s
after that (to 41 ms), then rose once more when the sending OBS's
stall guard turned Faster Frame Capture off at 395 s, and came down
in two steps, 40 and 80 s apart, to 55 ms, what the raw output needs.
Each large move of the sound makes OBS place it afresh, which is most of
that run's interruptions. An earlier build that never lowered the
target held a load spike's 232 ms for the last four minutes of a run.

## Frames in tiles and strips paced to the link (1.9)

Measured 2026-12-15 on the M5 Pro. Two changes to the JPEG path: a
sender no longer resends tiles of the picture (128 pixels by one strip)
that are the same as in the frame before, and it wakes only as many crew
threads as code a frame twice as fast as the receivers' link carries it.

**Bytes**, quality 90, 480 frames of each clip through the production
encoder and decoder (a lab bench and clips that are not in the
repository). The decoded pixels are the same
with and without tiles; "flicker" is the experimental sender setting that
also skips tiles within 2 levels of what the receiver holds:

| Clip | 1.8.8 | Tiles | Tiles + flicker |
|---|---|---|---|
| Desktop (text, a moving cursor), 1440p | 308.4 Mbit/s | **76.0** | 76.0 |
| Strategy game upload, 1080p | 303.1 | 265.0 | 221.2 |
| MOBA capture, 1080p | 247.3 | 247.4 | **107.8** (PSNR-Y 41.76 → 41.66 dB) |
| First-person shooter capture, 1080p | 257.2 | 257.3 | 256.3 |

A still scene rendered by OBS itself (colour, image and text sources,
1080p, headless libobs) is the same from frame to frame bit for bit: 100.5
→ 0.72 Mbit/s. The MOBA capture's still areas flicker by one level, most
likely from how the clip was recorded, so whether "flicker" helps on a
real game is not known; the sender's minute log line says what share of
tiles it coded and skipped. With "flicker" on, a slowly moving smooth
gradient trails by one level (final-stream VMAF −1.7 on a synthetic
ramp), which is why it is off by default.

**Processing**, `cargo harness --only <scenario> --link 940 --seconds 8`,
main (1.8.8 plus fixes) and the candidate interleaved, five runs each,
median (range), CPU in ms of thread time per frame:

| Scenario | Sender CPU, main | Sender CPU, new | Receiver CPU, main → new | Latency p50, main → new | Mbit/s |
|---|---|---|---|---|---|
| game-1080p60 | 4.92 (4.84-4.97) | **3.89** (3.78-4.12) | 5.14 → 5.30 | 6.23 → 6.08 ms | 318 → 316 |
| game-1440p60 | 7.79 (7.67-8.01) | **7.14** (6.63-7.51) | 9.04 → 9.27 | 9.70 → 9.35 ms | 492 → 491 |
| game-4k60 | 14.85 (14.82-15.05) | **12.92** (12.85-13.50) | 16.21 → 16.36 | 19.10 → 17.28 ms | 914 → 910 |
| jpeg-1440p60 (partly still) | 6.27 (6.23-6.33) | **4.93** (4.74-5.11) | 5.87 → 5.86 | 7.97 → 6.89 ms | 411 → 356 |

No run lost a frame. The game scenes pan, so no tile is ever skipped
there: the sender's saving is the pacing, and comparing tiles on a frame
that changes everywhere costs nothing measurable at either end (the
candidate with `TELEPORT_TILES=0` measured the same). The 1440p saving
moved between sessions: 17 %, 8 % and 10 % in three, the two candidate
builds being equal head to head.

**What the review changed.** A receiver of tiles decoded every frame
into its reference and so never dropped one: after a one-second flood the
next frame was shown 3.7 s late and memory grew without bound. It now
decodes at most four frames in tiles at once and otherwise drops the
frame, forgets the reference and asks for every tile, which showed the
same frame 55-125 ms late. A strip that failed to decode left its later
tiles marked valid; they are unknown now until coded again.

## Frame delivery and 4:4:4 JPEG in 1.8.7

On 2026-12-13 we measured the 1.8.7 pipeline on the same Apple M5 Pro
(18 cores, 1 kept busy, `--seconds 8`) after adding the direct `libjpeg`
planar strip decoder with header-table reuse, NEON/SSE2 pixel/alpha
kernels, `write_vectored` batching, lock-free receiver payload buffer
recycling, and planar 4:4:4 / 4:2:2 JPEG encoding with screen-tuned
tables.

| Stream | Link | Latency p50 / p95 | Encode / decode | Bitrate | CPU |
|---|---|---:|---:|---:|---:|
| 1080p60, JPEG 90 | localhost | 1.1 / 1.3 ms | 0.6 / 0.3 ms | 318 Mbit/s | 3.1 % |
| 1440p60, JPEG 90 | 940 Mbit/s | 9.7 / 10.8 ms | 0.7 / 0.1 ms | 492 Mbit/s | 7.7 % |
| 1440p60, JPEG 90 | 2,350 Mbit/s | **4.4 / 4.6 ms** | 0.7 / 0.1 ms | 492 Mbit/s | 6.1 % |
| 1440p60, JPEG 95 | 2,350 Mbit/s | **6.4 / 6.6 ms** | 0.8 / 0.2 ms | 750 Mbit/s | 8.0 % |
| 4K60, JPEG 90 | localhost | 2.8 / 3.1 ms | 1.5 / 0.7 ms | 914 Mbit/s | 9.8 % |

All runs delivered 480/480 frames and 375/375 exact audio packets with
0 missing.

### 4:4:4 vs 4:2:0 at 1440p60 (offline RGB PSNR)

Extending `media::jpeg::planar` (screen-tuned quant and luma AC Huffman
tables) to 4:4:4 (`I444`) and pairing it with GPU `I444` capture under
**Faster Frame Capture → Full colour (4:4:4)** keeps bandwidth well
within 2.5 GbE while dramatically sharpening coloured HUD text and thin
UI lines compared with 4:2:0 (`NV12`):

| Format & quality | Gameplay pan Mbit/s | Gameplay RGB PSNR | Test card Mbit/s | Test card RGB PSNR |
|---|---:|---:|---:|---:|
| 4:2:0 (`NV12`) Q90 | 492 Mbit/s | 34.4 dB | 380 Mbit/s | 21.3 dB |
| 4:2:0 (`NV12`) Q95 | 750 Mbit/s | 35.6 dB | 578 Mbit/s | 21.4 dB |
| 4:4:4 (`I444`) Q85 | 497 Mbit/s | 34.9 dB | 401 Mbit/s | 38.2 dB |
| 4:4:4 (`I444`) Q90 | 641 Mbit/s | **37.0 dB** | 496 Mbit/s | **39.8 dB** |

At 1440p60 Q90, 4:4:4 uses 641 Mbit/s (~27 % of 2.5 GbE) — less than
4:2:0 Q95 (750 Mbit/s) — while improving true RGB PSNR by +2.6 dB on
gameplay and +18.5 dB on fine coloured UI/text.

### Reliability verification in 1.8.7

- Virtual time: `cargo harness --replay fixtures/partial-mix.json` and
  `cargo harness --simulate 50000 --seed 42` passed (50,000/50,000).
- Live harness: `--sync 20s --link 940` (0 µs skew), `--rate --link 940`
  (0 dropped frames in adaptive step vs 162 fixed), `--chaos 60s --overlap`
  (3/3 combined faults, 63 ms p50 recovery), `--chaos 30s` (`game-1080p60`
  `LinkSlow` 192 ms / `PathDies` 594 ms), and all 8 named reliability
  profiles (`sleep-wake`, `device-recovery`, `audio-buffer-staircase`,
  `display-change`, `track-desync`, `multi-receiver`, `path-flapping`,
  `codec-switch`, plus `failover-under-load`) passed.
- Headless OBS 33.0.3: `smoke --release` and `smoke --release --chaos 20s`
  passed (VideoToolbox H.264, 4-track raw mixer chaos at 0.48 ms worst
  skew, Render Delay camera chaos, and 251 source lifecycles with worst
  teardown 108.8 ms and zero FD/thread growth).

## Buffered playback in 1.8.5

On 2026-12-13 we ran five fresh pairs of headless OBS 33.0.3 processes
on one Apple M5 Pro. Each process loaded the published macOS 1.8.5 plugin.
The sender shared Program at 2560×1440, 60 fps, NV12, JPEG 90, with
adaptive quality and Faster Frame Capture off. A loopback relay capped
the connection at 940 Mbit/s. Both processes used the same host clock.

Each connection picked a **50 ms playback target**. Video can change
only on a render tick, every 16.7 ms at 60 fps. The two render loops
start at different points in that interval, so the same target can
produce different delays. These are medians within each run.

| Run | Video, sender tick to receiver tick | Audio, sender mix to receiver mix |
|---|---:|---:|
| 1 | 49.2 ms | 50.0 ms |
| 2 | 48.7 ms | 50.0 ms |
| 3 | 54.9 ms | 50.0 ms |
| 4 | 55.1 ms | 50.0 ms |
| 5 | 49.6 ms | 50.0 ms |

We matched numbered frames in the synthetic pan and corresponding
48 kHz stereo level changes in the two OBS mixes. Each eight-second
window after warmup (frames 150–629) contained all 480 video and 480
audio markers at both ends. The video timing includes sender readback,
encoding, transfer, decoding and the wait for the receiver's render tick.
It excludes game capture before Program and any display or stream delay
after the receiving OBS. Separate PCs add independent clocks and a real
network. These short tests did not simulate stalls.

### Where the 50 ms goes

We repeated the same test five times with a release build of the
`v1.8.5` tag that logged timestamps at each stage. All five connections
again chose 50 ms. The averages below use the same 2,400 matched frames
and 2,400 audio markers throughout, so consecutive stages add up.
Subtracting the time to delivery from the target shows how much room
each path had left: 19.2 ms for video and 33.3 ms for audio.

| Video stage | Mean duration | Time since sender render tick |
|---|---:|---:|
| OBS renders Program and hands the raw frame to Teleport RS | 21.30 ms | 21.30 ms |
| From sender input to arrival of the first JPEG strip | 1.08 ms | 22.38 ms |
| Remaining strips arrive while encoding and decoding continue | 8.26 ms | 30.64 ms |
| Receiver finishes decoding and hands the frame to the playback queue | 0.12 ms | **30.76 ms** |
| Frame waits in the playback queue until hand-off to OBS | 10.95 ms | 41.72 ms |
| From hand-off to the receiving OBS render tick | 6.27 ms | **47.99 ms** |

JPEG encoding, transfer and decoding overlap. Together they took
**9.46 ms** from sender input to decoded frame. Adding separate codec
times to that interval would count work twice. The 9.6 ms in the
[network table](SETUP.md#which-network) is a median from a separate
harness test.

The decoded frame had **19.24 ms** left until the 50 ms target. The
actual gap to the receiver's render tick averaged **17.23 ms** because
the chosen tick can fall on either side of the target. Tick timestamps
are scheduled times. One frame reached OBS 1.57 ms after its nominal
tick and still appeared on that tick. We kept it in the averages.

| Audio stage | Mean duration | Time since sender mix timestamp |
|---|---:|---:|
| Sending OBS hands over the 1,024-sample block containing the marker | 14.00 ms | 14.00 ms |
| Teleport RS delivers the packet to the receiving source | 2.70 ms | **16.70 ms** |
| From packet arrival to the marker's timestamp in the receiving mix | 33.29 ms | **49.99 ms** |

Audio runs alongside video. We matched each level change to its
position within a 48 kHz block. The last row uses the scheduled mix
timestamp, so it includes time reserved for playback. Both tables round
each value independently.

## Frame delivery in 1.8.5

The [network tables](SETUP.md#which-network) and [localhost results](DEVELOPMENT.md#performance)
use the 1.8.5 harness on the same M5 Pro with one core kept busy.
Each run lasted eight seconds. Timing starts when the harness submits
a frame for encoding and ends when the receiver hands off the decoded
frame, before OBS playback. In the 1440p60 JPEG 90 pan, median delivery
took 9.6 ms at 940 Mbit/s and 4.5 ms at 2350 Mbit/s. These are separate
tests from the two OBS processes above.

All 20 JPEG runs delivered 480 of 480 frames each. Both VideoToolbox
HEVC runs skipped four frames at startup and delivered the remaining
476 in order. All 22 runs delivered 375 exact audio packets each.
The [offline JPEG test](HARNESS.md#test-harness) counts video bytes over
the full pan and samples RGB PSNR at frames 120, 240 and 360.

To repeat the 1440p60 gigabit test, run
`cargo harness --only game-1440p60 --jpeg-quality 90 --link 940 --seconds 8 --check`.
Use `--link 2350` for 2.5 GbE or omit `--link` for localhost.

### JPEG quality in 1.8.5

The [JPEG quality table](SETUP.md#jpeg-quality) reports average video
rates for the detailed pan at 60 fps. These runs used simulated 2.5 GbE.
Delivery times cover encoding, transfer and decoding. The table shows
the lowest RGB PSNR across frames 120, 240 and 360.

| Stream | JPEG quality | Delivery p50 / p95 | Minimum RGB PSNR |
|---|---:|---:|---:|
| 1080p60 | 90 | 3.0 / 3.1 ms | 36.6 dB |
| 1080p60 | 95 | 4.1 / 4.3 ms | 40.8 dB |
| 1080p60 | 100 | 7.1 / 7.3 ms | 53.1 dB |
| 1440p60 | 90 | 4.5 / 4.7 ms | 37.1 dB |
| 1440p60 | 95 | 6.4 / 6.7 ms | 41.0 dB |
| 1440p60 | 100 | 11.3 / 11.8 ms | 53.2 dB |
| 4K60 | 90 | 7.6 / 8.4 ms | 37.8 dB |
| 4K60 | 95 | 11.9 / 12.5 ms | 41.4 dB |
| 4K60 | 100 | Exceeded link capacity | — |

At 4K60 and quality 100, the video alone averaged 2,849 Mbit/s.
In a separate gigabit test at 1080p60 and quality 100, video averaged
854 Mbit/s and p95 delivery took 17.1 ms.

## 1.8.2 on macOS, 2026-12-12

The 1.8.2 sender includes the changes tested in 2.0.0-rc.1 (RC 1).
The receiver includes the playback change tested in 2.0.0-rc.2 (RC 2).
The experimental Mac GPU path remains separate.

### Package compatibility

Two headless OBS processes on one M5 Pro sent a 720p60 test pattern
and an audio ramp over loopback. We tested the extracted 1.8.2 package
with 1.8.1 in both directions using HEVC, then 1.8.2 at both ends using
H.264 and JPEG. Each eight-second run showed all 480 markers in order
with no internal silence in the received ramp. The adaptive 1.8.2 HEVC
and H.264 senders both raised their targets during capture. These short
runs check compatibility, leaving physical links and independent clocks
for two-PC testing.

### Buffered playback in RC 2

A buffered HEVC or H.264 receiver sometimes decoded a usable picture
and then skipped it because it was over 50 ms old and a newer packet
was queued. OBS might already have scheduled it for 75 ms. RC 2 can
use the time left until that scheduled presentation, capped at 100 ms.
The change adds no waiting and leaves JPEG and immediate mode alone.

### Replaying the same encoded pictures

A local TCP sender replayed recorded HEVC access units with PCM audio
to the actual receiver plugin in headless OBS. After settling at a steady
pace, the sender held one packet for one frame interval, releasing it
alongside its successor, every third frame for racing and every other
frame on cuts. Base send delay was 43 and 45 ms respectively. The
earlier receiver in RC 1 uses the 1.8.1 catch-up rule. Run order reversed
on the second pass.

| Scene | Distinct inputs | RC 1 shown | RC 2 shown | RC 1 p95 ms | RC 2 p95 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1440p racing | 465 | 289 / 303 | 395 / 403 | 66.7 / 83.3 | 66.7 / 66.7 |
| 1080p scene cuts | 450 | 240 / 240 | 309 / 303 | 83.3 / 83.3 | 83.3 / 83.3 |

Distinct markers count once on the receiving OBS Program output. Delay
runs from the marker's nominal input time to the first render tick showing
it. OBS chose 70 or 75 ms for racing and 75 ms on every cuts run.
All shown markers arrived in order. With evenly paced racing packets,
both showed all 465 markers at 66.7 ms p95. Immediate mode on cuts showed
239 and 240 with a 66.7 ms p95. Showing more frames can cost CPU. On
the cuts runs the whole replay process averaged 1.15 CPU seconds with
RC 1 and 1.35 with RC 2 including warmup.

The controlled burst pattern isolates this effect. In a separate test
of the engine pacer, one of two ordinary racing passes lost ticks as
incoming delay rose past the delay chosen at startup. The receiver
still cannot recover a missed presentation deadline or correct a
sustained change in network conditions by itself.

### Full sender and receiver in separate OBS processes

Two headless OBS instances on one Mac ran matching versions at both ends.
The sender played new 1440p racing footage or alternating 1080p gameplay
scenes, with a frame counter and a 48 kHz audio ramp. The receiver rendered
the Teleport source to its own Program canvas. Unlike the 100 ms playout
reconstruction below, these scores use the actual received OBS pictures.
The first pass captured raw video, aligned it to the nearest render tick
using the playback delay picked at startup and encoded the output to
1080p x264 at 8 Mbps. The repeat recorded only the markers. Quality scores
are one observation per setting.

On direct loopback, two passes without raw capture showed every distinct
source picture on both versions. That was 479 and 480 on racing with HEVC
100, and 480 both times on cuts with JPEG 90. Both versions chose 60 ms of
playback delay for HEVC and 40 ms for JPEG. With raw capture on, the
HEVC delay was 105 ms on 1.8.1 and 90 ms on RC 2. Capture load, startup
timing and different render phases can all affect these figures.

For the next runs the downstream data passed through a separate TCP
connection in a Linux VM with 0.2% random loss configured. TCP handled
retransmission. The extra hop adds jitter even without artificial loss.
The number of distinct input pictures and the random losses vary per run.
Counts show distinct pictures rendered out of the distinct pictures sent
by OBS in each 480-tick sequence. A repeat on the sending side does not
give the receiver a new picture to show.

| Scene and HEVC target | First pass | Repeat | First pass VMAF |
| --- | ---: | ---: | ---: |
| Racing, 1.8.1 at 100 Mbps | 349/457 | 374/479 | 66.7 |
| Racing, RC 2 at 100 Mbps | 382/475 | 406/475 | 70.4 |
| Racing, 1.8.1 at 8 Mbps | 380/480 | 387/480 | 68.4 |
| Racing, RC 2 at 8 Mbps | 479/480 | 460/480 | 80.2 |
| Racing, RC 2 adaptive up to 100 Mbps | 467/476 | 387/480 | 82.4 |
| Cuts, 1.8.1 at 8 Mbps | 412/463 | 434/476 | 83.2 |
| Cuts, RC 2 at 8 Mbps | 413/460 | 443/448 | 80.2 |

The strongest repeatable gain here was racing at 8 Mbps. All pictures
shown at this setting reached a render tick within 100 ms of the input
marker, with p95 of 88.1 and 87.2 ms on 1.8.1 versus 78.8 and 64.8 ms
on RC 2. Total measured sender and receiver process CPU time ranged from
2.05 to 2.40 seconds for these eight-second sequences. The VM cost is
excluded. These short trials do not establish which version uses less CPU.

The cuts result is a warning against generalizing. Showing more pictures
over the sequence did not guarantee better quality at a given moment.
The first cuts run had 403 distinct pictures within 100 ms on 1.8.1 and
393 on RC 2. The repeat had 434 and 443 respectively. Adaptive also
varied more than fixed 8 on racing. Across all 26 runs the receiver
reported no audio gaps, and there were no reordered or unknown markers.
The machines shared a clock. A physical dual-PC comparison is still needed.

### Upgrading one side and checking the OBS mix

A further 14 runs tapped the left channel of both OBS mixes. Each 48 kHz
sample in the input ramp named its position. The non-silent spans matched
byte for byte in all 14 pairs, 5,365,907 samples in total. No silence
interrupted the ramp in either mix. Only complete blocks mixed by the
sender count. The first and last partial blocks of a clip can be absent.

On direct loopback all four version pairings showed 480/480 pictures with
JPEG 90 on cuts and again with HEVC at 8 Mbps on racing. With the extra
TCP hop and loss enabled, the racing runs gave these results. Each used
the same input and fixed 8 Mbps HEVC. The repeat used new random losses.

| Sender | Receiver | Pictures shown of 480 | TCP retransmissions | p95 absolute A/V offset, ms |
| --- | --- | ---: | ---: | ---: |
| 1.8.1 | 1.8.1 | 365 / 362 | 34 / 7 | 7.5 / 8.1 |
| RC 2 | 1.8.1 | 358 | 13 | 4.5 |
| 1.8.1 | RC 2 | 477 | 5 | 6.0 |
| RC 2 | RC 2 | 471 / 468 | 3 / 1 | 4.0 / 2.4 |

Upgrading the receiver first is worth testing on a congested link.
Retransmission counts differ here. The replay with identical bursts above
isolates the effect of the receiver change. Offset compares each picture's
first render tick with its corresponding sound in the receiving mix.
It excludes absent pictures and held repeats. The largest single offset
was 30.9 ms. These eight-second runs share a clock and cannot establish
long-term sync.

### Slow and fast clocks, and an intermittent audio interruption

The longer 1080p60 JPEG drift test found two intermittent failures on RC 2.
In the first, during heavy system load, audio jumped by 21.3 ms at 88 s
with a +500 ppm sender. The second occurred 24 s into the −500 ppm run
without that load. Both kept stable ten-second medians. A full 1.8.1
comparison passed, as did a further RC 2 run with a stricter check for
silence in the OBS mix. Neither failure had a trace of actual push times,
so their cause remains open.

The last RC 2 run held 25 and 24 ms medians over three minutes per clock
offset with no internal silence. The separate 60 and 150 ms forced stalls
left up to 138 ms silent with RC 2 and 167 ms with 1.8.1. Timing recovered
on both. Counting transport gaps alone misses this.

To isolate a single missed mixing window, a 1.8.1 sender delayed seven
bursts by 38 ms at five-second intervals. With 25 ms playout both receivers
showed 2,331/2,400 pictures and both exhibited 21.3 ms audio steps. The
OBS mix timestamps were continuous. Some windows contained silence. The
sound returned within 1 ms of its usual delay in at most 2.4 seconds.

Adding 20 ms of delay to the sender's first 1.3 seconds made both receivers
choose 45 ms. With the same seven stalls, both had no silence or jumps
and showed 2,332/2,400 pictures. That extra 20 ms would affect the entire
session. The candidate keeps the existing playout policy.

### Sender bandwidth in RC 1

Fixed JPEG 90 remains the default. The sender drops recognized encoder
padding automatically. Adaptive bitrate is optional. For a known bottleneck
try a low fixed HEVC target first.

### Where removing padding helps

Twelve VideoToolbox recordings produced identical SHA-256 hashes for all
6,547 decoded frames before and after removing terminal filler, including
startup and drain. On a held 1080p picture with a running counter and one
scene change, HEVC went from 100.0 to 6.2 Mbps and H.264 from 100.6 to
15.6 Mbps. On 1440p racing, HEVC only fell from 108.5 to 108.1 Mbps.
These are payload rates on identical recordings, before network drops.

During separate live tests of the held scene over a 50 Mbps relay, 1.8.1
delivered zero of 480 ticks within 100 ms at a 100 Mbps target with
either codec. The candidate delivered 422 with HEVC and 172 with H.264.
Large keyframes still stalled the picture. Filler removal alone does
not make a high target safe on a slow link.

### Variable bandwidth

The sender ran in a separate headless OBS process on one M5 Pro, using
OpenGL and the macOS VideoToolbox encoder. A 1.8.1 engine receiver
decoded the video. Open-mode TCP went through a local relay with 940,
110, 36 and 940 Mbps downstream limits starting at ticks 0, 80, 175 and
345. Each run lasted eight seconds at 60 fps. The racing footage starts
at 01:00 of the SuperTuxKart recording linked below. The cuts alternate
two-second 1080p clips of 0 A.D. and Freedoom.

| HEVC sender target | Racing ticks | Racing VMAF | Cuts ticks | Cuts VMAF |
| --- | ---: | ---: | ---: | ---: |
| 1.8.1 fixed 100 Mbps | 152 / 152 | 31.3 | 203 / 204 | 40.3 |
| 1.8.1 fixed 16 Mbps | 457 / 451 | 79.7 | 460 / 461 | 89.6 |
| 1.8.1 fixed 8 Mbps | 475 / 480 | 79.7 | 468 / 467 | 89.2 |
| RC 1 adaptive up to 100 Mbps | 454 / 436 | 79.6 | 444 / 435 | 85.4 |

Each pair shows two counts out of 480, with the run order reversed on the
second pass. A tick counts if decoded within 100 ms of its OBS timestamp,
including repeated input pictures. Only the first pass recorded video.
For VMAF, reconstruct playout at 100 ms using the newest available picture
at each tick, holding the last one through gaps. Crop the bottom 32 lines
containing the counter from both sides, scale to 1080p and encode the
result with x264 veryfast at 8 Mbps before comparing with the original
source. This includes freezes and OBS input repeats. It does not measure
the receiving OBS compositor or the display.

A longer test of the controller with the same receiver started with 16 s
at 940 Mbps, then 8 s at 36 and 16 s at 940. The two adaptive runs met
363 and 362 of the 480 deadlines in the slow interval, followed by all
960 in each recovery interval, reaching 100 Mbps again. Fixed 16 met 380
and then 960. Fixed 100 met zero and then 904. Adaptation can preserve
headroom on a fast network but takes time to react to a sudden drop.

### Healthy link, audio and interruptions

The same RC 1 sender ran another pass with all outputs recorded on the
940 Mbps relay. The scores use the same final stream encode as above.

| Fixed target | Racing video Mbps | Racing p95 ms | Racing VMAF | Cuts VMAF |
| --- | ---: | ---: | ---: | ---: |
| HEVC 8 Mbps | 8.7 | 42.8 | 80.5 | 90.2 |
| HEVC 16 Mbps | 17.3 | 44.5 | 82.7 | 91.5 |
| HEVC 100 Mbps | 107.6 | 49.1 | 84.1 | 91.9 |
| JPEG quality 90 | 158.5 | 26.0 | 84.2 | 91.7 |

All runs hit 480 deadlines except HEVC 100 on cuts, which hit 476.
With the slowdown restored, RC 1 fixed at 8 Mbps hit 479 deadlines
on racing and 469 on cuts, with scores of 80.4 and 89.2. The low
target helps on an overloaded link and sacrifices detail on a clear one.

At 940 Mbps, both versions delivered all 480 racing ticks with fixed HEVC
100 and JPEG 90. Both hit p95 of 48.9 ms with HEVC and 25.9 ms with JPEG.
HEVC p95 absolute changes between successive delays were 8.3 and 8.6 ms
respectively. The process used about 0.27 CPU cores for HEVC including
recording, and 0.81 and 0.80 cores for JPEG without recording. This
includes OBS, the sender, relay, receiver and probe. Whole-device GPU
samples varied with system activity and cannot isolate encoder cost.

With two simultaneous OBS processes, independent 940 Mbps relays and
four busy CPU workers, both versions met all 480 deadlines for each
feed, 1440p HEVC and 1080p JPEG. One run per version. On 1080p cuts,
interrupting TCP mid-frame gave 471 ticks with 1.8.1 and 469 with RC 1.
A 150 ms stall gave 467 and 466. There is no demonstrated gain in
reconnect speed.

The 32 runs reported no audio gaps. Among matched audio samples and
video timestamps, p95 absolute offset was at most 0.02 ms per run.
Arrival delay could still exceed half a second during congestion.
This checks sample timestamps. Physical lip sync, separate clocks,
receiving OBS mix timing under load, other GPUs and real network paths
need separate tests.

An additional experiment sent the downstream bytes through a separate
Linux TCP connection in a local VM. A loopback queue applied 0.2% random
loss. TCP reported 9 to 189 retransmitted segments per affected HEVC run.
This extra hop caused substantial jitter even with loss disabled. In the
two racing trials with loss, the adaptive sender met 367 and 389 deadlines,
compared with 388 and 386 for fixed 8 on 1.8.1. With loss disabled the
same settings met 388 and 385. The relay limits what can be inferred
about physical packet loss.

## 1440p60 at default settings, 2026-12-12

The 1.8.0 candidate uses JPEG quality 90, NV12, Open mode and buffered
OBS playback. Adaptive quality and Faster Frame Capture stayed off. The
comparison uses 1.7.0, the performance preview described below and the
candidate on one M5 Pro. A TCP relay limits payload to 940 Mbit/s to
simulate gigabit Ethernet. The two OBS processes share a host clock.

### Picture and bandwidth

The candidate gives some of the preview's bandwidth savings back to
fine lines and colour gradients. At quality 90 it uses 3% less video
bandwidth than 1.7.0 on the pan and 4.5% less on the race. RGB PSNR
increased in both scenes. Luma SSIM improved over the preview but
remains slightly below 1.7.0. The candidate at 90 still trails 1.7.0
at 95 by 2.68 dB on the pan and 1.87 dB on the race.

| Scene and build | Video Mbit/s | RGB PSNR, dB | Luma PSNR, dB | Luma SSIM |
|---|---:|---:|---:|---:|
| Pan, 1.7.0 | 509.5 | 36.51 | 39.23 | 0.96583 |
| Pan, preview | 477.6 | 36.87 | 39.08 | 0.96355 |
| Pan, candidate | **494.4** | **37.17** | 39.35 | 0.96573 |
| Pan, 1.7.0 at 95 | 765.9 | 39.85 | 43.07 | 0.98499 |
| Race, 1.7.0 | 177.5 | 44.66 | 50.02 | 0.99668 |
| Race, preview | 166.0 | 45.07 | 49.12 | 0.99600 |
| Race, candidate | **169.5** | **45.39** | 49.43 | 0.99616 |
| Race, 1.7.0 at 95 | 261.0 | 47.27 | 53.05 | 0.99819 |

Video rate counts all JPEG bytes across 480 frames. The picture quality
figures above average 16 samples, one every 30 frames. The regular harness
and the [synthetic comparison](HARNESS.md#synthetic-samples) use the
minimum across frames 120, 240 and 360 instead.
SSIM uses 8×8 windows every four pixels in the original luma plane.
The pan is the harness game scene. The race uses 00:45–00:53 of
[SuperTuxKart by kimden STK](https://commons.wikimedia.org/wiki/File%3ASuperTuxKart_2.x_GP_with_24%25_handicap_and_road_tracks_%28open_source_Mario_Kart-like_Linux_game%29.webm)
([CC BY 3.0](https://creativecommons.org/licenses/by/3.0/)), decoded at
its native 2560×1440, 60 fps. The reference is the decoded VP9 clip.
This measures the additional loss from Teleport. Relative to 1.7.0,
mean RGB PSNR rose by 0.72 dB in the HUD region, 0.46 dB around the
horizon and trees, 0.35 dB in the sky and 0.66 dB on the road.

On 22 still frames interleaved to NV12 at quality 90, the candidate
improved RGB PSNR over both earlier builds on every frame. Compared
with 1.7.0 the text sample gained 3.76 dB for 2.1% more bytes and the
gradient gained 1.07 dB for 3.4% more bytes. Fifteen frames used fewer
bytes than 1.7.0. The largest increase was 9.95%. Luma SSIM rose on
eight frames and fell on fourteen, by at most 0.00075. Several samples
were used in tuning, so these counts describe only this set.

### Processing and delivery

Three 8 s runs per build and scene, rotating the order, with one core
kept busy. These are medians. CPU time sums work on all threads of
each endpoint process per frame. The relay runs separately. The timing
starts at the sender's push and ends at the decoder's hand-off, before
buffered playback. All 8,640 frames arrived in order with 8,640 exact
audio packets.

| Scene and build | Sender CPU ms | Receiver CPU ms | Hand-off p50 / p95, ms |
|---|---:|---:|---:|
| Pan, 1.7.0 | 8.31 | 8.93 | 9.85 / 10.22 |
| Pan, preview | 8.10 | 8.46 | 9.30 / 9.72 |
| Pan, candidate | 8.16 | 8.40 | 9.54 / 9.85 |
| Race, 1.7.0 | 6.19 | 4.724 | 3.95 / 4.38 |
| Race, preview | 6.17 | 4.37 | 3.76 / 4.35 |
| Race, candidate | 6.09 | 4.269 | 3.77 / 4.14 |

The busiest codec routines in samples of the preview were Huffman
coding and decoding. The candidate lets libjpeg-turbo use its fast
decoder on each [standalone strip](DESIGN.md#jpeg-path). Sending 30
strips instead of 45 saved little CPU and made local hand-off slower
in a separate trial. The strip count stays unchanged. On the candidate
pan the median push call took 0.16 ms. Just sending 494.4 Mbit/s at
60 fps takes 8.77 ms per frame on a 940 Mbit/s link.

The regular single-process harness on the same pan gave these results.
All 28 runs including the other resolutions and the test card passed,
with 13,440/13,440 frames and 10,500/10,500 audio packets.

| Build | Local p50 / p95, ms | Gigabit p50 / p95, ms | Gigabit p99, ms |
|---|---:|---:|---:|
| 1.7.0 | 1.37 / 1.52 | 9.82 / 10.09 | 10.36 |
| Preview | 1.36 / 1.60 | 9.21 / 9.56 | 9.76 |
| Candidate | 1.32 / 1.51 | 9.57 / 9.86 | 10.12 |

At 1080p60 and 4K60, single 8 s runs of the candidate gave 6.63 and
20.51 ms p95 on the relay, using 317 and 916 Mbit/s. At 4K60 this
leaves little room for competing traffic. Prefer 2.5 GbE.

### Buffered playback in OBS

Two headless OBS 33.0.3 instances ran the program sender and the
receiving source. Each build delivered all 480 video and audio markers
in the measured 8 s after warmup. All chose a 50 ms delay. The
candidate took 22.35 ms from the sender render tick to its raw callback
and 50.00 ms from sender tick to receiver tick, with audio at 49.99 ms.
The relative phase of the two render loops can move that video result
by half a frame in either direction. A single run per build cannot
establish a change in end-to-end delay.

A separate test fed the receiver from the engine at nine offsets
across one frame interval, omitting OBS sender readback. All builds
chose 30 ms, rendered at 38 ms p95 and kept picture and sound within
8.1 ms at p95. All 2,700 sound markers played per build. The candidate
decoded all frames and OBS showed 2,698 of 2,700, compared with 2,700
for both earlier builds. The two skips coincided with readback taking
about 46 ms. A recheck at 15.8, 16 and 16.2 ms showed all 900 frames
and played all 900 markers. A busy host can still miss a render tick.

In 12 mixed-version and same-version runs the candidate and 1.7.0
delivered 180 ordered frames and 180 exact audio packets each. Both
receivers produced the same pixels at five sampled frames from each
sender. This covered both scenes at quality 90 and the pan in Paired
mode at 95.

### Sustained delivery

The candidate ran the pan for 21 minutes at quality 90 with one busy
core, a 940 Mbit/s relay and the sender clock 100 ppm fast. The engine
pushed 75,601 frames and handed off 75,600 by shutdown, with zero
sender drops, gaps between frame numbers, repeats or reversals. All
59,065 audio packets arrived in order and sample-exact. The median of
the minute p95s was 10.75 ms, the worst 11.25 ms and the slowest
frame took 40.52 ms. Clock error peaked at 0.813 ms and the largest
minute of audio-to-video drift was under 0.001 ms. Resident memory
peaked at 83.5 MiB and grew by 0.07 MiB/h after the first ten minutes.
These counts end at engine hand-off, before OBS renders the frame.

```sh
cargo harness --only game-1440p60 --soak 21m --link 940 --check --out harness-report/steady
```

## JPEG detail and link headroom, 2026-12-12

This section records the earlier performance preview, including its
longer stability and fault tests. Its quality 90 tables and receiver
predate the candidate above.

Game scene in a fast pan, Apple M5 Pro, one core kept busy. Latencies
are medians of three interleaved pairs of 8 s runs, comparing the codec
in `b3da5c3` (same as 1.7.0) with the new one at the same quality. The relay
limits TCP payload to 940 Mbit/s. Latency ends at the receiver hand-off,
before OBS displays the frame. Picture quality is the lowest RGB PSNR
of three frames sampled by the harness. Higher is better.

| Scene and quality | Video Mbit/s before → after | Min PSNR before → after | Video p95 before → after |
|---|---|---|---|
| 1080p60, 90 | 321 → 307 | 35.8 → 36.3 dB | 6.4 → 6.2 ms |
| 1440p60, 90 | 510 → 478 | 36.5 → 36.8 dB | 10.1 → 9.5 ms |
| 1440p60, 95 | 766 → 752 | 39.8 → 41.0 dB | 16.2 → 15.6 ms |
| 4K60, 90 | 965 → 882 | 37.4 → 37.6 dB | 254.1 → 20.9 ms |

After the receiver feedback changes, the build used for the plugin
package repeated these tests and the localhost tests below three times.
The four link medians in table order were 6.2, 9.5, 15.9 and 20.7 ms.
All 10,080 frames and 7,873 audio packets arrived. The sampled pictures,
crops and difference images matched the earlier preview byte for byte.

Video rate is the mean over the entire 8 s pan at 60 fps. For each
encoder, sum `part.data.len()` from `Encoder::stream_parts` on frames
0–479 of the harness game pattern, multiply by eight bits per byte
and divide by eight seconds. This excludes audio and transport headers.
The live harness rate samples the last second and varies with timing.

The original 4K60 stream needed 965 Mbit/s of video alone. The relay
delivered about 930 Mbit/s, so frames queued and the run took
longer to finish (58.2 fps). The new stream delivered 60.0 fps,
with 480/480 frames and 375/375 sample-exact audio packets in each run.
The large latency change comes from crossing that bandwidth threshold.
The new p95 still exceeds a 60 Hz frame interval. Different content or
other traffic can fill the remaining headroom. Prefer 2.5 GbE for 4K60.

The encoder uses one pass and changes how it quantizes 4:2:0 JPEGs
at whole MCU widths. It keeps the lowest frequencies intact relative
to the standard tables and gives more precision to colour edges and
fine lines. The trade-off is less precision in mid-frequency brightness
detail. Some scenes can lose luma fidelity even when RGB PSNR improves,
and heavy noise can cost more bits. A fixed luma AC Huffman table at
76–95 saves bytes without changing decoded pixels or waiting for the
rest of the frame. Quality 75 and below, 99 and 100 use the standard
tables. Neither the decoder nor the wire format changes.

For a check beyond the pan, both builds also encoded and decoded 22
local I420 frames using the strip encoder. Twelve were the game and
test card at two offsets and three resolutions. The others included
text, colour bars, a gradient, photos and random noise. Several were
used to tune the tables, so these counts describe this set only.

| Quality | Smaller JPEGs | Higher RGB PSNR | Largest size increase | Worst change in luma PSNR |
|---|---|---|---|---|
| 85 | 17/22 | 20/22 | 3.7% | −0.48 dB |
| 90 | 18/22 | 21/22 | 7.3% | −1.03 dB |
| 95 | 19/22 | 22/22 | 7.2% | −1.09 dB |
| 98 | 3/22 | 22/22 | 13.5% | −1.14 dB |

At 90 the one RGB decrease was 0.03 dB on the gradient. Random noise
cost 5.9% more bytes. At 98 the six game frames used 0.2–0.6% more
bytes and gained 1.3–1.7 dB in RGB and about 0.6 dB in luma. Other
content can cost substantially more bandwidth. At 75 and 100 the
sizes and both PSNR readings matched on all 22 frames.

For compatibility, separate sender and receiver processes ran every
pairing of 1.7.0 and the preview. The four settings were 1080p NV12 at
90 (open), 1440p NV12 at 95 (paired), 4K I420 at 98 (open) and 1080p
NV12 at 100 (paired). All 16 runs delivered 180 ordered frames and 180
sample-exact audio packets each. Both receivers decoded identical pixels
at five sampled frames from each sender. At 100 both senders also matched.

Without the relay, localhost p95 changed from 1.26 to 1.22 ms at
1080p60, 1.78 to 1.74 ms at 1440p60 and 2.99 to 2.88 ms at 4K60.
CPU at 4K60 went from 10.2% to 9.7% of the machine. The encode time
there went from 1.51 to 1.43 ms. Most of the gain over the link
comes from sending fewer bytes.

Reproduce the two 1440p runs with the same load on both builds. The
offline test counts all the parts as a complete JPEG per frame.

```sh
cargo harness --seconds 8 --link 940 --only game-1440p60 --out harness-report/q90
cargo harness --seconds 8 --link 940 --only game-1440p60 --jpeg-quality 95 --out harness-report/q95
cargo test --release -p harness game_jpeg_bandwidth_and_detail -- --ignored --nocapture
```

### Adaptive JPEG quality

“Lower quality to avoid drops” remains off by default. The release
build ran `cargo harness --rate --check` at 1440p60, first at fixed
quality and then adapting. The relay ran at 940 Mbit/s for 15 s, at
470 for 30 s, then at 940 for another 40 s. All rows use the updated
encoder. The control restores the 1.7.0 sender logic and the original
feedback schedule. Each column gives the median of three runs.

| Adaptive logic and ceiling | Fixed drops | Adaptive drops | Adaptive p95 | Mean quality | Back to ceiling |
|---|---|---|---|---|---|
| 1.7.0, 90 | 71 | 0 | 53.9 ms | 87.0 | 4 s |
| Preview, 90 | 63 | 0 | 21.6 ms | 87.6 | 3 s |
| 1.7.0, 95 | 698 | 0 | 270.3 ms | 85.6 | 12 s |
| Preview, 95 | 690 | 0 | 67.5 ms | 86.8 | 8 s |

Drops, delivery and mean quality cover the 30 s slowdown. Recovery
starts when the full link rate returns. All six adapting preview runs
settled at 88 and had no further cuts after the first 5 s. Early
queueing varied with the timing of the cut. At 95, p95 ranged from
187.4 to 276.8 ms in the control and 64.5 to 95.6 ms in the preview.
One control run lost 30 frames in the first five seconds. The other
two and all preview runs lost none. To run at that ceiling, add
`--jpeg-quality 95`.

Two timing effects mattered. A sender sometimes cut quality again
using an old report just before a clear one arrived. It now considers
each report once and holds quality steady when transit is falling
quickly. In another trace, a rise from 88 to 89 just 8 ms before the
next capacity estimate caused a fall to 85. Waiting long enough for
two reports plus scheduling jitter avoided this cycle.

To isolate the effect of the first reduction and feedback timing,
an earlier diagnostic build cut the link rate in half at five
offsets (0, 110, 220, 330 and 440 ms) after four seconds at the full
rate. Each slowdown lasted ten seconds. These runs used the new encoder
and a quality ceiling of 95 on the 1440p60 pan. Response is the time to
the first quality reduction. The last column averages the five runs.

| Rate change, Mbit/s | Initial action | Slowest response | Median p95 | Longest delay | Mean quality |
|---|---|---|---|---|---|
| 940 → 470 | Step of 4 | 572 ms | 349 ms | 540 ms | 81.2 |
| 940 → 470 | Step of 8 on a deep queue | 663 ms | 269 ms | 456 ms | 81.9 |
| 940 → 470 | Same, staggered reports | 390 ms | 188 ms | 273 ms | 82.9 |
| 1250 → 625 | Step of 4 | 761 ms | 127 ms | 215 ms | 88.7 |
| 1250 → 625 | Step of 8 on a deep queue | 799 ms | 99 ms | 220 ms | 88.0 |
| 1250 → 625 | Same, staggered reports | 499 ms | 52 ms | 147 ms | 87.6 |

No frames dropped during these slowdowns. Spacing pings and reports
apart reduced the worst delay on both links, though some individual
offsets were slower. The larger step costs about one quality point on
the faster link, where a smaller cut would sometimes suffice. It only
applies at quality 95 or higher, after the queue has stayed backed up
for 50 ms and the receiver has confirmed the connection is still live.
In a separate test, five brief 80 ms stalls used to cost two cuts, one
450 ms after the queue drained. Ignoring drained queues kept quality
at 90 and delivered all 1,200 frames.

### Clock measurements on a busy link

Timing a stream by halving each round trip can shift its timestamps if
the reply has to wait behind video. In a 70 s 4K60 trace at 940 Mbit/s,
the median request took 0.04 ms and the median reply took 13.95 ms.
Even the fastest reply in an eight-second window could be delayed by
several milliseconds. Varying the ping interval did not solve this.

Replaying the same 139 exchanges with a sender clock 100 ppm fast and
sampling the estimate every millisecond gave a maximum clock error of
7.57 ms with the old estimator and 0.82 ms with per-connection timing.
In two more 70 s traces with different ping intervals the maxima were
14.45 → 0.80 ms and 4.34 → 1.06 ms. The round trips reported to users
were identical throughout. See [timing](DESIGN.md#7-timing-latency-and-stats-protoclock-engine)
for how the receiver handles ambiguous exchanges.

Two 21-minute 4K60 runs used fixed quality, a sender clock 100 ppm
fast and one busy core, with no builds or other benchmarks alongside.
The first used the new clock estimator and the second also included
the staggered receiver reports. Each run pushed 75,599 frames and
showed 75,598, with no gaps, repeats, reordering or unreadable frames.
All 59,066 audio packets in each run arrived sample-exact.

| Quality | TCP payload limit | Worst minute p95 | Largest clock error | Peak RSS | RSS growth after minute 10 |
|---|---|---|---|---|---|
| 90 | 940 Mbit/s | 26.5 ms | 1.436 ms | 94 MiB | 0.21 MiB/h |
| 95 | 2350 Mbit/s | 14.0 ms | 0.848 ms | 101 MiB | 0.74 MiB/h |

The harness checks a 2 ms limit on clock error and 8 MiB/h on memory
growth. At 95 the largest one-minute change in audio-to-video timing
was 0.001 ms.

The packaged preview also ran at quality 90 for an hour on the
940 Mbit/s link with the same clock drift and load. It pushed 215,998
frames and showed 215,996. The harness detects loss from gaps between
stamps, so frames still in flight at shutdown do not count as lost.
There were no gaps, repeats, reordering or unreadable frames. All
168,752 audio packets arrived in order and sample-exact. The worst
minute's latency p95 was 26.7 ms and the slowest frame took 77.5 ms.
Clock error peaked at 1.809 ms. Resident memory peaked at 94 MiB and
grew by 0.27 MiB/h after minute 10.

```sh
cargo harness --soak 1h --only game-4k60 --link 940 --check --out harness-report/4k
cargo harness --soak 21m --only game-4k60 --link 2350 --jpeg-quality 95 --check --out harness-report/4k95
```

There is little headroom at 940 Mbit/s. An earlier run of the same encoder
overlapped other 4K streams and builds and lost 216 frames in 21
minutes. The relay, sender and receiver share one machine in these
tests. These runs cannot predict exactly what a game and two PCs on a real link
will deliver.

### Recovery from interruptions

The fault harness interrupted the link, restarted each endpoint, changed
video formats and resolutions, and disturbed the timestamps. The sender
clock ran 100 ppm slow. All 240 faults recovered inside the three-second
limit. OBS can hold the last picture during an interruption. The harness
recorded no blanks with the five-second hold, and no repeated or
out-of-order submissions. Frames were lost during the interruptions.

| Scene and link | Duration | Faults | Slowest recovery | Frames lost | Exact audio packets |
|---|---|---|---|---|---|
| 1080p60 Q90, 940 Mbit/s | 3 min | 32 | 616 ms | 575 | 8,288 |
| 1440p60 Q95, 2350 Mbit/s | 20 min | 208 | 1,526 ms | 4,532 | 53,921 |

The 1,526 ms recovery followed a sender restart. The 29 simulated path
failures in that run took at most 641 ms to recover.

```sh
cargo harness --chaos 3m --only game-1080p60 --link 940 --seed 7 --check --out harness-report/recovery
cargo harness --chaos 20m --only game-1440p60 --link 2350 --jpeg-quality 95 --seed 13 --check --out harness-report/recovery95
```

## Goal

Deliberately out of reach, to show where the limits are:

| Target | Start | Goal |
|---|---|---|
| 1080p60 latency p95 | 8.0 ms | ≤ 1 ms |
| 4K60 latency p95 | 28.6 ms | ≤ 3 ms |
| Bits at equal or better quality | 135 Mbit/s at 35.9 dB (1080p60)¹ | −25 % |
| 10 minutes of 1080p60 | not measured | 0 lost, 0 reordered |

¹ The original 135 Mbit/s reading was taken half a second after the
stream ended. The bitrate covers the last second, so the true rate was
about 265 Mbit/s. Ratios between readings taken the same way hold.
Fixed in the harness on 2026-12-09.

The project's main use is games, so from the game scene on, the headline
numbers are `game-1080p60` (the shipped defaults: NV12, quality 90,
Open since the default changed) and `game-4k60`. The test card's history stays below for
comparison.

Status on 2026-12-10 (commit d26ff83): 1080p60 p95 1.5 ms, 4K60 p95 3.3 ms, bits
unchanged, and **the 10-minute run is met**: 36,000 of 36,000 frames at
1080p60, none missing, reordered or repeated (p95 2.1 ms, worst frame
45 ms).

Longer runs (2026-12-09, `game-1080p60`, M-series Mac, commit 1fd7e67):

| Run | Frames | Result |
|---|---|---|
| `--soak` in real time, stopped after 15 min | 54,001 | 0 lost, 0 reordered; p95 1.9 ms |
| `--soak 1h --fast --cpu 50` | 2,448,789 (11 h 20 min at 60 fps), 583–745 fps | 1,647 lost (0.07 %), every one reported dropped by the engine; 0 reordered or repeated; worst minute p95 2.6 ms; memory −0.5 MiB/h; busiest minute 45.5 % CPU; audio 168,753 packets sample-exact |

The fast run's drops come from its own rate control, which raises the
rate until the engine starts dropping and then backs off; a 60 fps stream
never gets near that rate. What it shows is that no frame vanished without
the engine reporting it, and that nothing built up over 11 hours of frames.

## 1440p60 over gigabit Ethernet

Streamers are moving to 1440p, and a two-PC setup usually joins the PCs
with gigabit Ethernet. There the wire, not the CPU, sets the latency: a
1440p game frame at quality 90 is about 1.06 MB, 9 ms at 940 Mbit/s of
payload. So this goal is measured over `--link 940`, on the game scene,
with one core kept busy.

| Target | Start (2026-12-09) | Goal |
|---|---|---|
| game-1440p60 latency p95 over gigabit | 11.9 ms (JPEG), 14.3 ms (VideoToolbox HEVC) | ≤ 4 ms |
| Picture | 36.5 dB min PSNR (JPEG), 39.4 dB (HEVC) | ≥ 36 dB |
| CPU, both ends | 5.3 % of the machine (JPEG) | ≤ 3.3 % |
| 10 minutes of 1440p60 over the link | not measured | 0 lost, 0 reordered |

Where the 11.0 ms p50 of JPEG goes: encode 0.8, wire about 9.0, decode
0.8, the rest queues and hand-offs. It sends 508 Mbit/s, 54 % of the link.
VideoToolbox HEVC sends 26 Mbit/s and spends nearly all of its 9.7 ms in
the encoder. Two roads:

- **JPEG**: overlap encode, wire and decode by sending each strip as it is
  encoded and decoding strips as they arrive (saves about 1.6 ms; needs a
  protocol capability), and cut bytes. Quality 85 cuts 23 % for 1.7 dB;
  the arithmetic coder cuts 36 % at equal PSNR but costs about 7× the CPU.
  Reaching 4 ms needs about 60 % fewer bytes at equal quality.
- **Hardware HEVC/H.264**: the wire is nearly free, so the encoder's own
  delay is the target. Apple's is 9 ms at 1440p through FFmpeg; NVIDIA's
  low-latency presets, which most gaming PCs have, are unmeasured.

JPEG road, measured on 2026-12-09 (game-1440p60, Apple M5 Pro):

| Lever | Bytes | Latency over gigabit | Cost | Verdict |
|---|---|---|---|---|
| Arithmetic coding, in strips | −10 % (459 Mbit/s) | n/a | encode 7.2 ms, decode 6.8 ms, about 8 cores | no: the restart every strip resets its statistics, so most of the −36 % seen on whole frames is lost |
| Optimized Huffman tables | −8 % at most (968 → 888 KB per frame, per-strip tables) | about −0.7 ms | one table shared by all strips, so two passes and the libjpeg API instead of TurboJPEG | not yet: small win for a large change |
| Decoding strips as they arrive | none | about 0 with 16 strips, −0.6 ms with 64 | receiver rework; senders must cut more strips | no on its own: each strip already takes the whole 0.8 ms decode on its own core, so the last strip still costs 0.8 ms after it arrives |
| Sending each strip as it is coded, decoding it as it lands | none | 11.0 / 11.9 → **10.0 / 10.4 ms** (p50 / p95) | a capability in the Hello and a new message; about 45 strips at 1440p | **built**: see below |
| 2.5 GbE instead of gigabit | none | 11.0 → 5.6 ms p50 (6.4 p95) | the user's network | the biggest JPEG lever by far |

Strip streaming, 2026-12-09: the sender codes about four strips per
core (45 at 1440p, at most 64) and sends each as soon as it and the ones
before it are coded; the receiver decodes each strip into the frame as it
lands. Only receivers that list the capability get strips, so 1.1.x peers
are unchanged. Same bitrate, CPU and PSNR; game scene, 8 s runs:

| Scenario | Localhost | Gigabit (`--link 940`) | 2.5 GbE (`--link 2350`) |
|---|---|---|---|
| game-1080p60 | 1.3 / 1.6 → 1.2 / 1.5 ms | 7.0 / 7.4 → 6.4 / 6.6 ms | 3.6 / 4.0 → 3.0 / 3.3 ms |
| game-1440p60 | 1.9 / 2.6 → 1.7 / 2.6 ms | 11.0 / 11.9 → 10.0 / 10.4 ms | 5.5 / 6.6 → 4.5 / 4.9 ms |
| game-4k60 | 3.4 / 4.6 → 2.9 / 4.5 ms | over the link's capacity | 10.7 / 15.5 → 8.4 / 9.0 ms |

At quality 90 a 1440p game frame is about 1 MB, and on gigabit that alone
is 9 ms, so 10.0 ms is close to the floor; the 4 ms goal on gigabit rests
on the hardware road or on fewer bytes. On 2.5 GbE JPEG is within 1 ms of
it: 4.5 / 4.9 ms.

Hardware road, measured on 2026-12-09: no VideoToolbox option moves
Apple's encoder (6.7 ms H.264, 7.4 ms HEVC per 1440p frame), and OBS's
own VideoToolbox plugin cannot ask for its real-time or low-latency modes.
What moved p95 was keyframes: a 1440p keyframe takes 25–35 ms on gigabit.
With the new 2 s default, HEVC measures 9.2 / 10.6 ms p50 / p95 and H.264
9.0 / 16.5 ms over gigabit (from 9.5 / 12.7 and 9.4 / 25.5 ms at 1 s).
Apple's encoder cannot reach 4 ms. NVIDIA's (NVENC) is the open question:
`h264-nvenc-game-1440p60` and `hevc-nvenc-game-1440p60` are ready, with
steps for a Windows PC in HARNESS.md.

## OBS around Teleport RS

The harness times a frame from the sender's push to the receiver's
hand-off. OBS adds time on both sides of that, and `cargo xtask smoke`
measures it in real libobs on macOS (OpenGL, 1080p60): an engine sender
streams frames whose brightness counts them to a Teleport RS source on
OBS's output, and a raw video callback, the path the program sender's
output takes, sees each composited frame. Measured on 2026-12-09:

| Step | Buffered (default) | "Show frames as soon as they arrive" |
|---|---|---|
| Receiving OBS: hand-off → the render tick that shows the frame | 28-42 ms before; **12-19 ms** after the fix below | 0.4-9 ms, but 3-26 % of frames never shown |
| Sending OBS: render tick → raw output | 21-23 ms | same |

- **Receiving side, fixed.** OBS paces a buffered async source from the
  first frame it gets (`ready_async_frame` in libobs): that frame's
  lateness becomes every later frame's, for the whole connection. The first
  frames after connecting are late while the decoder starts and the clock
  settles, so the hold was 28-42 ms, different per connection. The source
  now hands OBS video only once a connection has streamed for 1 s, so OBS
  anchors on a settled frame. What remains is the first shown frame's phase
  against OBS's render tick (0-17 ms) and sometimes one more tick.
  Unbuffered is a few ms faster still but drops frames whenever two land
  between ticks, so buffered stays the default.
- **Sending side, open.** OBS hands a rendered frame to raw outputs (the
  program sender, NDI and recording alike) about 21 ms, 1.3 frames, after
  its render tick: it copies the frame off the GPU and maps the copy a tick
  later, so as not to stall rendering. Reading the frame back in a render
  callback and mapping it at once would save most of that, at the cost of
  stalling OBS's render thread for the copy each frame. Not tried yet.
- The engine's own share here is 7 ms rather than the harness's 1 ms: the
  smoke's sender runs in a debug build.
- **A sender that goes away and comes back** (measured 2026-12-10, two
  runs each): the smoke stops its sender for 0.3, 1.5 or 3 s and restarts
  it on the same port. Holding the last frame (the default) shows no black
  tick at all; "Show nothing" shows 150-187 black ticks, 2.5-3.1 s. The
  new connection's picture replaces the held one 1.2-1.7 s after the
  sender is back: up to 0.6 s to reconnect, retrying every 200 ms, then
  the 1 s settle. OBS's pacing after the reconnect is no worse than on a
  first connection, even after 0.3 s: push → tick p50 falls between 11
  and 40 ms per connection before and after alike, set by where the first
  frame lands against OBS's tick. A 400 ms settle instead of 1 s was
  tried and is worse: several connections anchored at 150-280 ms push →
  tick, so 1 s stays.
- **A path that goes silent** (measured 2026-12-10, `cargo xtask smoke
  --release`, two runs, on a machine busy with other work): the sender is
  reachable over a relay announced on every address and over a
  remembered loopback relay; the source streams over the first (the Mac's
  Wi-Fi address) and that relay stops passing anything both ways,
  closing nothing. The receiver moved to loopback 540 to 582 ms after
  the cut, and OBS's raw output showed no new frame for 1583 and 1617 ms:
  the move, then the new connection's 1 s settle before it picks its
  delay. The first frame pushed after the cut showed 1606 and 1635 ms
  after it. Before the cut the longest stretch without a new frame was
  17 to 33 ms.
- **A shorter settle after a failover** (measured the same way, same
  day). A connection that took over from a quiet one keeps the
  receiver's clock estimate and picks its delay from 10 frames from
  100 ms in, not after 1 s. Over five runs the picture was frozen 833 to
  917 ms, and the delay picked after the move was the one picked before
  it every time (25 ms four times, 20 ms once); in the 2 s after the
  first new frame, 112 to 121 of 121 ticks showed a new frame, as many
  as in the 2 s before the cut on the same run. The 100 ms matters: the
  first one or two frames of a connection arrive 18 to 42 ms after
  capture where the rest take 5 ms, and with every frame counted (three
  runs, frozen 700 to 750 ms) two of the three moves picked 20 ms more
  than before. On the path the receiver left, the 1 s settle measured
  1567 to 1617 ms in four runs.
- **Coming back to a better path** (measured the same way, same day).
  After the failover above the check revives the Wi-Fi relay and waits
  for the source to move back from the loopback one, which it does about
  11 s later (the better path is tried 10 s into the connection, then
  streams beside it for 1 s). In five runs no tick showed a frame older
  than one shown before it, and the delay picked before the move was
  kept. The longest stretch without a new frame from 0.5 s after the
  revival on was 17 to 33 ms (one 60 fps tick at most) in four runs, with
  119 or 120 of 120 ticks in the 2 s after the status said so showing a
  new frame; the fifth, a full smoke run on a loaded machine, had 50 ms
  and 113 of 120, where its 2 s before the cut had had 33 ms and 117.
  Push to tick after the move was within 1 ms of the 2 s before the cut
  on the same run (p50 13, 29, 25, 17 and 16 ms). The failover in these
  runs froze the picture 800 to 850 ms.
- **Audio-only connections beside a video one** (measured 2026-12-10,
  `cargo harness --sync 60s`, 1440p60 JPEG with audio, 2438 packets
  compared after the first 8 s): over a 940 Mbit/s link both receivers
  stamp each packet within 4 µs of each other and 5 µs of its capture
  time. Over 250 Mbit/s, too slow for the video, the video connection's
  pongs queued behind it and its own clock estimate drifted to 24.7 ms
  from the audio-only one's; with one estimate per sender, shared by both,
  it is 6 µs apart and 5 µs from the truth. In real libobs, 94 of 94
  packets on track 2 came back sample-exact through a Teleport RS Audio
  Track source (`cargo xtask smoke`).

### A fixed delay after capture

Measured 2026-12-10 with `cargo xtask smoke --release` (1080p60 JPEG over
localhost, M5 Pro), the code before and after on the same machine. The
smoke also sends 1/60 s of audio with each frame, at a level that counts
it, and a raw audio callback on track 1 hears when each frame's sound
plays in OBS's mix.

| Per connection, p50 | Before (OBS's buffering) | After (the source paces) |
|---|---|---|
| Delay the source picked | none; OBS took it from the first frame | 25 ms on 26 of 27 connections over three runs, once 30 ms |
| Push → the tick that shows the frame | 17.6 to 45.6 ms over 18 connections in two runs | 18 to 33 ms where the delay was 25 ms (the delay ± the frame grid) |
| Frames shown | 300 / 300 | 300 / 300 (294 before the tick choice was made sticky) |

- The picture can only change at a render tick, so it lands within half
  an interval (8.3 ms at 60 fps) of capture + the delay. Between two OBS
  instances the phase of their ticks drifts with their clocks, so every
  video source, a capture card's too, wanders within that half frame. The
  number a microphone offset needs is the delay itself, and that no
  longer changes per connection.
- A busy start costs that connection extra delay, never dropped or
  stuttering frames: a run while the machine was busy picked 30, 40 and
  75 ms on three of its connections.
- A frame due near the halfway point between ticks used to land on
  either tick with jitter, putting two frames on one tick and none on the
  next (6 of 300 never shown). It now takes the tick after its
  predecessor's when that is no earlier than its nearest tick and at most
  3 ms later.
- Cost: each frame is copied once more, into the pacer's queue (3 MB at
  1080p I420), outside any lock the pacer's thread waits on.

### Getting ready frames to OBS on time, 2026-12-12

The sender can deliver every frame and still have the picture stutter.
OBS uses the newest submitted picture at each render tick. A late
submission can miss its tick and get replaced before the next one.

Measured in OBS 33.0.3 on the same Mac, using a local instrumented
version of the smoke test's 1080p60 latency run. Start the sender at
0, 2, …, 16 ms after a render tick. For each of these nine connections,
warm up for 120 frames, then identify 300 distinct frames in OBS's raw
output. Record the scheduled handoff, the actual wake time and when OBS
finished taking the frame. All 27 connections picked a 25 ms delay.

| Build | Handoffs finished past the target tick | Distinct frames shown |
|---|---|---|
| 1.7.0 | 519 | 2,600 / 2,700 |
| New encoder and clock, original handoff | 530 | 2,615 / 2,700 |
| Same build with earlier handoff | 0 | 2,700 / 2,700 |

The pacer sometimes woke more than 7 ms late. OBS itself can also
run late, so some submissions past the scheduled tick still made it.
Every missing frame in this test was a late submission. The pacer now
hands a ready frame over up to 8 ms before the chosen tick, never more
than half a tick early. A frame decoded after that goes straight through.
The delay calculation still budgets 4 ms for handoff. This changes
neither the target tick nor audio timing, and adds no polling or spinning.
Immediate playback bypasses the pacer as before.

The standard smoke test loaded two successive builds of the extracted
universal plugin in OBS 33.0.3 on Apple Silicon. All six buffered runs
showed 300 of 300 frames. Immediate playback showed 252 and 220 of 300.
Both audio tracks returned 94 of 94 packets unchanged in the round-trip
checks. The failover test showed a new frame 863 and 797 ms after the
cut, respectively, and moved back to the preferred network when it
recovered.

With `smoke --drift`, the sender ran 500 ppm fast and then 500 ppm
slow for three minutes each. Ten-second medians from capture to OBS's
mix were 25 ms and 24–25 ms in the first build, 20 ms and 19–20 ms
in the second. Both ran a further 60 s with stalls of 60 and 150 ms.
The first build saw a 21.3 ms jump in sound timing at the shorter
stall. The second showed no jump to the nearest 0.1 ms. The
ten-second medians stayed at 25 and 20 ms respectively.

### Where the delay goes, and a shorter one

Measured 2026-12-10 as above, but with the smoke's own sender built for
release too (`cargo run --release -p xtask -- smoke --release`): `cargo
xtask` builds it for debugging, and its slower JPEG encoding had put
5 ms on every delay above. The smoke now pushes on one schedule stamped on
its grid, as OBS stamps frames; it used to restart the schedule after its
warm-up, so its audio timestamps jumped about 10 ms against the samples.
OBS plays a source's audio sample after sample and ignores timestamp
jumps under 70 ms, so the sound seemed to play 5 to 8 ms after its
timestamp (and once 27 ms): an error in the smoke, not in OBS.

A 1080p60 JPEG frame from capture on the sending PC to the receiving
PC's stream output:

| Step | ms | |
|---|---|---|
| Sending OBS: render tick → raw output | 21 | OBS maps the GPU copy one tick later, then the video thread hands it on |
| Engine: push → hand-off (localhost) | 2 to 4 | JPEG encode, send, decode |
| Delay headroom: half a tick, 4 ms lead, 2 ms margin, rounding to 5 ms | 14 to 18 | the delay is 20 ms |
| Receiving OBS: render tick → its stream | 21 | the same raw output path, for any source |

Changes, three runs each:

| Per connection | Before | After |
|---|---|---|
| Delay picked | 25 ms, 3 of 3 runs (release-built sender) | 20 ms on 28 of 30 connections; 15 ms twice, on the smaller 640×360 stream |
| Push → its sound in OBS's mix | the delay + 6 to 28 ms (mostly the smoke's error, above) | exactly the delay, p50 and p95 |
| Picture after its sound | -27 to 0 ms | -6 to +6 ms: the tick phase |
| Frames shown | 300 / 300 | 300, 300 and 299 / 300 |

- **The tick choice no longer costs delay.** Its 3 ms of stickiness let
  a frame take a tick up to half an interval plus 3 ms *before* it was
  due, so every delay carried 3 ms for it. It now only ever leans later,
  which keeps consecutive frames on consecutive ticks just as well.
- **Audio goes to OBS as it arrives**, stamped with the delay, instead of
  when due. OBS holds a source's audio until its timestamp anyway, and
  mixes 1024-sample windows the moment each ends (with no audio
  buffering, as here): audio not all there for a window by then makes
  OBS move the whole source a window (21.3 ms) later for good. Handed
  over when due, the pacer thread waking a little late could do that.
- **Not changed: "Show frames as soon as they arrive".** Its sound plays
  21.3 ms (one mixing window) after its timestamp, the picture 2 to
  11 ms, so the sound trails the picture: its audio reaches OBS 2 to 4 ms
  after its timestamp, too late for the window it starts in. Some
  connections instead play it at its timestamp, after OBS adds audio
  buffering (below).
- **The largest remaining step is the sending OBS** (21 ms, 16.7 of it
  the one-tick wait for the GPU copy): see the prototype below.

### Sound against picture when the PCs' clocks differ

Measured 2026-12-11 with `cargo run --release -p xtask -- smoke --release
--drift` (1080p60 JPEG over localhost, M5 Pro, OBS 32): 180 s per run.
Once the receiver maps the sender's clock onto its own, a sender whose
clock runs fast sends more than 48 000 samples per local second, each
packet stamped right, so the smoke's sender does exactly that. 500 ppm,
five times a typical quartz error, shows in minutes what 100 ppm does in
an hour.

| Sender clock | Push → picture, median per 10 s | Push → sound, median per 10 s | What OBS does |
|---|---|---|---|
| 500 ppm fast | 17 to 29 ms (the tick phase), no trend | 23, 28, 33 … 87 ms, then 23 again | jumps the sound 70 ms back at 141 s |
| 500 ppm slow | 14 to 26 ms, no trend | 17, 12, 7, 3, then 18 again | moves the sound 15 to 20 ms later each time it reaches its arrival, every 30 to 40 s; 471 of 10 794 frames' sound lost |

- **OBS plays a source's audio sample after sample** while its timestamps
  stay within 70 ms of that, so the sound follows the sender's sample
  count, not its timestamps, and slides against the picture by the clock
  error: 0.36 s an hour at 100 ppm, of which OBS lets 70 ms build up.
- **Fast sender:** the sound trails more and more, up to 70 ms behind the
  picture, then jumps back with a glitch: every 12 minutes at 100 ppm,
  every 23 at 50.
- **Slow sender:** the sound runs early until OBS waits on audio that has
  not arrived, then shifts the source later and drops what it skipped:
  every 3 minutes at 100 ppm.
- The picture does not drift: the source shows each frame at its own
  mapped timestamp plus the delay.

**A stall past the delay's headroom** (same smoke, a third run: sender
clock exact, the stream held 60 ms at 20 s and 150 ms at 40 s, every
frame held up pushed at once after, as a network or scheduling hiccup
would deliver it). OBS mixes 1024-sample windows; one it mixes before a
source's audio for all of it is there skips the source but moves its
place on, so the late samples and everything after them play a window
(21.3 ms) late, for good. Placing a packet whose time has passed makes OBS
add audio buffering instead: a delay on every source until it restarts.
An unrelated hiccup in one of the drift runs above did the first: push →
sound stepped from 20 to 42 ms at 88 s and stayed.

| Stall | Push → sound after it, before | OBS log, before |
|---|---|---|
| 60 ms | 63 ms for good (two windows late) | – |
| 150 ms | 20 ms by OBS's mix timestamps, but | "adding 128 milliseconds of audio buffering" for every source |

**Fixed** (`engine::audio_timeline`, measured 2026-12-11 the same way):
the source follows OBS's rules to know where each packet will play, from
a tap on OBS's mix that says how far it has mixed, and adds or removes a
few samples per packet so the next one plays at its timestamp. After a
stall that left OBS two windows or more behind it leaves packets out until
OBS places an on-time one at its timestamp, and never lets OBS place one
in the past.

| Run | Push → sound, median per 10 s | Heard | OBS log |
|---|---|---|---|
| 500 ppm fast, 180 s | 20 ms in all 18 windows, no jump | 10 742 / 10 805 | no audio buffering |
| 500 ppm slow, 180 s | 19 ms in 17 windows, 20 in one, no jump | 10 730 / 10 794 | no audio buffering |
| stalls of 60 and 150 ms, 60 s | 20 ms in all 6 windows | 3 523 / 3 600 (the frames held up in the stalls left out) | no audio buffering |
| exact clock, the round trips through OBS | – | 94 / 94 packets back unchanged, twice | – |

### Unbuffered sound that the smoke missed

Measured 2026-12-11 with `cargo run --release -p xtask -- smoke
--release` (1080p60 JPEG over localhost, OBS 33.0.3). The smoke's
"unbuffered" line heard 300, 299, 257, 6, 3 and 0 of 300 frames across
plain runs that day, and 0 in each of 14 older runs saved in `/tmp`; the
buffered runs always heard about 300. OBS was not silent. With "Show frames
as soon as they arrive", the first audio packet sometimes lands
behind OBS's mix, and OBS then adds 21 or 42 ms of audio buffering (every
0-heard log says so) and plays the sound exactly at its timestamp. OBS
mixes a source from the sample of its mix at or before the source's place
(`mix_audio` in libobs), so that sound starts up to one sample (21 µs)
*before* its push. The smoke credited a sound only to a push at or before
it. It matched each one to the push 40 levels earlier, 667 ms back, past its
600 ms limit, and so counted none of it. Without buffering the sound plays a
window late, which the smoke counted.

The smoke now credits a push from 1 ms before it.

| Run | Heard, counted from the push | Heard, from 1 ms before | Push → sound |
|---|---|---|---|
| first audio packet held 25 ms (debug hook), so OBS adds buffering | 0 / 300 | 300 / 300 | −0.004 ms |
| five plain runs after the change | – | 300 in all five | 21.3 ms (no buffering) |

That left the buffering itself. Whenever a packet lands behind the mix,
OBS adds it to every source in OBS until OBS restarts. libobs 33.0.3's
`audio_callback` adds buffering whenever a source that has audio ready
starts before the window it is about to mix (`calc_min_ts`, then
`add_audio_buffering`), and that window ends at about the time it is mixed,
less any buffering already added. Audio with no delay arrives after its own
timestamp, so a packet stamped there can land behind the mix. A real
sender's packets (1024 samples, stamped at their first sample, sent after
their last) always do.

So audio with no delay is now stamped a little after its timestamp: by how
late the connection's first packet is handed over, less how far behind the
time OBS mixes (from the tap on OBS's mix, the least over the last second
or two), plus 5 ms. That is 2 ms for OBS's own rule, 1 ms for its audio
thread waking late and 2 ms for jitter. The lead then moves only when two
one-second spans in a row want at least 1 ms more, or three want at least
3 ms less. The audio timeline now also gets OBS's progress, so a window
mixed past the audio is counted and taken out as in buffered mode. Before,
the sound played a window (21.3 ms) late, or on time with 21–42 ms of
buffering on all of OBS. Now it plays about 5 ms after it arrives, with
OBS left alone. In the smoke that is about 7 ms after its push; a real
sender's 1024-sample packets arrive a window after their timestamp, so
there it is about 27 ms plus the network.

| Five plain runs, 2026-12-11 | Run 1 | Run 2 | Run 3 | Run 4 | Run 5 |
|---|---|---|---|---|---|
| "adding … audio buffering" lines in OBS's log | 0 | 0 | 0 | 0 | 0 |
| Heard | 300 / 300 | 300 / 300 | 300 / 300 | 300 / 300 | 300 / 300 |
| Push → sound, p50 / p95 ms | 7.2 / 7.2 | 6.7 / 6.7 | 8.0 / 8.0 | 7.1 / 7.1 | 7.4 / 7.4 |
| Lead picked, then raised during warm-up (ms) | 5.3 → 7.7 | 5.6 → 7.3 | 1.0 → 8.5 | 4.0 → 7.6 | 4.2 → 7.9 |

The first pick is low because a connection's first packets arrive while
its clock estimate is still settling. The span rule raises it about 2 s in,
before the smoke measures. The audio round trips through OBS (a sender with
no picture, so also no delay) still come back sample-exact with timestamps
spaced as sent.

### Reading the frame back sooner (prototype)

OBS renders a frame at each tick, copies it off the GPU into a staging
surface, and maps that copy only at the next tick, so as never to wait
for the GPU; then its video thread hands it to raw outputs. The program
sender therefore gets each frame 21 ms after its tick at 60 fps.

`cargo xtask smoke` now tries the alternative in real libobs (macOS,
OpenGL, 1080p60, M5 Pro, a light scene), measured 2026-12-10 over two
runs of 300 frames each: a main rendered callback
(`obs_add_main_rendered_callback`) stages the main texture each tick into
one of three surfaces, and a thread of its own enters the graphics
context, maps the surface, copies the frame out and leaves, either at
once or 5 ms after staging. Each frame read back is checked against OBS's
raw output of the same tick.

| Per frame, p50 / p95 (max) ms | Mapped at once | Mapped 5 ms later |
|---|---|---|
| Tick → in memory, against OBS's raw output | **4.2-4.5 / 6.2-6.6** vs 20.6-21.0 | **8.4-8.5 / 9.6-10.3** vs 20.8-20.9 |
| Same frame as OBS's raw output of that tick | 318 of 318, 318 of 318 | 318 of 318, 319 of 319 |
| Tick → staged (OBS's own render, both paths) | 3.0-3.1 / 4.1-4.2 | same |
| Our thread waiting for the graphics context | 1.1-1.2 / 2.0-2.4 (6.8) | 0.0 / 0.0 (0.2) |
| Map | 0.0 / 0.1 (1.0) | 0.1 / 0.1-0.8 (4.6) |
| Graphics context held (map, 8 MB copy, unmap) | 0.3 / 0.3 (1.2) | 0.3 / 0.3-1.0 (4.8) |
| Staging, inside OBS's render | 0.3 / 0.3 (0.64) | 0.3 / 0.3 (0.45) |
| OBS's average render time (1.8-2.0 ms without) | 2.0-2.2 ms | 1.9 ms |
| Lagged frames | 0 | 0 |

- **It saves 12-16 ms** of the sending side's 21: the frame is in memory
  4-9 ms after its tick, depending on when it is mapped.
- **The frame comes back as the canvas renders it**: 8-bit BGRA at the
  base (canvas) resolution, not OBS's output format and scaled size (OBS
  makes the canvas BGRA for every 8-bit output format, and 16-bit float
  for 10-bit and HDR ones). JPEG encodes it directly, at 1.0 ms p50 for
  1080p against 0.55 ms from I420 (turbojpeg, this machine), so that part
  costs 0.5 ms.
- **The risk is holding OBS's graphics context.** While our thread holds
  it, OBS's render cannot start; here that was 0.3 ms per frame, once
  4.8 ms, and never cost a frame. On a gaming PC the GPU is busy with the
  game, so the copy may not be done when mapped, and the map then waits
  with the context held. Mapping later in the tick makes that less likely
  but gives back some of the saving. Not yet measured: Windows (Direct3D
  11), where most gaming PCs are, Metal, a GPU under a game's load, and
  OBS's own preview rendering in the same loop.

### Faster Frame Capture (experimental setting)

The readback above is now a setting of the program sender: Tools →
Teleport RS, Show Advanced, "Faster Frame Capture (experimental)", JPEG
only, off by default. While a receiver takes video it reads the canvas
back instead of starting OBS's raw output (`obs::MainReadback`):

- A main rendered callback stages the canvas once per tick, only while
  the main canvas is the render target (OBS calls it for every canvas's
  mix), into one of three stage surfaces; a tick with all three still
  being read is skipped and counted.
- A thread of its own maps the surface "Read Back After" (2 ms by
  default) after staging, copies the frame out under the graphics context,
  leaves it, and pushes the copy stamped with its tick, as OBS stamps a
  raw output's frame.
- Before staging, the callback scales the canvas to the output size when
  the output is scaled, with OBS's scale filter, and converts it to NV12
  with OBS's own `format_conversion.effect`, the passes and parameters
  libobs uses for its raw output. So the frames are what OBS's raw NV12
  output would carry for the same tick, stamped with OBS's output colour
  (see "NV12 from the GPU" below). If that effect cannot be loaded, the
  canvas is read back as BGRX instead, coded as YCbCr 4:2:0 with JFIF's
  matrix (BT.601, full range), which works only unscaled.
- It falls back to the raw output, logging why, when the canvas is not
  8-bit. If the canvas or output size changes while it runs (OBS allows a
  video reset, as no output is active), it reads back the new size.
- Once a minute, and when it stops, it logs one line: frames read back,
  tick → frame in memory, waiting for and holding the graphics context,
  the time it adds to OBS's render, skipped ticks, failed maps, and OBS's
  own average render time and lagged frames over the same minute.

`cargo xtask smoke` sends the program through each path to a receiver on
127.0.0.1 (macOS, OpenGL, 1080p60, M5 Pro, an empty canvas), 2026-12-10,
seven runs:

| Per frame, p50 / p95 | OBS's raw output | Faster Frame Capture |
|---|---|---|
| Tick → decoded at the receiver | 20.9-21.9 / 22.9-24.6 ms | **6.2-7.8 / 8.2-8.9 ms** |
| Sooner, p50 | | 13.7-15.1 ms |
| Tick → frame in memory (logged) | | 5.9 / 7.0 ms |
| Graphics context held | | 0.3 / 0.4 ms (max 1.2) |
| Lagged frames | 0 | 0 |

So a receiver of an OBS sender sees frames about 14 ms sooner, and picks
its fixed delay lower by about as much (in 5 ms steps). Still to measure:
Windows (Direct3D 11) on a gaming PC under a game's load, where mapping
2 ms after staging may find the GPU still busy. The log line shows it:
"graphics held" well above 1 ms, or lagged frames that come and go with
the setting, mean the read waits for the GPU while OBS cannot render;
raising Read Back After trades some of the gain for that.

**One copy per frame** (2026-12-10). The read-back thread copied the
mapped frame into a buffer of its own, and the sender then copied that
into a frame of its pool before encoding. It now copies the mapped frame
straight into a frame from the sender's pool (`obs::ReadbackSink`,
`Sender::push_owned_video`), which the sender takes by swapping it for a
spare. The copy left under the graphics context is the same one as
before. What the second copy cost, timed alone (`OwnedFrame::copy_from`
of BGRX, one frame every 16 ms into a pool of four, M5 Pro, p50 / p95):

| Canvas | Copy saved per frame |
|---|---|
| 1920×1080 (8.3 MB) | 0.22 / 0.40 ms |
| 2560×1440 (14.7 MB) | 0.39 / 0.61 ms |
| 3840×2160 (33.2 MB) | 0.86 / 1.26 ms |

That much comes off push → encode for each frame, and off the sender's
CPU. The smoke's tick → decoded spread (6.2-7.8 ms p50 over seven runs)
is wider than the 1080p saving, so one run cannot show it: after the
change it measured 6.7 / 7.5 ms p50 / p95 (8.2-8.9 ms p95 before), the
graphics context held 0.2 / 0.3 ms (max 1.3), 0 lagged frames.

**NV12 from the GPU** (2026-12-11). The readback read the canvas back as
BGRA, 8.3 MB a frame at 1080p, and the JPEG encoder converted it to
YCbCr on the CPU; it also could not work with a scaled output. Now the
rendered callback scales and converts the canvas on the GPU as libobs
does for its raw output (`render_output_texture` and
`render_convert_texture` in `obs-video.c`): OBS's scale effect for its
scale filter into a texture of the output size, then the `NV12_Y` and
`NV12_UV` techniques of OBS's `format_conversion.effect`, loaded once,
with the colour vectors libobs derives from the output's colour space and
range (`set_video_matrix` in `obs.c`). It stages an R8 and an R8G8
texture, 3.1 MB at 1080p, and restores OBS's render target, viewport,
projection, blend and sRGB state after.

- **The same pixels as OBS's raw output.** `cargo xtask smoke` puts a
  still test picture (ramps, edges, fine checks, chroma that changes in
  both directions) on the program and sends it as JPEG at quality 100,
  through OBS's raw NV12 output and then with Faster Frame Capture, at
  1920×1080 unscaled and scaled to 1280×720 with bicubic, bilinear,
  Lanczos and area, and to 640×360 (OBS's bilinear low-resolution
  effect). Each pair decodes to identical frames.
- **Encode, the sender's CPU** (`Encoder::encode_parts` at quality 90, a
  noisy gradient, strips as the sender codes them, M5 Pro under other
  load, three rounds): 600 encodes took 2.85-2.88 s of CPU from BGRX and
  2.34-2.43 s from NV12 at 1080p, 11.3-11.5 s and 9.2-9.7 s at 4K: about
  0.8 ms of CPU per frame at 1080p and 3 ms at 4K, 5 % and 19 % of a core
  at 60 fps. Wall time per frame, interleaved: 1080p 1.87-1.96 → 1.62-1.70
  ms p50, 1440p 2.8-3.4 → 2.4-2.8 ms, 4K 4.5-4.7 → 4.0-4.1 ms. Strips
  code in parallel, so the wall time gains less than the CPU.
- **Before and after in OBS** (`cargo xtask smoke`, the BGRX readback
  at 833bc77 against NV12, three interleaved rounds of 600 frames each,
  macOS, OpenGL, M5 Pro with other work running at load 5-9, an empty
  canvas set to 1080p60 and to 4K60, output unscaled). Each cell lists
  the three rounds:

  | Faster Frame Capture, per frame | 1080p BGRX | 1080p NV12 | 4K BGRX | 4K NV12 |
  |---|---|---|---|---|
  | Tick → decoded at the receiver, p50 ms | 4.9, 6.6, 6.7 | 7.2, 6.7, 6.5 | 9.6, 8.0, 9.6 | **7.2, 7.5, 4.9** |
  | Same, p95 ms | 7.6, 8.6, 8.4 | 8.4, 8.4, 8.3 | 12.4, 11.6, 12.7 | **10.7, 11.4, 8.2** |
  | Sender's encode, mean ms | 0.94, 1.25, 0.68 | 0.58, 0.96, 0.63 | 3.27, 2.71, 3.46 | 0.80, 3.09, 0.80 |
  | Process CPU per frame, ms | 6.2, 7.6, 6.9 | 7.0, 6.8, 5.7 | 23.6, 19.7, 23.1 | **14.0, 17.3, 12.7** |
  | Graphics context held, p50 ms | 0.2, 0.3, 0.3 | 0.2, 0.2, 0.1 | 0.9, 0.7, 0.8 | **0.3, 0.4, 0.3** |
  | Callback in OBS's render, p50 / p95 ms | 0.2 / 0.3-0.4 | 0.3-0.5 / 0.5-0.6 | 0.2 / 0.3 | 0.2-0.4 / 0.4-0.6 |
  | OBS's average render, ms | 0.34, 0.32, 0.19 | 0.41, 0.56, 0.39 | 0.33, 0.30, 0.28 | 0.35, 0.52, 0.31 |
  | Lagged frames | 0 | 0 | 0 | 0 |

  At 4K the frame reaches the receiver about 2 ms sooner at p50, and the
  process (OBS, the sender and the receiver together) uses 6-7 ms less
  CPU per frame: the readback copies 12 MB instead of 33 MB, holding the
  graphics context a third as long, and the encoder no longer converts
  colours. At 1080p the differences sit inside the spread of the runs,
  except that the callback now adds 0.1-0.3 ms to OBS's render (staging
  alone took 0.2 ms; OBS's own average rose by about as much), right at
  the 0.2 ms set as this change's limit. The callback's time is the CPU's,
  issuing the passes; the GPU runs them afterwards. The encode mean is
  the sender's running average when each run ended, which varies more
  than the change on this busy machine; an empty canvas also makes the
  entropy coding unusually cheap, so a real scene encodes slower in both.
  Scaled to 1280×720 from 1080p (the earlier runs above): the callback
  0.3-0.4 / 0.6-1.0 ms, the context held 0.1-0.2 / 0.9-2.1 ms.
- Still to measure: Windows (Direct3D 11) on a gaming PC under a game's
  load, where the conversion passes and two maps instead of one may wait
  on the GPU differently, and OBS's Metal renderer on macOS.

## Log

Load 1 (one core kept busy) unless stated.

| Step | 1080p60 p95 | 4K60 p95 | 1080p60 Mbit/s | 1080p60 CPU | Notes |
|---|---|---|---|---|---|
| 1.0.0 | 8.0 ms | 28.6 ms | 135 | 2.0 % | Each frame encoded and decoded whole on one core (4K60: the new code with strips off; 1.0.0 had no 4K60 scenario) |
| Strips | 2.4 ms | 7.0 ms | 135 | 2.5 % | 8 strips per frame, coded at once, stitched with restart markers; quality identical |
| Faster cuts, 16 strips | 1.7 ms | 5.4 ms | 135 | 2.5 % | The receiver finds restart markers with a vectorised search and copies strips on their own threads; up to 16 strips |

Game scene (`game-1080p60` runs the defaults: paired until the Open default, then unencrypted):

| Step | game-1080p60 p95 | game-4k60 p95 | game-1080p60 Mbit/s | game-1080p60 CPU | Notes |
|---|---|---|---|---|---|
| Game scene added | 2.8 ms | 5.2 ms | 166 | 3.7 % | Strips as above; about 335 KB per 1080p frame, more than the card's 280 KB |
| ring for Noise | 2.5 ms | 5.1 ms | 161 | 3.6 % | `snow`'s ring backend: same cipher and wire format; `jpeg-1080p60-paired` 2.8 → 2.2 ms |
| Open default, fewer hand-offs | 1.9 ms | 5.2 ms | 161 | 3.2 % | Open is the default now, so the scenario no longer encrypts. One encode thread sends each frame itself; one decode thread presents each itself (no orderer, no presenter). `jpeg-1080p60` 1.7 → 1.6 ms; `slow-receiver` p50 48 → 37 ms |
| NV12 luma read in place | 1.5 ms | 3.7 ms | 317 | 3.4 % | 2026-12-09, against 1.2.0 (1.7 / 3.8 ms), median of three interleaved runs; Mbit/s is the true rate (see ¹). NV12's luma goes to the encoder without a copy: game-1440p60 encode 0.88 → 0.72 ms, p95 2.3 → 2.1 ms, over gigabit 10.6 → 10.4 ms. game-4k60 is I420, which the change does not touch, so its 0.1 ms is the noise |
| Re-measured | 1.5 ms | 3.3 ms | 322 | 3.4 % | 2026-12-10 at d26ff83, game-4k60 and game-1440p60 over three runs: game-4k60 p95 3.3–3.4 ms (not traced to one change), game-1440p60 p95 2.0–2.4 ms. Over `--link 940`: game-1440p60 10.0 / 10.2 ms, hevc-game-1440p60 9.1 / 10.2 ms. Over `--link 2500`: game-1080p60 2.9 / 3.1, game-1440p60 4.3 / 4.6, game-4k60 7.7 / 8.2 ms. All 18 cores busy (`--load 16` plus other apps): game-1080p60 p95 8.9–11.1 ms, nothing lost |
| 4:2:0 JPEG tables | 1.22 ms | 2.88 ms | 307 | 3.1 % | 2026-12-12, median of three interleaved runs against `b3da5c3` (1.26 / 2.99 ms, 321 Mbit/s, 3.2 %). Bitrates averaged over 480 frames. On the 940 Mbit/s relay, game-1440p60 at quality 95 improved from 39.8 to 41.0 dB at 752 Mbit/s. |

JPEG quality on the game scene, load 1, original tables:

| Quality | 1080p60 p95 | 1080p60 Mbit/s | 1080p60 PSNR | 4K60 p95 | 4K60 Mbit/s |
|---|---|---|---|---|---|
| 80 | 2.2 ms | 105 | 32.7 dB | 4.0 ms | 306 |
| 85 | 2.4 ms | 125 | 33.9 dB | 4.3 ms | 365 |
| 90 (default) | 2.8 ms | 166 | 35.7 dB | 5.2 ms | 480 |
| 95 | 3.3 ms | 236 | 39.4 dB | 6.5 ms | 751 |

The default stays 90: 85 saves 25 % of the bits but only 0.4 ms, and 1080p60
at 90 fits a wired gigabit link with room to spare. 4K60 at 90 needs most of
one; above 90 the bits grow fastest, which is what the sender's warning says.

## Findings

- **Idle cores.** On an idle Mac, the cores slow down between frames. A
  frame cut into strips then wakes eight slow cores: each strip takes about
  twice as long, and CPU % roughly doubles for the same work. One busy core
  (as OBS's rendering provides) removes most of it. Measured with
  `--load 0`: strips give 1080p60 p95 5.0 ms at 4.4 % CPU, against 6.4 ms at
  1.9 % whole. Raising thread QoS did not help.
- **rayon** was tried first for the strips. It wakes helper threads one at
  a time and spins idle ones, so some frames ran on only five or six threads.
  `media::crew` wakes one thread per strip at once and blocks idle ones.
- **Where 1080p time goes** (after strips): encode about 0.7 ms, decode
  about 1.1 ms, queues and the network about 0.3 ms.
- **Decode cost follows compressed bytes.** Each strip spends nearly all its
  time in libjpeg-turbo's entropy decoder (4K: about 2 ms per 280 KB strip
  on one core). Finding the cuts took 0.7 ms at 4K with a byte loop; with
  `memchr` it is negligible.
- **Arithmetic coding** (libjpeg-turbo decodes it, so it would stay
  compatible) cuts 1080p60 from 135 to 87 Mbit/s at the same PSNR, −36 %.
  But it costs 7× the CPU (18 % of the machine at 1080p60) and p95 rises to 7.7 ms; at
  4K60 it cannot keep up. Not worth it for a LAN link.
- **Encryption** (paired mode, ChaCha20-Poly1305 via `snow`) runs at about
  0.9 GB/s on one core: 0.3 ms to encrypt a 1080p frame and 0.3 ms to
  decrypt it, one after the other. That is most of the gap between
  `jpeg-1080p60` and `jpeg-1080p60-paired`.
- **Games and motion.** JPEG codes every frame alone, so motion costs
  nothing; detail does (foliage, grain, particles, HUD text). The game scene
  pans 22 px per frame, off the 8-pixel block grid, so no two frames
  match, and is busier than the card. H.264/HEVC are where motion costs
  bits; their defaults (no B-frames, zero-latency tune, constant bitrate)
  already suit games. At the time the harness could not measure them; it
  now stands in FFmpeg's encoders (see the 1440p section).
- **A game that uses every core.** With all 18 cores kept busy
  (`--load 16` to `--load 24`), nothing was lost, and strips still halve
  the median against whole-frame coding (game scene p50 4.7 vs 13.0 ms).
  But p95 swings between 15 and 35 ms either way: encode and decode stay
  near 2 ms each, and the rest is threads waiting to be scheduled between
  hand-offs. Raising thread QoS made no consistent difference. Removing the
  orderer and presenter threads brought p95 under full load to 9.5–14.6 ms
  over three runs, from 11–23 ms.
- **Buffered output.** The receiver hands OBS frames with their capture
  time, and OBS shows them at that time (the low-latency switch turns this
  off). For a gaming PC sending to a streaming PC, that keeps fast pans
  smooth and audio in sync, which matters more than a few milliseconds
  when viewers are seconds behind. Default stays buffered.
- **Small machines and bursts.** On CI's 3-vCPU macOS runners the sender
  dropped 18 % of 1080p60 frames with room for two frames (one encoding,
  one waiting). After the VM pauses a thread, frames arrive back to back,
  as OBS delivers them after its video thread stalls. Room for four cut
  drops to about 2 % (3 % for three); latency on this Mac did not change.
  Turning strips off there was worst (40 % dropped), and one helper thread
  instead of two was no better than two. The runners also slow down over
  a job: the same run at the end dropped twice as many frames.
- **Strip count.** On 12 performance cores, 12 and 16 strips beat 8 at the
  same CPU (1080p60 p95 2.2 → 1.8 ms, 4K60 6.5 → 5.2 ms); 16 is no worse
  than 12.
- **NV12 chroma, split per strip** (2026-12-10). libjpeg-turbo takes Cb
  and Cr as separate planes, so NV12's interleaved chroma was split for
  the whole frame on one thread before any strip started. Each strip's
  thread now splits only its own rows, into a small buffer of its own.
  The JPEG is byte for byte the same. Timed alone (`Encoder::encode_parts`
  back to back, three interleaved runs, M5 Pro, p50 before → after):
  first part out 0.18-0.19 → 0.16-0.17 ms at 1080p, 0.26 → 0.21 ms at
  1440p, 0.57-0.60 → 0.43-0.50 ms at 4K; whole frame 0.46-0.48 →
  0.44-0.45, 0.73-0.76 → 0.68-0.72 and 1.58-1.61 → 1.46-1.55 ms. In
  `cargo harness` (game-1080p60 and game-1440p60, three interleaved runs)
  that is inside the run-to-run spread: p95 1.8-2.0 → 1.6-1.7 ms and
  2.2-2.3 → 2.3 ms. game-4k60 is I420 and does not take this path.
- **Copies and allocations per message** (2026-12-10). Media bytes are
  now copied once each way: the receiver reads a message's fixed fields
  onto the stack and its data straight into its own buffer, through an
  8 KiB read buffer above the socket's liveness watch, instead of
  reading the whole payload and moving it down by its prefix; the sender
  encodes each strip, packet and audio packet into one buffer sized up
  front from borrowed data. Noise framing reuses its buffers on both
  sides, and the strip encoder and decoder no longer allocate per frame.
  Against main, three interleaved rounds (load 1, but the machine also
  carried other work, load average 6-8): latency, encode and CPU stay
  within the spread on game-1080p60, game-1440p60, game-4k60 and
  jpeg-1080p60-paired. Decode at 1440p fell from 0.44-0.49 to
  0.37-0.38 ms in all three rounds. Waking the strip coder's caller only
  for the strip it waits for, and having it stop helping once helpers
  cover the rest, made middle strips leave about 0.02 ms sooner but the
  last strip no sooner, so the crew is unchanged.
- **`TCP_NOTSENT_LOWAT`** (2026-12-10): not worth setting. The idea was
  that a sender's queue of its own drops frames and paces audio only if
  the kernel is not holding megabytes behind it. Measured over
  `--link 940` with the option off, 32 KiB and 128 KiB, and with the
  relay's receive buffer as loopback grows it or capped at 64 KiB, two
  rounds: game-1440p60 10.0 / 10.2-11.0 ms everywhere; game-4k60, which
  needs more than the link, 144-149 / 252-261 ms everywhere (one outlier
  run at 202 / 314); `--rate` the same within one run's noise. On macOS
  the option only changes when `poll` calls the socket writable; a write
  still takes as much as before (a loopback probe: 272 KiB unset, 335 KiB
  at 32 KiB). And the kernel held little: about 300 KiB before the
  receiver's window filled, 2.5 ms at 940 Mbit/s. The 250 ms at 4K builds
  in the sender's own queue, which is first in, first out: audio waits
  as long as video (p95 244 ms). Linux, where the option does hold back
  a blocking write, and a real network's larger send buffers are not
  measured.
- **Audio ahead of queued video** (2026-12-11). The sender's queue now
  takes an audio packet after the control messages and audio already in
  it, ahead of the video behind them, but never between one frame's parts
  (`Queue::audio_slot`). game-4k60 over `--link 940`, four interleaved
  rounds of 8 s: audio latency p50 133-135 → 20-25 ms, p95 242-245 →
  28-33 ms (largest 36 ms), every packet sample-exact and in order;
  video unchanged at p50 144-147 / p95 252-255 ms, 58.2 fps, 0 missing.
  What audio still waits for is about one frame on the wire: the rest
  of the frame being written (a 4K frame here is about 2 MB, 17 ms at
  940 Mbit/s) and the socket buffers. Unchanged within one run's noise:
  `--rate` (fixed quality dropped 167 frames in the step against 193
  before, p50 328 / 313 ms; adapting dropped none, step p95 33 / 28 ms),
  `--sync 60s --link 250` (receivers 4 µs apart at most, 6 µs from
  capture, 1748 frames shown against 1756), and game-1080p60 and
  game-1440p60 on localhost (p95 1.5-1.6 and 1.9-2.1 ms either way, two
  rounds). Why it is safe and worth it:
  - Receivers stamp audio with the connection's fixed delay and hand it
    to OBS as it arrives, independently of video (see "A fixed delay
    after capture"), so audio that arrives early simply waits in OBS.
    Audio that arrives after its mixing window is what costs: OBS moves
    the source's sound later for good. Behind a backlog it now arrives
    in time, and the picture, late while the link is short, comes back
    to the delay when the backlog drains.
  - The drop policy is unchanged: video is still limited by its own
    timestamps' span (500 ms) and every message counts toward the 2,000
    cap, wherever it sits; audio is still never dropped below the cap.
    The governor's signals (queued video span, drops, reports of video
    transit) do not read audio.
  - Frames in parts stay contiguous on the wire, so the receiver's
    packet-train link estimate still times only a frame's bytes. A part
    of another kind between two parts was already possible (audio pushed
    while a frame's later strips were still coding) and receivers ignore
    it.
  - Audio-only receivers queue no video, so nothing moves for them.
  - Pongs still go first, ahead of audio.
  The harness's `--rate` and `--sync` reports do not record audio
  latency, so the gain there is not measured; game-4k60 still fails its
  250 ms video p95 check, as before, since 4K60 at quality 90 needs more
  than the link.
- **Hardware encoders at 1440p over gigabit** (`--link 940`, game scene,
  VideoToolbox through FFmpeg on an M5 Pro). Apple's encoder takes 6.7 ms
  (H.264) and 7.4 ms (HEVC) per 1440p frame, and no option moves it:
  real-time on or off, one reference frame, power efficiency, profile,
  CAVLC and slice size all land within 0.2 ms. OBS's own VideoToolbox
  plugin always turns Apple's real-time flag off and never asks for its
  low-latency rate control, so the plugin cannot change either. What does
  move latency is keyframe size on the wire: a 1440p keyframe takes 25 to
  35 ms on gigabit, so keyframes every second put H.264's p95 at 26.5 ms.
  Every 4 s: 12.0 ms (10 s: 11.4 ms), with PSNR up 4 dB at the same cap;
  HEVC 13.1 → 10.2 ms. 4 s is not the default: at 100 Mbps CBR a 4 s group
  of pictures (about 50 MB) overflows the sender's 32 MB cache for late
  joiners and recovery, who would then wait up to 4 s for a picture.
  Lowering the bitrate or forcing a keyframe on a receiver's request would
  make a longer interval safe. Every 2 s fits the cache (25 MB at 100 Mbps)
  and measures HEVC 9.2 / 10.6 ms and H.264 9.0 / 16.5 ms p50 / p95, PSNR
  41.7 / 42.8 dB; since 2026-12-09 that is the default of a Keyframe
  Interval setting (1, 2 or 4 s). The plugin's settings for the other vendors
  already pick their lowest-latency modes (checked against OBS's source):
  NVENC p2 with `ull` tune, no lookahead, multipass or B-frames; AMF speed
  preset with `usage=ultralowlatency`; QSV ultra-low latency at TU7.

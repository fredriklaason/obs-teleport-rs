# Performance log

The goal and the measured steps toward it. Every number is from `cargo
harness` on one machine (Apple M-series, 18 cores, macOS), `--seconds 8`,
with the load stated. Latency is from `push_video` to the receiver handing
the frame on, p95. CPU is both ends together in % of the whole machine
(all 18 cores), as Task Manager shows it. Add a row for each change that moves a number, and keep
the old rows.

## Goal

Deliberately out of reach, to show where the limits are:

| Target | Start | Goal |
|---|---|---|
| 1080p60 latency p95 | 8.0 ms | ≤ 1 ms |
| 4K60 latency p95 | 28.6 ms | ≤ 3 ms |
| Bits at equal or better quality | 135 Mbit/s at 35.9 dB (1080p60)¹ | −25 % |
| 10 minutes of 1080p60 | not measured | 0 lost, 0 reordered |

¹ Every Mbit/s figure in this file before the 1440p section was read half a
second after the stream ended, while the bitrate covers the last second, so
it is about half the true rate (135 is really about 265). Ratios between
them hold. Fixed in the harness on 2026-12-09.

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

JPEG quality on the game scene, load 1:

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

# Plan: audio buses and return audio

**Status (2026-12-10): built.** Phase 2 differs from the plan: OBS 33
replaced the monitoring type with monitoring on/off, and only unticked
tracks keep a source out of the output there, so "Play Only on This PC"
turns monitoring on and unticks the source's tracks (restoring them when
unticked) rather than setting Monitor Only; the loop warning flags a source
only when its sender's address also receives this OBS's audio, so a third
PC's camera with audio is not flagged. Phases 0 and 1 changed from the
plan below too: the
source is called "Teleport RS Audio Track", since a filter is already
called "Teleport RS (Audio)"; `Subscribe` goes right before the first
`Ping`, not after it, so the sender registers the connection already
knowing it, and is sent only when the receiver wants less than everything;
`AudioWanted` has `Only(track)` (that track or nothing) for the audio-track
source beside `Track(track)` (falls back to the lowest), so a missing
track cannot double the main source's audio; the video source still
receives every track unless set to None. The sync measurement failed as
first built (24.7 ms over a saturated 250 Mbit/s link), so the plan's
remedy went in: one clock estimate per sender id, shared by its receivers
(docs/PERFORMANCE.md).

Goal: on the streaming PC, each of the gaming PC's audio tracks (game,
voice chat, music, mic) gets its own OBS mixer fader, in sync with the
video, without opening a second video stream. And alerts on the streaming
PC can play in the gaming PC's headset without a cable or a hardware
mixer.

## What exists today

- The program sender taps the ticked mixes (tracks 1–6) with
  `obs_add_raw_audio_callback` and sends each as its own `Audio` message
  (`crates/plugin/src/program.rs:174`, `crates/engine/src/sender.rs:335`).
  `StreamInfo.audio_tracks` lists them up front.
- A receiver plays one track (`playing_track`,
  `crates/engine/src/receiver.rs:79`) and drops the others at
  `crates/engine/src/receiver.rs:834`. An OBS source has one audio output,
  so one source can only ever be one fader.
- Per-source stems already work: the "Teleport RS (Audio)" filter sends
  one source's audio as its own audio-only stream, and a Teleport RS
  source on the other PC plays it. Each stem is its own connection and
  costs about 3 Mbit/s (48 kHz stereo f32), no video.
- Return audio already works the same way in reverse: a Teleport RS
  (Audio) filter on the streaming PC's alert source, a Teleport RS source
  on the gaming PC with OBS's Audio Monitoring set to "Monitor Only (mute
  output)".

Correction to the proposal: the stems are not missing, they are
undiscovered, and what is missing is mixes (tracks) as separate faders
without a second video stream. A track-tap source that shares the main
source's connection inside the plugin would couple the lifetimes of two
OBS sources (one deleted, renamed or loaded before the other), against
docs/DESIGN.md §9.3. An audio-only connection gets the same result with
none of that, for about 3 Mbit/s a track.

## Phase 0: document what works (no code)

README, new section "Separate audio on the streaming PC":

- Per source: Teleport RS (Audio) filter on Discord, music, mic.
- Per track: until phase 1, a second Teleport RS source with another Audio
  Track works but pulls the video twice; say so.
- Return audio: the filter on the alert source, Monitor Only on the
  gaming PC. Warn about the loop: if the returned audio reaches a track
  the gaming PC sends, the stream hears itself. Monitor Only prevents it.

## Phase 1: "Teleport RS Audio" source, audio-only connections

### Protocol

- Sender capability `Subscribe` (codec id 5) in its Hello, after the
  stream codec.
- New R→S control message `Subscribe { video: bool, tracks: u8 }`
  (type 11), sent once after the first Ping, before media matters. Sent
  only to senders that list the capability. A receiver that never sends
  it gets what it gets today: video and every track.
- An audio-only receiver lists every codec id this build knows in its
  Hello, decodable or not, so the sender's codec check
  (`hello.codecs.contains(..)` in `serve`) admits it even without FFmpeg.

### Sender (`crates/engine/src/sender.rs`)

- `Conn` gets `video: AtomicBool` (default true) and `tracks: AtomicU8`
  (default all), set when `Subscribe` arrives in the read loop
  (`Ok(Some(_)) => continue` at line 790 becomes a match arm).
- Video items (`broadcast`, `send_part`, `send_gop`) skip conns with
  `video == false`; audio items skip conns without the track's bit.
  `push_audio` encodes once and fans out with `broadcast_to`.
- `audience()` and the frame gate in `push_video` count only video conns,
  so an audio-only receiver does not start the JPEG encoder.
- `on_receivers(count)` becomes `on_receivers(video, audio)`. The program
  route (`crates/plugin/src/program.rs`) starts its video output only for
  video receivers and its audio taps for any receiver. Today the taps
  start inside the output's `start`; move them so they can run with the
  output stopped.

### Receiver

- `ReceiverConfig.audio_track: u8` becomes `audio: AudioWanted` =
  `None | Track(u8)`, plus `video: bool`.
- The engine sends `Subscribe` when the sender offers it. Against an older
  sender it discards video before decoding (never allocate or decode for
  an audio-only receiver) and the status line says "update the sender to
  save bandwidth".
- New source type "Teleport RS Audio" (`OBS_SOURCE_AUDIO` only): Stream
  picker and one Track. Same `engine::Receiver` with `video: false`. Its
  mixer fader is the track's.
- The main "Teleport RS" source's Audio Track gains "None (video only)",
  so a user who splits every track into audio sources has no duplicate.
- Discovery list labels: senders whose `StreamInfo` lists several tracks
  could show "4 audio tracks" in the Audio source's picker. Optional.

### Sync

Each connection has its own clock estimate
(`crates/engine/src/receiver.rs` `ClockEstimator`). Two connections to one
sender over the same LAN should map a timestamp within a fraction of a
millisecond of each other once both windows have filled (8 s). Measure,
don't assume: harness scenario with one video receiver and one audio-only
receiver of the same sender, comparing the local timestamp each assigns to
the same audio packet (the harness audio already carries sample-exact
markers, `crates/harness/src/audio.rs`). Pass: under 1 ms (48 samples)
after the first 8 s. If it fails, share one estimator per sender id inside
the plugin process before adding anything else.

### Steps

1. proto: message, capability id, fixture, frame.rs layout doc, tests for
   unknown-to-older-peer skip.
2. engine sender: per-conn subscription, fan-out filters, split receiver
   counts; loopback tests: an audio-only receiver gets no video bytes and
   does not start the encoder; a video receiver beside it is unchanged.
3. engine receiver: `AudioWanted`, `video: false`, subscribe on connect,
   older-sender fallback; test against a sender without the capability.
4. plugin: new source type, "None" track option, route audio taps
   independent of the video output.
5. Harness sync scenario above; record the number in docs/PERFORMANCE.md.
6. README, CHANGELOG, docs/DESIGN.md §4 and §6 ("Every program and canvas
   sender taps the ticked mixes… each receiver plays one").

## Phase 2: one-click return audio

What remains after phase 0 is setup friction and the feedback loop. Two
small additions, no new protocol:

- On "Teleport RS Audio" (and the main source): a checkbox "Play only on
  this PC (monitoring), not in the stream". It sets the source's
  monitoring type to Monitor Only and mutes its output, through
  `obs_source_set_monitoring_type`. Add the binding to `crates/obs`.
- On the gaming PC's sender, warn in the Tools dialog when a Teleport RS
  receiving source is not Monitor Only and is routed to a sent track:
  that is the loop.

A true return channel inside the same TCP connection (the receiver
capturing a mix and sending it back) would need the receiver to own audio
capture and the sender to own an output source: the whole sender/receiver
split mirrored. Not worth it while two filters and a checkbox do the job.

## Done when

- On the streaming PC, four Teleport RS Audio sources give four faders
  for tracks 1–4 of one sender, with one video stream on the wire (sender
  log shows one receiver sending video).
- Audio of an audio-only connection lands within 1 ms of the video
  connection's timing in the harness.
- An audio-only receiver against a 1.2.x sender still plays its track.
- Return audio set up with the checkbox causes no echo on the stream.

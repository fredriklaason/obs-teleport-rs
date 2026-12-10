# Plan: measured sync for the microphone and camera

**Status (2026-12-10):** not started. Phase 1 stands on its own. Phases 2
and 3 wait on the numbers from phase 0.

Goal: on the streaming PC, the streamer's voice and face line up with the
gameplay as the streamer saw and heard it, monitor and headset included,
from one click instead of arithmetic on two fields. The source listens
for the gaming PC's sound in the room through the chosen microphone,
finds how far it is from the same sound in the stream, and moves the
microphone and camera by that much.

## What exists today

- A picture source delays one chosen microphone and one camera by the
  delay its connection picked: added to the microphone's Sync Offset,
  and set on a Video Delay (Async) filter on the camera, the same amount
  on both (`Lineup::apply`, `crates/plugin/src/lineup.rs:150`). It keeps
  count of what it added, so the user's own offset and filter delay stay.
- That delay is how late frames arrive after their capture stamp, plus
  half a tick, the lead and a margin (`pick_delay`,
  `crates/engine/src/pacer.rs:74`). The stamp is the sending OBS's render
  tick. Nothing in it knows the monitor, the headset, or how long the
  game's frame waited before OBS drew it.
- The README leaves that part to the user: "if the voice still leads,
  add a frame or so for the game's capture and the monitor".
- A connection cannot play later than the delay it picked: `Timing` has
  no floor (`decide`, `crates/engine/src/pacer.rs:180`).
- The plugin never hears a microphone or sees a camera on the receiving
  PC. `crates/obs` does not wrap `obs_source_add_audio_capture_callback`
  (vendored `obs.h:1321`). It does have async filters with video and
  audio callbacks (`crates/obs/src/filter.rs:58`), used by the sending
  filters, and a way to register a filter type no menu shows
  (`register_settings_source`, `crates/obs/src/source.rs:314`).
- Received sound and picture pass through `Sink::audio` and `Sink::video`
  with capture stamps already on the local clock
  (`crates/plugin/src/receiver.rs:416` and `:394`); every sink in the
  process is in `SINKS` (line 98), keyed by sender.
- libobs, read from 32.0.0's `obs-source.c` and `async-delay-filter.c` on
  2026-12-10:
  - An audio capture callback gets the source's sound after its filters,
    with the source's own timestamp, before OBS adds `timing_adjust` and
    the Sync Offset (`source_signal_audio_data(source, data, …)` at the
    end of `source_output_audio_data`). It runs on the audio thread with
    libobs mutexes held.
  - What OBS mixes at is timestamp + `timing_adjust` + Sync Offset −
    `resample_offset`. `timing_adjust` is 0 for a source that stamps
    within `MAX_TS_VAR` of the clock, as device sources do.
  - A timestamp under 70 ms from where the last packet ended is replaced
    by a continuous one (`TS_SMOOTHING_THRESHOLD`).
  - `obs_source_set_sync_offset` has no limit and takes negative values.
  - `obs_source_get_frame` takes the source's current frame away from
    it, so it cannot be used to watch a camera.
  - Async video filters run from the video tick on the frame about to be
    shown (`async_tick`, buffered sources; the unbuffered path was not
    read).
  - Video Delay (Async) is 0 to 20,000 ms and does not delay sound.
  - A filter is saved with its source however it was created (from a
    summary of `obs.c`; check).

Corrections to the proposal:

- No flash and no beep. The idea had the gaming PC flash its screen and
  play a beep. A flash drawn by OBS reaches the monitor through a
  projector window, and a beep through OBS's monitoring output; the game
  reaches the streamer another way, and that way is the one to measure.
  What the measurement needs is the same content seen twice: in the
  stream, with its capture stamps, and in the room, through the
  microphone or camera. The game's own sound and picture do that. So
  this needs nothing from the sender and nothing on the wire, and works
  against any sender version.
- What is left after the connection's delay has no fixed sign. On
  stream, voice trails picture by the streamer's reaction time plus
  (monitor delay − the wait before OBS drew the frame) plus how late
  the microphone is stamped. The capture wait makes the voice early, as
  the README says. Monitor delay makes it late, which the README has the
  wrong way round, and a Bluetooth headset makes it late by 150 ms or
  more against the game's sound. Only measuring tells.
- One measurement cannot line everything up. Picture and sound reach
  the streamer at different times in the room itself (a 10 ms monitor, a
  200 ms headset), so lining the camera up with the picture and the
  microphone with the sound would pull face and voice apart, and lip
  sync is the relation viewers notice first. Microphone against camera
  cannot be derived from these measurements either: each contains the
  gaming PC's own output delay. So the microphone and camera move
  together, by one number, and how the user lined them up with each
  other stays.
- The sound is the measurement to trust. A microphone hears a sound to
  well under a millisecond; a 30 fps camera sees a change to 33 ms. And
  with speakers, the game's sound the microphone picks up then lands on
  the stream's own copy of it, where an error is heard as an echo.
- Often the gameplay has to wait, not the microphone. The lag measured
  includes the user's own Sync Offset, as it should: a microphone held
  back 80 ms to match a slow webcam reaches the stream 80 ms late. When
  the lag is more than the connection's delay, the microphone and camera
  would need less than no delay. Then the connection must play later,
  which it cannot do today.

## What is measured

The lag: when OBS will play a sound the microphone heard, minus when it
will play the same sound from the stream.

- Microphone: the callback's timestamp + its Sync Offset.
- Stream: the capture stamp + the connection's delay (what `Sink::audio`
  hands OBS) + the Teleport RS source's own Sync Offset.

Both are times on OBS's mixing clock, so the user's offsets, what
`lineup` added and the microphone's own stamping are in the number
rather than modelled. The trim is minus the lag. Apply it and the next
measurement reads zero: the check is built in.

Left out: `resample_offset` (a microphone at another sample rate than
OBS), and a device source that does not stamp near the clock. Detect the
second by comparing the callback's timestamps with the clock, and refuse
to measure.

Finding it: both signals to mono, band-passed and decimated to 8 kHz,
normalised cross-correlation over −100 to +600 ms on 8 s windows, in the
time domain on a worker thread (a few hundred million multiply-adds, no
new dependency). The peak must stand at least twice above the next and
three windows in a row must agree within 1 ms; else there is no result.
Each track of the sender that this OBS receives is tried, and the
strongest wins: the game may be on track 2.

## Phase 0: prove the signal

- `engine::lag`, OBS-free, with tests on made-up signals: the harness's
  audio pattern and speech-like noise, delayed 0 to 400 ms, 30 dB down,
  under noise as loud as itself, through a few echoes, and band-limited
  as a noise filter leaves it. Pass: within 0.5 ms each.
- A logging-only switch (an environment variable): the picture source
  measures its chosen microphone every 10 s and logs "sync: 'Mic' hears
  the stream's sound +37.2 ms (peak 4.1)". It changes nothing.
- Run it on a real pair of PCs and write the numbers into
  docs/PERFORMANCE.md: speakers; a headset earcup held to the microphone;
  a headset worn (expect no result); each with the microphone's noise
  suppression and gate on and off; a Bluetooth headset.

Go/no-go for phase 2: go if speakers and earcup-to-microphone each
repeat within ±2 ms over five runs with the microphone's usual filters
on. If only with filters off, phase 2 says so in its instructions.

## Phase 1: Sync Trim and a delay floor (no measuring yet)

Useful alone: one number instead of two fields and a sign to get right.

- Picture source setting "Sync Trim" (ms, −500 to 500, default 0): "Add
  to or take from the delay your microphone and camera get. Negative if
  your voice trails the gameplay on stream."
- `lineup` targets the connection's delay + trim for both
  (`mic_target`, `camera_target`). The trim belongs to the room, so it
  is saved with the source and outlives connections.
- Floor. When delay + trim is negative, the connection plays at −trim
  rounded up to the 5 ms step, and the microphone and camera get the few
  ms left. `Timing` gains the floor; audio-track sources follow through
  `publish_delay` as today. Viewers cannot tell, and the player on the
  gaming PC is not affected.
- Changing the floor on a running connection moves the stream's audio
  timestamps by under 70 ms, which OBS would smooth away. Restart the
  connection when the floor changes (the picture is held, about a
  second), and check how audio-track sources follow a changed delay
  today: they have the same exposure.
- Status line: "Plays 90 ms after capture (45 ms for the network, 45 ms
  so your camera keeps up)."
- With "Show frames as soon as they arrive" there is no delay to trim:
  the setting is greyed out.

Steps: engine (`Timing` floor, tests in `pacer.rs`); plugin (setting,
`lineup`, restart on floor change, status); smoke test that a changed
floor moves picture and sound together; README and CHANGELOG.

## Phase 2: Measure Sync (sound)

- `crates/obs`: wrap the audio capture callback. It copies samples into
  a preallocated ring and returns: no lock that can wait, no allocation
  (docs/DESIGN.md §8's rule for OBS threads).
- Button "Measure Sync" under the microphone list. It needs a chosen
  microphone and a connection with sound. Help text: "Play the game or
  music on the gaming PC. With speakers, just wait. With a headset, hold
  an earcup to the microphone for ten seconds."
- It taps the chosen microphone and every sink of the same sender for
  up to 30 s, stops at the first result, and sets Sync Trim to the
  current trim − lag. The properties API has no timer, so the result
  shows on Refresh and in the log, as the latency readout does.
- Result lines: "Your microphone hears the game 38 ms after the stream
  plays it. Sync Trim set to −38 ms." / "Could not hear the gaming PC's
  sound in 'Mic'. Turn it up, hold the earcup closer, or switch the
  microphone's noise suppression off while measuring."
- Measuring again right after reads within ±2 ms of zero; the status
  says "in step".
- README: the by-hand sentence goes, and its monitor advice with it.

## Phase 3: the picture (optional, only if asked for)

For someone who wants reactions lined up with what they saw rather than
heard, and as a readout of the gap between the two.

- Brightness over time. For the stream: the mean of a sparse grid of
  each frame's luma, stamped with its display tick. For the camera: the
  same from a probe filter of our own, hidden type, placed after the
  delay filter (`obs_source_filter_set_index`), stamped when it runs.
  The filter is removed when the measurement ends, passes frames through
  untouched, and removes itself if a saved collection still holds one.
- Cross-correlate the two series (common 120 Hz grid, slow drift from
  the camera's auto-exposure filtered out) over 30 s. It works when the
  camera sees the monitor's light: pointed at the screen, or a face lit
  by it in a dim room. How exact it is, phase 0's method has to show
  first; expect several ms at best.
- Shown as "Your camera sees the screen 62 ms after the stream shows
  it; the sound measured 38 ms." A choice then picks which of the two
  the trim follows. It never moves the camera apart from the microphone.

## Not in this plan

- Lip sync between microphone and camera (a clap test). It is the
  streaming PC's own matter and needs neither the gaming PC nor Teleport
  RS; it would be a plan of its own.
- A test pattern or tone generator on the gaming PC.

## Done when

- Phase 0: the logging switch's numbers for speakers, earcup and worn
  headset are in docs/PERFORMANCE.md with the go/no-go.
- Phase 1: a Sync Trim of −60 ms on a 45 ms connection plays the
  gameplay at 60 ms and the microphone and camera undelayed; trim 0
  behaves exactly as today; deleting the source takes back what it
  added, as today.
- Phase 2 (if built): on speakers, one click leaves the game's sound in
  the microphone within 2 ms of the stream's, by the second measurement
  and by a recording; a user who never clicks sees no change.

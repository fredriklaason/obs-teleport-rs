# Plan: hold the last frame through disconnects

**Status (2026-12-10): built**, except the optional dimmed frame and the
fallback scene. What changed from the plan below: the hold timer also
starts when a receiver starts (so a restarted source lets go of a stale
picture); after a connection that streamed for 1 s or more, the receiver
retries every 200 ms for 5 s rather than once at once; `SETTLE_NS` stays
1 s, because 400 ms measured worse (docs/PERFORMANCE.md, "OBS around
Teleport RS"); and OBS re-anchors correctly after short gaps too, so no
clear-then-show trick was needed.

Goal: a receiving source never goes black because a connection dropped
for a moment, a sender restarted, or the user changed a setting that
restarts the receiver. It keeps the last frame on screen, swaps to the
new stream on its first settled frame, and blanks only when the sender
has really been gone for a while.

## What happens today

- On every disconnect the engine calls `FrameSink::clear`
  (`crates/engine/src/receiver.rs:525`), and the source outputs a NULL
  frame (`crates/plugin/src/receiver.rs:114`, `crates/obs/src/source.rs:181`).
  The source is black from that moment.
- The receiver retries after `RECONNECT_DELAY` (1 s,
  `crates/engine/src/receiver.rs:40`). After it reconnects, the source
  withholds video for `SETTLE_NS` (1 s, `crates/plugin/src/receiver.rs:63`)
  so OBS anchors its pacing on a settled frame (docs/PERFORMANCE.md, "OBS
  around Teleport RS").
- So a blip of a few hundred milliseconds shows at least 2 s of black.
- Every settings change that alters the receiver's `Choice` (stream,
  address, interface, code, audio track) drops the engine and starts a
  new one (`crates/plugin/src/receiver.rs` `apply`). `Receiver::drop`
  clears too (`crates/engine/src/receiver.rs:450`), so changing the Audio
  Track blanks the video for about 2 s.
- Things that restart the sender, and so disconnect every receiver: a
  codec, encoder or bitrate change (`Route::apply` in
  `crates/plugin/src/program.rs`), and stopping the program output.
  A JPEG frame describes its own size, so a size change inside a stream
  (Any Source's parent resized) needs no reconnect. Whether an OBS video
  reset reconnects is worth checking while doing this: OBS locks output
  settings while the output captures, so it may not arise.

Correction to the proposal: the 1 s settle window does not itself cause
a black flash. The black comes from `clear`; the settle window only
extends it. Stop clearing and OBS keeps showing the last frame through
both the retry and the settle window for free.

## Design

Split "the connection is gone" from "blank the picture":

- `FrameSink::clear` keeps its meaning (blank now) but the engine stops
  calling it on disconnect. It still calls it on drop only when told to.
- `ReceiverConfig` gains `hold: Duration` (0 = blank at once, as today).
  The connection loop already wakes every 0.5–1 s while retrying; it
  records when the last connection ended and calls `sink.clear()` once
  `hold` has passed without a new connection showing video.
- The source gets a setting "When the sender is gone": "Keep the last
  frame for 5 s" (default), "Keep the last frame until it returns",
  "Show nothing". Stored as seconds; 0 and "forever" are the two ends.

### The risk: OBS's pacing after a gap

OBS paces a buffered async source from its first frame
(`ready_async_frame`). Without the NULL frame, OBS does not know a new
connection started. Two cases to measure before relying on this:

1. Gap longer than about 2 s: OBS treats a timestamp jump over its
   `MAX_TS_VAR` as a reset and re-anchors on the next frame. Expected to
   be fine.
2. Gap under 2 s: OBS may treat the new frames as a continuation and keep
   the old anchor, or hold them by the gap. If so, the receiver ends up
   with a larger fixed delay for the rest of the connection, the exact bug
   `SETTLE_NS` fixed.

Measure both with `cargo xtask smoke` (real libobs): add a step that cuts
the engine sender for 0.3, 1.5, 3 and 10 s, then reports the hand-off →
render-tick hold after the reconnect, as the smoke already does for the
first connection. If case 2 misbehaves, the fix is to clear and output the
first settled frame in the same call sequence (`clear` then
`output_video` from one thread with no tick between), so OBS re-anchors
with at most one tick of black. Measure that it is at most one tick.

### Restarting without blanking

`Receiver::drop` stops clearing. The plugin decides instead: in `apply`,
clear only when the new `Choice` targets a different stream (stream id,
manual address) or no stream. An audio-track, interface or pairing-code
change keeps the picture.

### Faster return

With the picture held, the time to recover is the visible cost, so trim
it where it is free:

- First retry after a session ends immediately, then `RECONNECT_DELAY`
  between failed attempts (back off to 2 s after a few). A sender that
  restarts for a codec change is back within a few hundred ms.
- Measure in the smoke test whether `SETTLE_NS` can drop to 300–500 ms
  without raising the post-connect hold. The 1 s was chosen as a safe
  bound, not measured as a minimum.

### Optional, phase 2: show that the frame is held

After `hold / 2`, re-output the held frame dimmed (luma scaled by half,
chroma untouched; one pass over the frame) so viewers and the streamer
see that the picture is frozen, not the game. Needs the last presented
frame kept by the engine. The rate-control plan's strip skipping keeps it
anyway (a third frame buffer that becomes the reference); without that,
keep one copy of the last frame in the plugin's `Sink`, which costs a
memcpy per frame (5.5 MB at 1440p NV12, about 0.3 ms). Do it only if
strip skipping lands, or make it a setting that is off by default.

A fallback scene switch ("after 10 s gone, switch to scene X") uses the
frontend API (`crates/obs/src/frontend.rs`) from the UI thread. Leave it
out of this plan; OBS users already do this with Advanced Scene Switcher.

### Status line

`describe` (`crates/plugin/src/receiver.rs`) gets "Sender gone for 3 s;
showing its last frame." while holding, so the properties explain a
frozen picture.

## Steps

1. Engine: add `hold` to `ReceiverConfig`; remove `sink.clear()` from the
   disconnect path; clear from the connection loop after `hold`; stop
   clearing in `Drop`. Keep the generation bump so no frame of the old
   connection is shown after the new one starts.
2. Engine tests (`crates/engine/tests/loopback.rs`), fake sink that
   records calls:
   - a cut shorter than `hold` produces no `clear`, and frames resume
   - a cut longer than `hold` produces exactly one `clear`
   - `hold = 0` behaves as today
   - dropping the receiver does not clear
3. Smoke test: the cut-and-reconnect measurement above. Record the
   numbers in docs/PERFORMANCE.md under "OBS around Teleport RS".
4. Plugin: setting, defaults, clear-on-target-change in `apply`, status
   text. Pick the settle duration from step 3.
5. Reconnect timing: immediate first retry, back-off; test that a
   restarted sender is reconnected within 500 ms in the loopback test.
6. Chaos harness (`crates/harness/src/chaos.rs`): count sink clears and
   fail a run that blanks during a cut shorter than the hold. It already
   cuts links, stalls and restarts senders.
7. README (Receive section) and CHANGELOG.

## Done when

- A 1 s link cut shows a frozen frame, never black, in the smoke test and
  the chaos harness.
- The post-reconnect OBS hold is within one tick of a first connection's.
- Changing a receiver's Audio Track does not blank its video.
- `hold = 0` reproduces today's behaviour exactly.

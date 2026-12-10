# Plan: a standby path

**Status (2026-12-10):** both phases are built; each phase's status below
says how it differs from the plan. Everything was measured on one Mac,
over loopback and in headless libobs; on Windows and Linux only CI's
loopback tests have run. Not done yet: a run on two machines with a real
cable and Wi-Fi.

Goal: a stream that keeps playing when the path it is on goes away (a
cable is pulled, an adapter resets) while another path to the same sender
exists. It needs no new transport and no wire change.

## What exists today

- One TCP connection per receiver carries everything (docs/DESIGN.md D5).
- The receiver races every address of a sender when it connects, keeps the
  best and closes the rest (`race`, `crates/engine/src/receiver.rs:814`). A
  better path that appears later is used on the next connection only.
- A receiver gives up on a connection after 5 s with nothing from the
  sender (`SILENCE_TIMEOUT`, line 57), then retries every 200 ms
  (`QUICK_RETRY`), and a new connection shows video after it has streamed
  for 1 s (`pacer::SETTLE_NS`). The last frame is held meanwhile.
- The harness's link relay forwards TCP bytes at a set rate, and in
  `--chaos` whole protocol messages (`crates/harness/src/link.rs`). It can
  cut, stall and slow a link.
- `netinfo` tells wired from Wi-Fi for the local interface of a
  connection, and the status line names it.

Corrections to the proposal:

- Failover needs no new transport. The idea paired "cable plus Wi-Fi with
  instant failover" with UDP. What makes a pulled cable cost about 6 s
  today is waiting 5 s to believe it, then one race and the 1 s settle.
  Racing the other paths as soon as the stream goes quiet fixes that over
  TCP, against every sender version. That is phase 1.
- Two gigabit cables for 4K60 is not worth building. It needs two network
  ports on both PCs; one 2.5 GbE adapter costs €20–30 and is what the
  README already recommends. Not planned.
- A loss-tolerant transport for Wi-Fi (JPEG parts as datagrams, resent up
  to a deadline and concealed after it) was the other half of this plan.
  It was dropped on 2026-12-10 before any of it was built. Not planned.
  What it left behind is the TCP counters in each side's minute log line
  (docs/DESIGN.md §7, "Field log"), built to see how often TCP resends on
  real links; they stay as a diagnostic.

## Phase 1: fail over to another path (TCP, no wire change)

**Status (2026-12-10): built.** Failover, the status line, the loopback
tests, the chaos fault `path-dies`, a smoke check of the freeze in OBS
and a fix for the quality governor following the connection left behind
are in. It differs from the plan here:

- Quiet is not "nothing for 500 ms": an encoder restart, a codec change
  or an audio-only stream can carry nothing that long while the sender is
  fine. A connection is quiet when its reader has waited 500 ms in a read
  with nothing arriving and a ping has gone 250 ms without its pong.
  Time the reader spends waiting for a decoder does not count. A
  connection that carried media in the last second and has had nothing
  for 200 ms is pinged at once, so a pong is due before 500 ms whatever
  the ping phase. It applies to audio-only receivers too.
- The other addresses are tried through the handshake and first pong,
  not only a TCP connect: a connect can succeed on a path whose sender
  side is dead. The first to answer wins and the next session starts on
  it with no race of its own.
- The sender does not end the old connection. It already serves a second
  connection from a receiver at once; the old one ends on its 2 s write
  timeout once the socket buffers fill, or when the path carries the
  receiver's close. In the chaos run's silences of 3.4 and 4.0 s it
  outlived the silence and ended on the close. Ending it early by
  receiver id would let two receivers that share an id (a duplicated
  source keeps its settings) close each other.
- The connection left behind lowered the JPEG quality, which the plan did
  not expect. With adaptive quality on, its queue backed up behind the
  silent path and the governor took two steps, 90 to 82 (loopback,
  640×480 noise at 30 fps, 2 of 2 runs), before the write timeout ended
  it. The sender now counts a queue that backed up, or video dropped for
  a receiver, only once that receiver is heard from after it (pings come
  every 500 ms); over a dead path nothing comes. Quality stayed at 90 in
  5 of 5 runs. Only a message counts as heard: at first the read that
  returns when the connection ends counted too, and when the governor
  looked between that and the connection's removal it took one step, to
  86 (once in CI; 3 of 3 runs with the removal held back 200 ms, none
  of 3 since). No wire change. Real congestion still counts, a ping later
  at most: `cargo harness --rate --check` afterwards dropped nothing in
  the halved step, held 82 to 90 (mean 84.6) with p95 latency 39 ms, and
  was back at 90 3 s after the link recovered, as before.
- The connection moved to lowered the quality as well, at about one
  failover in twenty: the same test went to 86 in 1 of 17 runs of the
  loopback suite, again at run 21 of a second series, and in 1 of 30
  runs on its own with nothing else running. The sender sends video on
  the new connection from its handshake on, and the receiver reads it
  only once the old session has ended. When that took over 50 ms the
  first frame was late on arrival and skipped for the next (7 ms after
  the connection was up, in the run traced on its own), the new
  connection's first report said one frame dropped, and the sender took
  a step down. A frame captured before the receiver was reading the
  connection is now left out of the report; it still counts as dropped
  at the receiver. With the change-over held back 80 ms the test failed
  5 of 5 runs without that and passed 5 of 5 with it, the skipped
  frames left out; the suite then passed 30 of 30 runs. No wire change.
- On Windows the failover as first built could not take effect before
  the old connection's 5 s of silence ran out. The watcher ends the old
  connection by shutting its socket down, which wakes the reader on Unix
  and not on Windows (Rust's own tests skip that case there), and the
  path being dead, nothing else woke it. CI's Windows job hung in the
  failover test on 2026-12-10, every other test passing. Every place
  that ends a connection from another thread now also cancels the
  waiting read on Windows (`util::hang_up`, docs/DESIGN.md §5), which
  fixes the same wait when a source or sender is removed over a dead
  path. CI's Windows job passed with it the same day: the failover test,
  and one that drops a receiver and a sender on a silent path.
- Measured on loopback: frames show again 560 to 610 ms after the path
  goes silent (5 runs), 585 to 742 ms in two chaos runs (seed 11), down
  from 5 s and more. In OBS (`cargo xtask smoke --release`, which
  silences the Wi-Fi address of a relay and lets the source move to a
  loopback one) the picture was frozen 1567 to 1617 ms in four runs with
  the 1 s settle, and 800 to 917 ms in ten with the shorter one of
  phase 2.

- While a connection is streaming video and nothing at all has arrived
  for 500 ms (frames come every 17 ms, pongs every 500 ms), race the
  sender's other addresses in the background, the current one left out.
  The connection stays open meanwhile.
- If another path answers while the current one is still silent, start
  the session there and close the old connection. Skip `RACE_GRACE`: any
  path beats a dead one. If the current path delivers again first, drop
  the race.
- If the sender has no other address, nothing changes: 5 s as today.
- The sender sees a second connection from the same receiver id while
  the first is still open. Check that it serves the new one at once and
  lets the old one end on its write timeout.
- Status line: "Lost the wired path; now on Wi-Fi 866 Mbit/s."

Steps: engine (`connection_loop`, `race`); loopback test with two
listeners where one goes silent; chaos fault "path dies, another lives";
smoke measurement of the frozen time; README ("Rides out a bad moment").

## Phase 2: come back, and settle sooner

**Status (2026-12-10): built.** It differs from the plan here:

- Shorter settle: a connection that took over picks its delay from 10
  frames from 100 ms in (`Timing::took_over`), not after 1 s. Counting
  from the first frame (frozen 700 to 750 ms, three runs) picked a delay
  20 ms above the one before the move twice: a connection's first one or
  two frames arrive 18 to 42 ms after capture where the rest take 5 ms.
  From 100 ms in, all five runs picked the delay of before the move, and
  as many ticks showed a new frame in the 2 s after as before the cut.
- The plan assumed the clock estimate was already settled on a
  reconnect; it was not. The estimate is shared per sender only while a
  receiver holds it, and the receiver let go of it between sessions, so
  with one source the new connection started over from its first
  exchange. It now keeps it across a failover and a move back (on a path
  40 ms slower from the sender than to it, starting over moved
  timestamps 21 ms).
- Coming back is make-before-break as planned, with these choices. Only
  a better kind of link (wired over unknown over Wi-Fi over virtual) is
  moved to, not a faster link of the same kind, so two near-equal paths
  cannot take turns. The other addresses are connected every 10 s and
  those over a link that is not better are closed before any Hello, so
  the sender logs nothing for them. The new connection streams beside
  the old for 1 s on a thread of its own that keeps the last 300 ms of
  media; at the swap the next session starts with that and leaves out
  what the old one already handed the sink (H.264/HEVC from a keyframe,
  decoded and not shown up to there), so the decoders do not spend the
  swap on frames already shown. The generation counter, hold and prompt
  destroy are unchanged: to them the swap is one session ending and the
  next starting. The picture source keeps its delay.
- Measured on loopback (a receiver moved from 127.0.0.1 to the sender's
  Wi-Fi address, frames and audio every 16 ms): no frame or audio packet
  repeated or out of order in 14 runs, and the widest gap between shown
  frames at the move was the push interval, 20 ms, in 9 of 10 runs and
  37 ms (one frame skipped) in one; before the session skipped what was
  already shown, 3 of 4 runs skipped one or two frames. In OBS
  (`cargo xtask smoke --release`, moving back from the loopback relay to
  the Wi-Fi one after the failover): no tick showed an older frame in
  five runs, and the longest stretch without a new frame from the
  revival on was 17 to 33 ms, one 60 fps tick at most, in four; 50 ms in
  a full smoke run on a loaded machine whose 2 s before the cut had
  33 ms too. Coming back on H.264/HEVC is covered by the code path only,
  not measured.

- Coming back. On a path ranked below another known address (Wi-Fi while
  a wired address exists), race the better addresses every 10 s. When
  one answers, open the new session beside the old one, let it settle,
  and swap at a frame, so returning to the cable shows no freeze. Two
  sessions feeding one sink is the hard part of this phase: the
  generation counter already keeps an old connection's frames out once a
  new one starts. If it does not come out clean, switch back only on the
  next reconnect, as today.
- Shorter settle after a failover. The 1 s exists for the clock estimate
  and the decoder to settle. The estimate is shared per sender and
  already settled here, so measure in `cargo xtask smoke` whether a
  reconnect to the same sender can pick its delay after `MIN_SAMPLES`
  frames. The hold-frame plan found 400 ms worse, but under OBS's
  buffered pacing, which the pacer has since replaced.

## Done when

- Phase 1: pulling the cable with Wi-Fi up freezes the picture for under
  2 s in the smoke test, where today it is about 6 s; a receiver whose
  sender has one address behaves exactly as today.
- Phase 2: a receiver that moved to Wi-Fi is back on the cable about 10 s
  after it carries again, with no freeze on the way; the settle after a
  failover is as short as the smoke test's measurements allow.

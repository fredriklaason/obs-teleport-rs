# Plan: a standby path

**Status (2026-12-10):** phase 1, the failover, is built; its status below
says how it differs from the plan. Phase 2, coming back to the better
path and a shorter settle, is not.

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
tests and the chaos fault `path-dies` are in. It differs from the plan
here:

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
- The sender is unchanged. It already serves a second connection from a
  receiver at once; the old one ends on its 2 s write timeout once the
  socket buffers fill, or when the path carries the receiver's close. In
  the chaos run's silences of 3.4 and 4.0 s it outlived the silence and
  ended on the close. Ending it early by
  receiver id would let two receivers that share an id (a duplicated
  source keeps its settings) close each other.
- Measured on loopback: frames show again 560 to 610 ms after the path
  goes silent (5 runs), 585 to 742 ms in two chaos runs (seed 11), down
  from 5 s and more. In OBS the picture waits 1 s more for the new
  connection's delay; `cargo xtask smoke` has not measured it.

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

**Status (2026-12-10):** not built.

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

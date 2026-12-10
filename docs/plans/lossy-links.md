# Plan: a standby path and a loss-tolerant transport

**Status (2026-12-10):** phase 0's field log and phase 1's failover are
built; each phase's own status says how it differs from the plan. Phase
0's runs by hand, and phase 1's coming back and shorter settle, are not
done. Phases 2 to 4 wait on the numbers from phase 0.

Goal: a stream that keeps playing when the network misbehaves. Two cases:
the path goes away (a cable is pulled, an adapter resets) while another
path to the same sender exists, and the path loses packets (Wi-Fi), where
TCP today turns each loss into a late frame. The first needs no new
transport and ships first. The second is JPEG parts over UDP with repair
up to a deadline and concealment after it.

## What exists today

- One TCP connection per receiver carries everything (docs/DESIGN.md D5).
  JPEG frames travel as `VideoPart` messages, one strip each, queued per
  receiver (`Shared::send_part`, `crates/engine/src/sender.rs:568`;
  `Conn::push`, line 1308) and written in order by one thread
  (`Conn::write_loop`, line 1443).
- A part cannot be decoded on its own. Part 0 carries the JPEG header and
  every later strip is decoded with it (`frame.head.write(&frame.first, …)`,
  `crates/media/src/jpeg.rs:1396`). Parts must come in order
  (`PartedFrame::add` refuses any other index, line 1230), and a part of
  another frame before the last one abandons the frame
  (`crates/engine/src/receiver.rs:1570`). TCP guarantees both today.
- A strip is not small. 1440p60 at quality 90 is 1.06 MB a frame; on 18
  cores that is 45 strips of about 24 KB (`PARTS_PER_THREAD`, `MAX_PARTS`,
  `crates/media/src/jpeg.rs:133`). On 6 cores it is 24 strips of 44 KB.
- The receiver keeps two frame buffers for frames in parts and no copy of
  the last frame shown (`PART_FRAMES`, `crates/engine/src/receiver.rs:1475`).
- The receiver races every address of a sender when it connects, keeps the
  best and closes the rest (`race`, `crates/engine/src/receiver.rs:814`). A
  better path that appears later is used on the next connection only.
- A receiver gives up on a connection after 5 s with nothing from the
  sender (`SILENCE_TIMEOUT`, line 57), then retries every 200 ms
  (`QUICK_RETRY`), and a new connection shows video after it has streamed
  for 1 s (`pacer::SETTLE_NS`). The last frame is held meanwhile.
- The delay a connection plays at is picked once, 1 s in, from how late
  frames arrived (`pick_delay`, `crates/engine/src/pacer.rs:74`). A frame
  later than that plays late or is skipped (`LATE_NS`, 50 ms).
- Paired mode encrypts the TCP byte stream with one Noise session, nonces
  counting up from 0 in each direction (`SecureWriter`,
  `crates/proto/src/secure.rs:182`). The keys are a
  `snow::StatelessTransportState`, which takes the nonce per call.
- The harness's link relay forwards TCP bytes at a set rate, and in
  `--chaos` whole protocol messages (`crates/harness/src/link.rs`). It can
  cut, stall and slow a link. It cannot lose a packet: under it runs the
  kernel's TCP over loopback, which never does.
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
- "A lost packet costs one strip" is not true as built. A strip needs
  part 0's header, and a strip is 18 or more datagrams, so one lost
  datagram loses a whole strip. With about 1,350 bytes of picture per
  datagram a 1440p frame is 785 datagrams. Without repair, the share of
  frames with a damaged strip is 1 − (1 − p)^785: 7 % at 0.01 % loss,
  54 % at 0.1 %, every frame at 1 %. Concealment alone would show a torn
  band in most frames. Repair has to come first and concealment is the
  fallback: one resend round leaves 785·p² (one frame in 1,300 at 0.1 %,
  7 % of frames at 1 %), two rounds 785·p³ (one in 1,300 at 1 %). Wi-Fi
  loses packets in bursts, so real numbers are worse than these.
- TCP is not slow at repair on a LAN: it resends a lost segment within
  about one round trip. Where it fails is elsewhere. It cannot give up, so
  a frame that misses its tick is late rather than patched. A loss that
  defeats fast retransmit waits for a timeout of 200 ms or more. And its
  congestion control caps the rate under random loss: by the Mathis
  formula (MSS/RTT × 1.22/√p) about 220 Mbit/s at 0.1 % loss and 2 ms
  round trip, 70 Mbit/s at 1 %, under what 1080p60 JPEG needs (322). On
  wired Ethernet (0.3 ms, no loss) none of this applies, so wired stays
  on TCP.
- On Wi-Fi the bar to beat is HEVC, not JPEG over TCP. Over gigabit,
  HEVC at 1440p60 already measures 9.1 / 10.2 ms against JPEG's 10.0 /
  10.2, at 16 Mbit/s instead of 508, because wire time is most of JPEG's
  delay. On a Wi-Fi link that carries 400 Mbit/s a 1440p JPEG frame takes
  21 ms of air time by itself. JPEG over Wi-Fi is for a gaming PC whose
  GPU encoder should stay free for the game, or has none worth using.
  Phase 0 has to show that this case is real and that it can be won.
- Whether Wi-Fi loses packets at all, as seen above its own link-layer
  retries, or mostly delays them, is not known here. If it mostly delays,
  repair buys little and only the deadline helps. Phase 0 measures it.
- UDP costs CPU that TCP does not: no segmentation offload, one system
  call per datagram unless batched. 1440p60 is about 47,000 datagrams a
  second each way through the socket, 4K60 about 89,000. The README's
  CPU numbers (3.4 % at 1080p60) are at stake.

## Phase 0: measure (instrumentation and manual runs)

**Status (2026-12-10): field log built, not yet released; the Wi-Fi and
netem runs by hand are still to do.** `engine::tcpinfo` reads the
counters, and the sender's minute line ends with "TCP 3 resent, 0
timeouts, srtt 0.42 ms" (change since the previous line, round trip now),
the receiver's with "TCP srtt 0.42 ms", and both end-of-connection lines
with totals. Differences from the plan: Windows counts bytes resent, not
segments (`BytesRetrans`; `FastRetrans` misses timeout resends), so its
line reads "TCP 12 KB resent". macOS reports no timeout count and its
round trip in whole milliseconds (loopback reads 1 ms), so on a LAN it
says little; Linux reports timeouts only from kernel 6.7
(`tcpi_total_rto`). What an OS does not report is left out of the line.
The receiver's counters cover only the pings and reports it sends, so its
line shows a resend count only when it is above 0. A minute of 720p60 over
macOS loopback showed "TCP 2 resent": a clean link is not always 0, which
the go/no-go below should allow for.

Nothing here changes behaviour.

- Field log. Add to each side's minute line the TCP counters the OS
  keeps for the connection: segments resent and timeouts in the minute,
  and the smoothed round trip (`TCP_INFO` on Linux, `TCP_CONNECTION_INFO`
  on macOS, `SIO_TCP_INFO` on Windows; check each on its OS). The
  receiver's line already has latency p95 and drops, and its status has
  the medium. Ship it in a release: logs from real Wi-Fi streams then
  show how often TCP resends and what it does to p95.
- Real Wi-Fi, by hand: two machines, Wi-Fi 6 or 6E, 1080p60 and 1440p60.
  JPEG at quality 90 and with "Lower Quality When the Network Is Busy",
  against HEVC, 10 minutes each: p50 / p95 latency, drops, the delay
  picked, resends. Once near the access point and once a room away.
- Kernel TCP under loss, by hand: the harness over loopback with the OS
  dropping packets (`tc qdisc … netem loss 0.1% delay 1ms` on Linux,
  `dnctl pipe … plr 0.001 delay 1` with `pfctl` on macOS; both need
  root, so not in CI). Loss 0.01 %, 0.1 %, 1 %, random and in bursts.
  This is the baseline phases 2 to 4 must beat.

Go/no-go for phases 2 to 4, written into docs/PERFORMANCE.md with the
numbers:

- Go if on real Wi-Fi JPEG over TCP shows resends in most minutes and a
  p95 more than a frame above its p50, and the loss rates seen are ones
  where two repair rounds leave under one frame in a thousand damaged.
- Stop if HEVC over TCP on the same link has the lower p95 and the gaming
  PC's encoder is not the reason anyone picks JPEG. Then the right change
  is a line in the README and the auto-mode plan's codec choice.

## Phase 1: fail over to another path (TCP, no wire change)

**Status (2026-12-10): built.** Failover, the status line, the loopback
tests, the chaos fault `path-dies`, a smoke check of the freeze in OBS,
the shorter settle, coming back, and a fix for the quality governor
following the connection left behind are in. It differs from the plan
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
  from 5 s and more. In OBS (`cargo xtask smoke --release`, which
  silences the Wi-Fi address of a relay and lets the source move to a
  loopback one) the picture was frozen 1567 to 1617 ms in four runs with
  the 1 s settle, and 800 to 917 ms in ten with the shorter one below.
- Shorter settle: a connection that took over picks its delay from 10
  frames from 100 ms in (`Timing::took_over`), not after 1 s. Counting
  from the first frame (frozen 700 to 750 ms, three runs) picked a delay
  20 ms above the one before the move twice: a connection's first one or
  two frames arrive 18 to 42 ms after capture where the rest take 5 ms.
  From 100 ms in, all five runs picked the delay of before the move, and
  as many ticks showed a new frame in the 2 s after as before the cut.
  The plan assumed the clock estimate was already settled on a
  reconnect; it was not. The estimate is shared per sender only while a
  receiver holds it, and the receiver let go of it between sessions, so
  with one source the new connection started over from its first
  exchange. It now keeps it across a failover (on a path 40 ms slower
  from the sender than to it, starting over moved timestamps 21 ms).
- Coming back is built as planned, make-before-break, with these
  choices. Only a better kind of link (wired over unknown over Wi-Fi
  over virtual) is moved to, not a faster link of the same kind, so two
  near-equal paths cannot take turns. The other addresses are connected
  every 10 s and those over a link that is not better are closed before
  any Hello, so the sender logs nothing for them. The new connection
  streams beside the old for 1 s on a thread of its own that keeps the
  last 300 ms of media; at the swap the next session starts with that
  and leaves out what the old one already handed the sink (H.264/HEVC
  from a keyframe, decoded and not shown up to there), so the decoders
  do not spend the swap on frames already shown. The generation counter,
  hold and prompt destroy are unchanged: to them the swap is one session
  ending and the next starting. The picture source keeps its delay.
  Measured on loopback (a receiver moved from 127.0.0.1 to the sender's
  Wi-Fi address, frames and audio every 16 ms): no frame or audio packet
  repeated or out of order in 14 runs, and the widest gap between shown
  frames at the move was the push interval, 20 ms, in 9 of 10 runs and
  37 ms (one frame skipped) in one; before the session skipped what was
  already shown, 3 of 4 runs skipped one or two frames. In OBS
  (`cargo xtask smoke --release`, moving back from the loopback relay to
  the Wi-Fi one after the failover): no tick showed an older frame in
  five runs, and the longest stretch without a new frame from the
  revival on was 17 to 33 ms, one 60 fps tick at most, in four; 50 ms
  in a full smoke run on a loaded machine whose 2 s before the cut had
  33 ms too. H.264/HEVC
  coming back is covered by the code path only, not measured.
- The connection left behind lowered the JPEG quality. With adaptive
  quality on, its queue backed up behind the silent path and the
  governor took two steps, 90 to 82 (loopback, 640×480 noise at 30 fps,
  2 of 2 runs), before the write timeout ended it. The sender now
  counts a queue that backed up, or video dropped for a receiver, only
  once that receiver is heard from after it (pings come every 500 ms);
  over a dead path nothing comes. Quality stayed at 90 in 5 of 5 runs.
  No wire change, and no connection is ended by receiver id. Real
  congestion still counts, a ping later at most: `cargo harness --rate
  --check` afterwards dropped nothing in the halved step, held 82 to 90
  (mean 84.6) with p95 latency 39 ms, and was back at 90 3 s after the
  link recovered, as before.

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
- Status line: "Lost the wired path; now on Wi-Fi 866 Mbit/s."

Steps: engine (`connection_loop`, `race`); loopback test with two
listeners where one goes silent; chaos fault "path dies, another lives";
smoke measurement of the frozen time; README ("Rides out a bad moment").

## Phase 2: frames that survive a missing strip (TCP, no wire change)

The decoder work the datagram transport needs, built and tested before
any UDP exists.

- media: `PartedFrame` takes parts in any order, and a frame can finish
  with strips missing: `done` gets the frame and which strips are absent.
- Header. Decode a strip with a cached header when its frame's part 0 is
  missing: the header changes only with size, format or quality, so each
  part names the header it needs by a checksum, and the receiver keeps
  the last few.
- A third frame buffer holds the last frame presented. A missing strip's
  rows are copied from it at present time, under the `newest_jpeg` lock,
  as the strip-skipping phase of rate-control.md plans for unchanged
  strips. Whichever of the two is built first builds the buffer.
- Count concealed strips: minute log and end-of-connection summary.
- Test without UDP: the chaos relay already forwards whole messages in
  Open mode, so a new fault drops single `VideoPart` messages. Today that
  abandons the frame; after this phase the frame shows with the old rows.

## Phase 3: the datagram transport

### Shape

TCP stays for the handshake, Hello, StreamInfo, audio, pings and reports.
Only JPEG video moves, and only when both sides ask. HEVC and H.264 stay
on TCP: a lost piece of a codec stream breaks every frame up to the next
keyframe. The capability and message ids are in docs/plans/README.md.

- The sender lists capability `Datagrams` and receives UDP on its TCP
  port's number. A receiver that wants datagrams (Wi-Fi under either
  end by default, never on wired; a setting forces either) sends
  `FlowOpen` with a random token over TCP, then the same token in
  datagrams to that port until video arrives. The sender answers to the
  address those came from. The receiver sends first, so its own firewall
  lets the answers in; the sender's inbound rule from the first-run
  prompt should cover UDP for OBS too. Verify on Windows.
- No datagram within 1 s: the connection stays on TCP and the status
  line says "datagrams blocked, using TCP".
- `Piece`: one datagram of at most 1,400 bytes: packet number, frame
  timestamp, part index, part count, offset and length within the part,
  header checksum, bytes. The first piece of part 0 goes twice.
- `Nack` (receiver to sender, as a datagram): frame timestamp and the
  missing ranges. The sender keeps the pieces of the last few frames
  (bounded like the 500 ms queue) and resends what is asked.
- Encryption. Seal each datagram with the session's keys and its packet
  number as the nonce. The TCP stream's nonces count up from 0 under the
  same keys, and a repeated nonce breaks the cipher, so datagrams take
  the top half of the nonce space (2^63 + packet number), which the
  stream never reaches. The receiver refuses a packet number it has
  seen. Open mode sends in the clear, bound to the connection by the
  token.
- Limits, before allocating (`proto::limits`): pieces per part, part
  length, parts per frame, frames being assembled (two, as today).

### Deadline, repair, concealment

- A frame is due at capture + the connection's delay. The engine does
  not know the delay today; the sink tells it (a `FrameSink` method).
  Repair stops a decode time and the pacer's lead before the frame is
  due; then missing strips are concealed and the frame is presented.
- The receiver asks when a gap shows (a later piece of the same part, or
  a later part, arrived) and again each round trip while time remains.
- `pick_delay` gets room for repair when the connection uses datagrams:
  one round (round trip plus the wait before asking) to begin with. That
  is the visible price, a few ms of delay, paid only on these links.
- With "Show frames as soon as they arrive" there is no deadline to
  repair toward: conceal at once.

### Sending

- Pace. A frame's 785 datagrams handed to the socket at once overflow a
  Wi-Fi access point's queue, which is loss we caused. Send a strip's
  pieces back to back and space the strips at the link estimate from
  `ReceiverReport`. Back-to-back pieces within a strip keep the capacity
  estimate working: it needs short bursts.
- Socket buffers: raise the send and receive buffers to a few megabytes
  (Windows defaults to 64 KB on receive).
- System calls: first one per datagram, measured. Batch where the
  measurement says so (`sendmmsg` and UDP GSO on Linux, USO on Windows;
  macOS has no public batch call).

### Rate

The quality governor (docs/DESIGN.md §8) takes two more signals: pieces
resent and strips concealed, per report. On these links it is on by
default with a lower floor than 70, to be chosen from phase 0's Wi-Fi
runs; one encode still serves every receiver.

### Tests

- proto: fixtures for `FlowOpen`, `Piece`, `Nack`; sealed datagrams out
  of order; a replayed packet number refused; oversized fields close the
  flow.
- harness: a UDP relay beside the TCP one with seeded loss (random and
  in bursts), delay, jitter, reordering, duplicates and a rate.
  `cargo harness --lossy` reports frames whole, repaired, concealed and
  late, the delay picked, and CPU, beside the same scene over TCP.
- chaos: datagram faults join the list; UDP blocked mid-stream falls
  back to TCP within the recovery limit.

## Phase 4: decide the defaults

From phase 3's harness runs and a repeat of phase 0's Wi-Fi runs: which
links use datagrams without being asked, the governor's floor, and what
the README tells Wi-Fi users to pick, JPEG or HEVC.

## Done when

- Phase 0: a release logs TCP resends; the go/no-go is in
  docs/PERFORMANCE.md with the Wi-Fi and netem numbers.
- Phase 1: pulling the cable with Wi-Fi up freezes the picture for under
  2 s in the smoke test, where today it is about 6 s; a receiver whose
  sender has one address behaves exactly as today.
- Phase 2: a dropped `VideoPart` shows a frame with one band from the
  frame before, counted in the log, and no decode error.
- Phase 3 (if built): at 1 % random loss and 2 ms round trip, 1080p60
  JPEG shows every frame on its tick with under one in a thousand
  concealed, where TCP under the same loss misses ticks; without loss,
  latency is within 1 ms of TCP's and CPU within 1.5 times.

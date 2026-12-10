# Plan: rate control and strip skipping

**Status (2026-12-10):** phases 1 and 2 built (phase 2 opt-in); phases 3
and 4 not started. "What exists today" below describes the code before
phase 1.

Two features that cut bytes on the wire: an adaptive JPEG quality that
backs off before the link queues up, and skipping strips that did not
change. The first is general and comes first; the second is gated on data
about how often strips are actually unchanged.

## What exists today

- JPEG quality is fixed per sender (`SenderConfig.quality`, read per frame
  at `crates/engine/src/sender.rs:527`). One encode serves every receiver.
- Backpressure is a cliff: a receiver's queue over 500 ms of media drops
  video (`Conn::push`, `MAX_QUEUED`). Before that, nothing reacts.
- The receiver measures RTT with a Ping every 500 ms. Pings go
  receiver→sender, Pongs come back behind video already in the sender's
  socket buffer and the network, so a rising RTT is queueing in the video
  direction. Only the receiver knows it; the sender never hears.
- The receiver knows capture→arrival (`transit_ms`) per frame and the
  bytes of each frame (`crates/engine/src/stats.rs`).
- Frames go out in up to 64 strips (`media::strips`); each strip is a
  full-width band of whole MCU rows.

Corrections to the proposal:

- Quality alone cannot promise "never hurts your ping". When the game's
  traffic and the stream share one NIC, a JPEG frame is a burst: 1.06 MB
  at 1440p is 9 ms at gigabit, and a game packet behind it waits up to
  that. Quality 90 → 83 shrinks the burst by roughly a quarter, not to
  zero. The fixes that remove it are a separate cable (auto-mode plan
  detects the shared NIC) or HEVC (frames of 30–60 KB). The governor's
  job is to avoid sustained queueing and drops, which it can do.
- Strips are full-width bands, so a static minimap or HUD corner does not
  make its strip unchanged; anything moving in the same rows does. The win
  is for static content across whole bands: menus, pause screens, desktop
  and IDE capture, "be right back" scenes, letterboxing, a scene's static
  top or bottom bar. For live 3D gameplay expect little. Phase 3 measures
  this before anything is built.

## Phase 1: `ReceiverReport`

**Status (2026-12-10): built.** As planned, with these choices: the report
also carries `frames` (frames in the period, so a report with none says
its transit fields mean nothing); `rtt_us` is the latest exchange's round
trip; a frame counts toward capacity only when its parts after the first
carry 32 KiB or more; capacity needs frames in parts, so it is 0 for
H.264/HEVC and alpha. Over the harness relay the estimate read 942–947
Mbit/s on `--link 940` and 2379–2416 on `--link 2350` (game-1440p60,
jpeg-1080p60, game-4k60). The harness prints it per scenario and stores it
in report.json as `link_estimate_mbps`.

Shared infrastructure for this plan and the auto-mode plan.

- Sender capability `Reports` (codec id 6) in its Hello.
- R→S message `ReceiverReport` (type 12), about twice a second from the
  ping thread, to senders with the capability:
  - `transit_us` p50 and p90 over the last report period
  - `transit_floor_us`: lowest p50 seen in this connection (the empty-link
    baseline), leaving out its first reports, measured before the clock
    estimate settled (DESIGN.md, "Receiver reports")
  - `rtt_us` current and minimum
  - `dropped`: frames the receiver dropped as behind since the last report
  - `capacity_kbps`: link capacity estimate (below), 0 if unknown
- Capacity from packet-train dispersion, which needs no probe traffic: a
  JPEG frame is a burst, so bytes of a frame ÷ (arrival of its last part −
  arrival of its first) is the bottleneck rate when the wire is slower
  than the encoder. Keep the 80th percentile over a few seconds. On a fast
  link the encoder paces the parts and this underestimates, but then the
  link has room anyway: report it as "at least X".
- Sender: `Conn` stores the latest report; the Tools dialog shows "link
  ~2.3 Gbit/s" per receiver; the minute log includes it.

Steps: proto message + fixture; receiver computes and sends; sender stores
and shows; loopback test with the harness `--link` relay that the estimate
lands within 10 % of 940 and 2350 Mbit/s.

## Phase 2: adaptive JPEG quality

**Status (2026-12-10): built, opt-in.** The setting is off for new and
existing senders alike: nobody's picture changes until they tick it.
Differences from the plan below: report transit is to a frame's first
part when it comes in parts (whole-frame transit grows with frame size,
so a busier scene read as a busy network); the sender's queue signal
counts video only (audio timestamps may lead or lag video's); steps down
come at most once a second, not every 500 ms (500 ms overshot to the
floor on a burst); the Tools dialog shows the quality per sender, since
one encode serves all receivers. `cargo harness --rate` (halving a
940 Mbit/s link for 30 s, game-1440p60): fixed quality 90 dropped 170-241
frames with p50 latency over 300 ms; adapting dropped none, held 82-88
with p95 26-41 ms, and was back at 90 within 3 s of recovery. HEVC/H.264
bitrate is not done.

### Controller

In the engine sender, one controller per sender (the encode is shared, so
it follows the worst receiver):

- Congested when any receiver reports `transit p50 − transit_floor` over
  max(2 ms, 15 % of the frame interval) in two reports in a row, or any
  `Conn::queued_ms` exceeds one frame interval, or a receiver dropped
  frames as behind.
- On congestion: quality −4, at most once per 500 ms, not below a floor
  (default 70).
- When clear for 5 s: quality +1 per second, up to the user's quality.
- Receivers without reports (older ones) still count through
  `queued_ms`, which the sender measures itself.

`shared.config.quality` becomes an `AtomicU8` the encode worker reads per
frame. Each strip of a frame uses the same quality (strips are stitched
with one header's tables).

Steps of 4 at 90 cut about 10 % of bytes each (docs/PERFORMANCE.md quality
table: 90 → 85 is −25 %), so two or three steps cover a link that drops to
two-thirds of what is needed.

### UI

- "JPEG Quality" stays and becomes the ceiling.
- New sender setting "Lower quality when the network is busy", on by
  default for new senders, off for existing settings so nobody's picture
  changes on update without a choice.
- Tools dialog per receiver: "quality 86 (network busy)".
- Minute log: min and mean quality over the minute.

### Measuring it

- Harness: a link whose capacity steps (the chaos harness already has a
  30 % bandwidth fault). Compare drops and p95 with the controller on and
  off at game-1440p60 over `--link 940` stepping to 600.
- Harness: a probe flow through the same relay, small packets every 10 ms,
  reporting their delay. This is the "game ping" number. Report it with
  and without the controller, and with HEVC, so the README can say
  honestly what each costs a game sharing the cable.

### HEVC/H.264 bitrate

OBS encoders accept a new bitrate through `obs_encoder_update` while
running for some ids (x264, NVENC, AMF, QSV; check VideoToolbox). The same
controller could drive bitrate between 50 % and 100 % of the setting.
Separate step, after JPEG, and only for encoder ids confirmed to apply it
live without a keyframe.

## Phase 3: measure unchanged strips (instrumentation only)

Before building skip, count. The encode worker keeps the previous frame's
copy (it already copies every frame into an `OwnedFrame`; keep the last
one instead of returning it to the pool at once) and compares each strip's
rows with `memcmp`, which costs well under a millisecond at 1440p. Log per
minute: share of strips unchanged, and the bytes they would have saved.
Run it on the harness scenes, and ship it in a release so real logs from
users' streams show the distribution.

Go/no-go: build phase 4 if a meaningful share of real streaming minutes
(menus, BRB, just-chatting with a static layout) saves over 30 % of bytes.
Otherwise stop here and keep the counter.

## Phase 4: skip unchanged strips (if phase 3 says so)

### Wire

- Receiver capability `JpegStripSkip` (codec id 7), implies `JpegStrips`.
- `VideoPart` flag bit 1, "unchanged": the strip's data is not sent. Part
  0 always carries the header; when strip 0 is unchanged it carries the
  header only.
- R→S `StripResync` (type 13): "my reference is broken, send the next
  frame whole".

### Sender

Skipping must be per receiver: what one receiver has depends on what it
was sent and accepted.

- Each `Conn` keeps, per strip, the timestamp of the content it was last
  sent (`epoch`). For each frame the encode worker knows which strips
  changed against the previous frame.
- Fan-out of parts becomes per connection: a strip that is unchanged
  since that connection's epoch goes as an "unchanged" part, else as
  bytes. A conn that drops a frame at its first part (lagging) does not
  advance its epochs.
- Encode only changed strips when every video receiver takes skip;
  otherwise encode all (receivers without it need whole frames).
- `StripResync` clears the conn's epochs.

### Receiver

- A third frame buffer: the last presented frame is the reference
  (`PART_FRAMES` = 2 today, `crates/engine/src/receiver.rs:1475`).
- Unchanged strips are filled at present time, under the `newest_jpeg`
  lock (`present_jpeg`, line 349), by copying their rows from the
  reference. Doing it there, not at decode time, means the reference is
  final: frames are presented in order.
- The receiver tracks the epoch of each strip in the reference. An
  unchanged part whose strip's epoch is not the one the sender assumed
  (a frame was dropped here: decode queue full, late cancel) means the
  copy would be wrong: drop the frame and send `StripResync`. Costs one
  RTT plus a frame of freeze, only after a drop.
- Present the merged frame; it becomes the reference.

### Refinement (after skip works)

A strip unchanged for two frames is sent once more at quality 98 when the
controller says there is headroom. Text and HUD in static bands sharpen.
It cannot ride inside a frame's stitched JPEG: every strip of a frame
shares the first strip's quantisation tables, so one quality per frame.
It travels as its own small JPEG (header and one strip) in a refinement
part the receiver decodes into the reference's rows. It is a new epoch for
that strip, so the skip logic above covers it.

### Tests

- media: a header-only part 0 parses; skipped strips leave target rows to
  the caller.
- engine loopback: a static frame sequence sends only header parts after
  the first frame; a receiver-side drop triggers `StripResync` and the
  next frame is whole; the picture matches the sender's byte for byte
  (lossless comparison of decoded frames with and without skip).
- harness: desktop-like static scene; bytes and latency with skip on.

## Done when

- Phase 2: on the stepping-link harness run, the controller run has no
  "receiver lagging" episodes where the fixed-quality run has them, and
  quality returns to the ceiling within 30 s of the link recovering.
- Phase 3: a release logs unchanged-strip share; a decision on phase 4 is
  written into docs/PERFORMANCE.md with the numbers.
- Phase 4 (if built): static scenes use under 10 % of their former
  bandwidth, and decoded frames are identical to the non-skip path.

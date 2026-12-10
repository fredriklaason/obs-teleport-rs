# Plans

Implementation plans for four features proposed on 2026-12-10. Each plan
starts with what the code did then, before any of it was built, corrects the proposal where the code
disagrees with it, and then lays out phases that can ship one at a time.
The hold-frame and audio buses plans are built, phases 1 and 2 of rate
control, and part A of auto mode; the rest is not. Two more plans were
added later the same day, lossy links and measured sync. Of lossy links,
the failover (phase 1, without coming back) and the field log of phase 0
are built; measured sync is not started.

| Plan | Ships first | Depends on |
|---|---|---|
| [Hold the last frame](hold-frame.md) | Never blank the source on a short disconnect | nothing |
| [Audio buses and return audio](audio-buses.md) | Docs for what already works, then an audio-only receiver source | nothing |
| [Rate control and strip skipping](rate-control.md) | `ReceiverReport` and an adaptive JPEG quality | nothing; strip skipping waits on data from its phase 0 |
| [Auto mode and the direct cable](auto-mode.md) | Plug-in direct cable over link-local addresses | `ReceiverReport` from rate control; hold-frame for codec switches |
| [A standby path and a loss-tolerant transport](lossy-links.md) | Fail over to another path in under 2 s, over TCP | nothing; the datagram transport waits on its phase 0 and shares the last-frame buffer with strip skipping |
| [Measured sync for the microphone and camera](sync-calibration.md) | A Sync Trim setting and a delay floor | nothing; measuring waits on its phase 0 |

Suggested order: hold-frame, audio buses phases 0–1, rate control phase 1,
auto mode, then strip skipping if its measurements justify it. Of the two
later plans, each one's phase 1 can go any time; their phase 0s are
measurements to start early, since the rest waits on them.

## Wire changes across the plans

All four keep the rule in docs/DESIGN.md §4: no protocol version bump for
an addition that is only sent to a peer that asked for it. A sender lists
what it can do as pseudo-codecs in its `Hello`, as receivers already list
`JpegStrips` (id 4). Allocate ids here so the plans do not collide:

| Id / type | Name | Direction | Plan |
|---|---|---|---|
| codec 5 | `Subscribe` capability (sender takes `Subscribe`) | S→R Hello | audio buses |
| codec 6 | `Reports` capability (sender takes `ReceiverReport`) | S→R Hello | rate control |
| codec 7 | `JpegStripSkip` capability (receiver takes skipped parts) | R→S Hello | rate control |
| codec 8 | `NoVideo` capability (sender sends no video) | S→R Hello | fixed receiver delay (built) |
| message 11 | `Subscribe { video, tracks }` | R→S | audio buses |
| message 12 | `ReceiverReport` | R→S | rate control, auto mode |
| message 13 | `StripResync` | R→S | rate control |
| codec 9 | `Datagrams` capability (sender takes a datagram flow) | S→R Hello | lossy links |
| message 14 | `FlowOpen { token }` | R→S, over TCP and as datagrams | lossy links |
| message 15 | `Piece` (one datagram of a part) | S→R, datagram | lossy links |
| message 16 | `Nack` | R→S, datagram | lossy links |
| `VideoPart` flag bit 1 | strip unchanged | S→R | rate control |

Senders list their one stream codec first in their Hello, then
capabilities (`crates/engine/src/sender.rs:901`), and receivers take the
first as the stream codec (`crates/engine/src/receiver.rs:1115`), so
capabilities must go after the stream codec, never first. Each addition gets a golden fixture
in `fixtures/proto/` and a line in docs/DESIGN.md §4.

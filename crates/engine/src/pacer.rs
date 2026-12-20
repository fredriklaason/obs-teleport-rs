//! Plays a receiver's video a fixed delay after capture, for an OBS async
//! source; its audio gets the same delay from the plugin. OBS-free: the plugin supplies the source and OBS's
//! render ticks through [`Output`].
//!
//! OBS paces a buffered async source from the first frame it gets
//! (`ready_async_frame` in libobs): that frame's lateness at the render tick
//! that takes it becomes every later frame's, and a tick that finds no new
//! frame queued stops OBS's clock for the source, adding a frame interval
//! for the rest of the connection. So the picture's delay differed per
//! connection (18–46 ms in real libobs) and could only grow, which no fixed
//! microphone Sync Offset on the receiving PC can follow; the sound kept its
//! own timing, so the picture trailed it by a different amount each time.
//!
//! Instead the source runs unbuffered, where OBS shows the newest frame it
//! holds at each render tick, and [`Pacer`] hands each frame over shortly
//! before the tick nearest its capture time plus the connection's delay
//! ([`display_tick`]). Audio is stamped with the same delay and handed to
//! OBS as it arrives: OBS holds a source's audio until its timestamp, while
//! audio handed over only when due would lose its place whenever OBS mixed a
//! 1024-sample window before the audio for all of it was there (its mixer
//! then moves the source a window later for good). Sound then trails
//! capture by exactly the delay, and the picture by the delay to within half
//! a frame interval early or half an interval and 3 ms late: a picture can
//! only change at a tick. [`Timing`] picks the delay once per connection,
//! from how late frames and sound arrive while it settles, and moves it
//! only when that changed for good: a move is itself a disturbance.

use std::collections::VecDeque;
// Only the dedicated unit test build replaces the worker's scheduler.
#[cfg(all(test, feature = "loom-tests"))]
use loom::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{Builder, JoinHandle},
};
use std::sync::PoisonError;
use std::time::Duration;
#[cfg(not(all(test, feature = "loom-tests")))]
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{Builder, JoinHandle},
};

use media::{FrameRef, OwnedFrame};
use proto::{ColorInfo, Transfer};

use crate::audio_timeline::{LEAD_CUSHION_NS, LEAD_MARGIN_NS};

/// Normal startup gives the clock estimate and hardware decoder time to
/// settle before measuring half a second of picture and sound together.
pub const SETTLE_NS: u64 = 1_000_000_000;
/// Frames arriving from this long into a connection count toward its delay.
const SAMPLE_FROM_NS: u64 = 500_000_000;
/// Frames needed before a delay is picked from them.
const MIN_SAMPLES: u32 = 10;
/// A warm clock and a decoder without inter-frame dependencies can skip
/// most of the wait. Leave out the first few frames on any new connection.
const EARLY_SAMPLE_NS: u64 = 100_000_000;
/// Keep the same half-second sample even on a shorter startup.
const SAMPLE_NS: u64 = SETTLE_NS - SAMPLE_FROM_NS;
/// Allow the queue to drain before measuring again after a startup burst.
const DRAIN_NS: u64 = 425_000_000;
/// Variations of a frame or two are ordinary jitter. A larger stall can
/// otherwise add hundreds of milliseconds for the whole connection.
const BURST_NS: u64 = 32_000_000;
/// Past this, a delay is picked from the frames there are, and an audio
/// track with no picture source to follow plays at capture time.
const GIVE_UP_NS: u64 = 3_000_000_000;
/// Time reserved for handing a frame to OBS when picking the delay.
const LEAD_NS: u64 = 4_000_000;
/// When a decoded frame is already available, use more of the gap
/// between ticks. A timed wait on macOS can return 6 ms late.
const READY_LEAD_NS: u64 = 8_000_000;
/// How much later than its nearest tick a frame may still take the tick
/// after its predecessor's, so timing jitter near the halfway point between
/// ticks does not put two frames on one tick and none on the next. Only
/// ever later: a frame never shows earlier than its nearest tick, so the
/// delay needs no room for it.
const STICK_NS: u64 = 3_000_000;
/// Headroom above the latest frame seen while settling.
const MARGIN_NS: u64 = 2_000_000;
/// Delays are whole milliseconds. Multiples of 5 ms put connections over
/// the same path on the same delay, but cost up to 5 ms on every one, and
/// rounding the sound's need up that far put the audio lead's cushion on
/// top. The microphone and camera lined up with a source follow its delay
/// whatever it is.
const STEP_NS: u64 = 1_000_000;
/// Audio packets needed before their lateness counts toward the delay.
const MIN_AUDIO_SAMPLES: u32 = 5;
/// The latest audio packet sets the sound's need unless it came this much
/// later than the second latest: then it was held up once, and the second
/// latest does. The audio lead steps up when the latest packet of a
/// second, plus its cushion, wants 1 ms more, so the second latest alone
/// left it stepping on some connections.
const AUDIO_OUTLIER_NS: u64 = 10_000_000;
/// Room for sound over the fastest packet sampled while the connection
/// settles. Half a second of packets says little about how late sound can
/// come later: on the same link, a packet that waits behind a frame's bytes
/// or a busier moment comes 10 ms later than the rest, and with only the
/// latest packet sampled and 5 ms over it, such packets missed OBS's mix
/// (one 21.3 ms window of silence each) where 1.8.8, picking from the
/// picture alone, had room. On a busy link the latest packet sampled is
/// that late already, and this costs nothing.
const AUDIO_JITTER_NS: u64 = 10_000_000;
/// Frames sampled while the connection settles that are kept to pick the
/// delay from.
const MAX_SETTLE_SAMPLES: usize = 512;
/// Sound that keeps arriving too late after the delay was picked: the
/// audio lead ([`Playout`](crate::audio_timeline::Playout)) steps in
/// again within this long of the last time it let go, or stays in for
/// [`SOUND_LASTING_NS`]. The delay then rises to cover the lead, as for a
/// level shift of the picture: one move instead of the sound stepping in
/// and out (a click, and the sound behind the picture each time).
const SOUND_AGAIN_NS: u64 = 60_000_000_000;
const SOUND_LASTING_NS: u64 = 10_000_000_000;
/// Once the delay is known, frames are judged over spans this long: the
/// delay the second latest frame of each span would have needed.
const SPAN_NS: u64 = 500_000_000;
/// A span is late when it needed more than this beyond the delay: more
/// than the [`STICK_NS`] a frame may come late and still keep its place
/// in the sequence of ticks. A frame a little later than that shows a tick
/// late once, which no one sees; moving the delay is a disturbance (OBS
/// places the sound afresh, the lined-up microphone and camera move).
const RAISE_MARGIN_NS: u64 = 5_000_000;
/// The delay follows a level shift, every frame later by about the same
/// amount from then on (OBS's raw output taking over from Faster Frame
/// Capture, about 15 ms), after this many late spans in a row (3 s) whose
/// needs agree within [`SHIFT_AGREE_NS`] and lie no more than
/// [`SHIFT_MAX_NS`] above the delay. A stall (a loading screen, a busy
/// receiver, a link hiccup) is shorter, larger or uneven, and is left to
/// the pacer: its frames are shown late or replaced.
const SHIFT_SPANS: usize = 6;
const SHIFT_AGREE_NS: u64 = 6_000_000;
const SHIFT_MAX_NS: u64 = 30_000_000;
/// Any other lateness moves the delay only once every span for this many
/// in a row (10 s) was late: a link or a sender that got slower and
/// jumpier for good.
const LASTING_SPANS: usize = 20;
/// Rises stop here, as the A/V re-sync does: past it, frames are shown
/// late or replaced rather than the picture and sound held further back.
const MAX_RAISE_NS: u64 = MAX_AV_SYNC_DELAY_NS;
/// A raised delay comes back down after a clean stretch this long, doubled
/// for each time it came down since the delay last stayed put for
/// [`FORGET_AFTER_NS`], up to [`LOWER_AFTER_MAX_NS`]: a cause that comes and
/// goes keeps the delay up rather than moving it each time.
const LOWER_AFTER_NS: u64 = 60_000_000_000;
const LOWER_AFTER_MAX_NS: u64 = 480_000_000_000;
/// A span is clean when it needed at least this much less than the delay.
/// A clean stretch goes on across late spans in runs shorter than
/// [`SHIFT_SPANS`] (stalls, which the delay does not follow either), and
/// the delay comes down to the most its clean spans needed.
const LOWER_MARGIN_NS: u64 = 10_000_000;
/// How often the delay came down is forgotten once it stayed put this long
/// with no span needing more than it would come down to: whatever moved it
/// before has not come back.
const FORGET_AFTER_NS: u64 = 1_800_000_000_000;
/// However conditions change, the delay moves (rises or comes down, for
/// late frames or sound) at most [`MOVES_BURST`] times at first and once
/// more per [`MOVE_EVERY_NS`] after that: no more than 3 + n moves in any
/// n times 20 minutes. A move that has to wait for its turn happens once
/// the turn comes, if it is still needed. The A/V re-sync to the sender's
/// audio buffering is not counted: it has its own hysteresis.
pub const MOVES_BURST: u32 = 3;
pub const MOVE_EVERY_NS: u64 = 1_200_000_000_000;
/// A/V re-sync to the sender's audio buffering moves the picture in
/// steps of this.
const AV_SYNC_STEP_NS: u64 = 5_000_000;
/// Longest delay picked. A LAN delivers in tens of milliseconds; a frame
/// seconds late while the connection settles is a clock step (a sender's
/// timestamps restarting), and locking it in would hold every frame and
/// its sound that long for the whole connection.
const MAX_DELAY_NS: u64 = 1_000_000_000;
/// Maximum automatic video playback delay when syncing video to persistent
/// sender audio buffering. Beyond this, audio keeps adapting independently so
/// a runaway OBS buffering ratchet never queues unbounded frames or over-delays
/// synced local devices.
pub const MAX_AV_SYNC_DELAY_NS: u64 = 250_000_000;
/// Persistent elevated audio delay must hold this long before video delay
/// raises to re-sync A/V, avoiding video jumps on transient bursts.
const AV_SYNC_UP_NS: u64 = 2_000_000_000;
/// Lower audio delay requirement must hold this long before video delay steps
/// back down toward the connection's base video delay.
const AV_SYNC_DOWN_NS: u64 = 4_000_000_000;
/// Minimum difference before changing video delay for A/V sync.
const AV_SYNC_HYSTERESIS_NS: u64 = 10_000_000;
/// Interval assumed while OBS has no video.
pub const DEFAULT_INTERVAL_NS: u64 = 16_666_667;
/// A slow start can require more than eight queued frames when the path
/// recovers. Bound memory, and preserve the next release under pressure.
const MAX_QUEUE_BYTES: usize = 192 << 20;
const MAX_QUEUED_FRAMES: usize = 240;

/// The delay for a connection whose frames arrived up to `late_max` after
/// capture, with render ticks `interval` apart. A frame plays at a tick at
/// most half an interval before its due time. Leave `LEAD_NS` to
/// hand it over, capped at half an interval.
pub fn pick_delay(late_max: u64, interval: u64) -> u64 {
    let lead = LEAD_NS.min(interval / 2);
    let need = late_max
        .saturating_add(interval / 2 + lead + MARGIN_NS)
        .min(MAX_DELAY_NS);
    need.div_ceil(STEP_NS) * STEP_NS
}

/// The delay that lets sound handed over `fastest` to `latest` after
/// capture, less how far behind now OBS mixes, reach OBS's mixer in time:
/// the room the audio [`Lead`](crate::audio_timeline::Lead) would leave, so
/// it never has to step in later, over the latest packet or
/// [`AUDIO_JITTER_NS`] over the fastest, whichever is later. In whole
/// steps, as the picture's.
pub fn pick_audio_delay(fastest: u64, latest: u64) -> u64 {
    let need = audio_needed(fastest, latest).min(MAX_DELAY_NS);
    need.div_ceil(STEP_NS) * STEP_NS
}

fn audio_needed(fastest: u64, latest: u64) -> u64 {
    latest
        .max(fastest.saturating_add(AUDIO_JITTER_NS))
        .saturating_add(LEAD_MARGIN_NS + LEAD_CUSHION_NS)
}

/// Minimum delay when the sending OBS confirms extra audio buffering.
/// The sender reports its shortest capture-to-send time. Leave the same
/// room for later callbacks as at normal startup. Otherwise the sound
/// keeps raising the delay, releasing its lead as the picture catches
/// up, then needing it again when the picture drops back to the minimum.
/// The receiver's own mixer lag already gives packets time to arrive.
pub fn buffered_audio_floor(hold: u64, mixer_lag: u64) -> u64 {
    audio_needed(hold, hold).saturating_sub(mixer_lag)
}

/// The render tick to show a frame due at `due`: the one after `previous`
/// (the tick picked for the frame before) when that is no more than half an
/// interval before `due` and no more than half an interval plus
/// `STICK_NS` after it, else the nearest. `ticks` is the latest tick and
/// the interval; `None` without video, when the frame is shown at `due`.
pub fn display_tick(due: u64, ticks: Option<(u64, u64)>, previous: Option<u64>) -> u64 {
    let Some((last, interval)) = ticks else {
        return due;
    };
    if let Some(previous) = previous {
        let next = previous + interval;
        let earliest = due.saturating_sub(interval / 2);
        if (earliest..=due + interval / 2 + STICK_NS).contains(&next) {
            return next;
        }
    }
    let offset = i128::from(due) - i128::from(last);
    let interval_i = i128::from(interval);
    // Round to the nearest tick, halves up.
    let n = (offset + interval_i / 2).div_euclid(interval_i);
    (i128::from(last) + n * interval_i).max(0) as u64
}

/// Hand a ready frame to OBS up to [`READY_LEAD_NS`] early, never
/// closer to the previous tick than to this one. A frame decoded
/// later goes straight through. Neither changes the chosen tick.
fn release_for(tick: u64, ticks: Option<(u64, u64)>) -> u64 {
    let lead = ticks.map_or(LEAD_NS, |(_, interval)| READY_LEAD_NS.min(interval / 2));
    tick.saturating_sub(lead)
}

/// What a connection's delay follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Basis {
    /// "Show frames as soon as they arrive": no delay, nothing held.
    Immediate,
    /// A source with a picture: the delay comes from its own frames.
    Picture,
    /// An audio track alone: the delay of the picture source of the same
    /// sender, when one has picked it (`Some`).
    Follow(Option<u64>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Startup {
    #[default]
    Normal,
    Quick,
    Takeover,
    Retry(u64),
}

impl Startup {
    /// Offset from the first packet. A retry never moves the give-up time.
    fn sample_from(self) -> u64 {
        match self {
            Self::Normal => SAMPLE_FROM_NS,
            Self::Quick | Self::Takeover => EARLY_SAMPLE_NS,
            Self::Retry(from) => from,
        }
    }
}

/// One connection's delay: unknown while the connection settles, then
/// covers how late both its frames and its sound arrived (`base_delay`),
/// follows a lasting change in how late they arrive, and, if sender audio
/// buffering stays persistently higher, raises smoothly (up to
/// [`MAX_AV_SYNC_DELAY_NS`]) to keep picture and sound in sync, stepping
/// back down to `base_delay` if buffering clears. Media arriving before it
/// is known is dropped.
#[derive(Debug, Default)]
pub struct Timing {
    /// When the connection's first media arrived.
    start: Option<u64>,
    /// The two latest arrivals after capture among the frames sampled, and
    /// up to [`MAX_SETTLE_SAMPLES`] of them all.
    late_max: u64,
    late_second: u64,
    samples: u32,
    lates: Vec<u64>,
    /// The same for the sound sampled ([`Timing::audio_arrived`]), less how
    /// far behind now OBS mixed, and its fastest.
    audio_max: u64,
    audio_second: u64,
    audio_min: Option<u64>,
    audio_samples: u32,
    /// What the picture and the sound each needed when the delay was picked.
    picked_from: Option<(u64, u64)>,
    /// Delay picked when the connection settled, moved since if frames or
    /// sound arrived later or earlier for good.
    base_delay: Option<u64>,
    /// Active playback delay (`>= base_delay` when synced to persistent audio).
    delay: Option<u64>,
    /// Frames arriving too late for `base_delay` since it was picked.
    late: LateFrames,
    /// Times `base_delay` rose for late frames or sound, and came back
    /// down; and of the rises, those for sound.
    raises: u32,
    lowers: u32,
    sound_raises: u32,
    /// What the sound needed since the delay was picked: a floor to come
    /// down to, as what it needed at settle is.
    sound_floor: u64,
    /// The audio lead in now: since when, and the most it was.
    lead_in: Option<(u64, u64)>,
    /// When the audio lead last let go, and the most it was then.
    lead_out: Option<(u64, u64)>,
    /// Audio delay floor observed during initial settle (from sender telemetry),
    /// so a connection to an already-buffered sender starts in sync.
    settle_audio_floor: u64,
    /// Pending upward A/V sync step: `(since_ns, min_target_ns)`.
    av_up: Option<(u64, u64)>,
    /// Pending downward A/V sync step: `(since_ns, max_target_ns)`.
    av_down: Option<(u64, u64)>,
    startup: Startup,
}

/// Watches how late frames arrive once the delay is known, over spans of
/// [`SPAN_NS`]: the delay the second latest frame of each span would have
/// needed. Decides when the delay moves, and keeps the count of moves
/// within [`MOVES_BURST`] and [`MOVE_EVERY_NS`].
#[derive(Debug, Default)]
struct LateFrames {
    /// When the span under way began; `None` before its first frame.
    from: Option<u64>,
    most: u64,
    second: u64,
    /// What each finished span needed, newest last, at most
    /// [`LASTING_SPANS`].
    spans: VecDeque<u64>,
    /// The clean stretch under way.
    clean: Option<Clean>,
    /// Times the delay came down since it last stayed put for
    /// [`FORGET_AFTER_NS`], and when a span last needed more than the floor.
    lowered: u32,
    needed_at: Option<u64>,
    budget: Budget,
}

/// Spans clean enough for the delay to come down, since `since`: the most
/// one of them needed, and how many late spans in a row came last.
#[derive(Debug)]
struct Clean {
    since: u64,
    most: u64,
    run: usize,
}

/// How many more times the delay may move: [`MOVES_BURST`], each move
/// earned back [`MOVE_EVERY_NS`] after the one before it was.
#[derive(Debug, Default)]
struct Budget {
    /// Moves spent and not yet earned back.
    spent: u32,
    /// Since when the oldest move not yet earned back has been earning.
    since: u64,
    /// When the delay last moved.
    last: Option<u64>,
}

impl Budget {
    fn can_move(&mut self, now: u64) -> bool {
        if self.spent > 0 {
            let earned = now.saturating_sub(self.since) / MOVE_EVERY_NS;
            let earned = earned.min(u64::from(self.spent));
            self.spent -= earned as u32;
            self.since += earned * MOVE_EVERY_NS;
        }
        self.spent < MOVES_BURST
    }

    fn spend(&mut self, now: u64) {
        if self.spent == 0 {
            self.since = now;
        }
        self.spent += 1;
        self.last = Some(now);
    }
}

/// What [`LateFrames`] makes of a span.
#[derive(Debug, PartialEq, Eq)]
enum Move {
    Raise(u64),
    Lower(u64),
}

impl LateFrames {
    /// A frame `late` after capture arrived at `now`, with the delay at
    /// `base` and never to go under `floor` (what the picture and sound
    /// needed when it was picked, or the sound since).
    ///
    /// Rises on a level shift ([`SHIFT_SPANS`]) to the most those spans
    /// needed, or after [`LASTING_SPANS`] late spans to the second most, at
    /// most [`MAX_RAISE_NS`]. Comes down, not below `floor`, after a clean
    /// stretch of [`LOWER_AFTER_NS`] (doubled per recent lowering, see
    /// [`LOWER_MARGIN_NS`]), to the most its clean spans needed. Either
    /// only within the [`Budget`].
    fn add(&mut self, now: u64, late: u64, base: u64, floor: u64, interval: u64) -> Option<Move> {
        let from = *self.from.get_or_insert(now);
        let mut moved = None;
        if now.saturating_sub(from) >= SPAN_NS {
            // A span with fewer than two frames has no second latest:
            // nothing kept arriving.
            let needed = if self.second > 0 {
                pick_delay(self.second, interval)
            } else {
                0
            };
            self.spans.push_back(needed);
            if self.spans.len() > LASTING_SPANS {
                self.spans.pop_front();
            }
            if needed > floor + RAISE_MARGIN_NS {
                self.needed_at = Some(now);
            }
            if self
                .budget
                .last
                .max(self.needed_at)
                .is_some_and(|last| now.saturating_sub(last) >= FORGET_AFTER_NS)
            {
                self.lowered = 0;
            }
            let late_for = |n: &u64| *n > base + RAISE_MARGIN_NS;
            let recent = self.spans.iter().rev().take(SHIFT_SPANS);
            let (least, most) = recent
                .clone()
                .fold((u64::MAX, 0), |(l, m), &n| (l.min(n), m.max(n)));
            let shift = self.spans.len() >= SHIFT_SPANS
                && recent.clone().all(late_for)
                && most - least <= SHIFT_AGREE_NS
                && least - base <= SHIFT_MAX_NS;
            let lasting = self.spans.len() == LASTING_SPANS && self.spans.iter().all(late_for);
            if shift || lasting {
                self.clean = None;
                let to = if shift {
                    most
                } else {
                    let mut needs: Vec<u64> = self.spans.iter().copied().collect();
                    needs.sort_unstable();
                    needs[needs.len() - 2]
                };
                let to = to.min(MAX_RAISE_NS.max(base));
                if to > base && self.budget.can_move(now) {
                    self.budget.spend(now);
                    self.spans.clear();
                    moved = Some(Move::Raise(to));
                }
            } else if base <= floor {
                self.clean = None;
            } else if needed + LOWER_MARGIN_NS <= base {
                let clean = self.clean.get_or_insert(Clean {
                    since: from,
                    most: 0,
                    run: 0,
                });
                clean.most = clean.most.max(needed);
                clean.run = 0;
                let wait = LOWER_AFTER_NS
                    .saturating_mul(1 << self.lowered.min(16))
                    .min(LOWER_AFTER_MAX_NS);
                if now.saturating_sub(clean.since) >= wait && self.budget.can_move(now) {
                    moved = Some(Move::Lower(clean.most.max(floor)));
                    self.clean = None;
                    self.spans.clear();
                    self.lowered += 1;
                    self.budget.spend(now);
                }
            } else if let Some(clean) = &mut self.clean {
                clean.run += 1;
                if clean.run >= SHIFT_SPANS {
                    self.clean = None;
                }
            }
            self.from = Some(now);
            self.most = 0;
            self.second = 0;
        }
        if late > self.most {
            self.second = self.most;
            self.most = late;
        } else {
            self.second = self.second.max(late);
        }
        moved
    }
}

fn round_av_step(ns: u64) -> u64 {
    ns.div_ceil(AV_SYNC_STEP_NS) * AV_SYNC_STEP_NS
}

impl Timing {
    /// A new connection: forget the old one's delay.
    pub fn reset(&mut self) {
        *self = Timing::default();
    }

    /// On JPEG there is no hardware decoder to catch up. If the first
    /// round trip bounds the clock error to one millisecond (half the
    /// round trip), start sampling after just the initial frames.
    pub fn reset_jpeg(&mut self, first_rtt_ns: Option<u64>) {
        self.reset();
        if first_rtt_ns.is_some_and(|rtt| rtt <= 2_000_000) {
            self.startup = Startup::Quick;
        }
    }

    /// A new connection that took over from another to the same sender
    /// when that one's path went quiet (docs/DESIGN.md §5): forget the old
    /// one's delay, and pick the new one from `MIN_SAMPLES` frames from
    /// `EARLY_SAMPLE_NS` in, without waiting for [`SETTLE_NS`].
    /// The receiver kept its clock estimate of the sender across the move,
    /// so there is little to settle, and the picture is frozen until the
    /// delay is picked.
    pub fn took_over(&mut self) {
        *self = Timing {
            startup: Startup::Takeover,
            ..Timing::default()
        };
    }

    pub fn delay(&self) -> Option<u64> {
        self.delay
    }

    /// The connection's delay for its picture and sound (moved since if
    /// frames or sound arrived later or earlier for good), before any A/V
    /// sync raise.
    pub fn base_delay(&self) -> Option<u64> {
        self.base_delay
    }

    /// Aligns a buffered picture source's delay with a persistent audio delay
    /// (`audio_needed_ns`, from adaptive playout or sender audio telemetry).
    ///
    /// During initial settle, raises the initial picked delay up to
    /// [`MAX_AV_SYNC_DELAY_NS`] so an already-buffered sender starts in sync.
    /// Once settled, raises after [`AV_SYNC_UP_NS`] of continuous elevation
    /// and steps back down toward `base_delay` after [`AV_SYNC_DOWN_NS`].
    /// Immediate and audio-only sources are left untouched.
    pub fn sync_audio(&mut self, now: u64, basis: Basis, audio_needed_ns: u64) -> Option<u64> {
        if basis != Basis::Picture {
            return self.delay;
        }
        let Some(current) = self.delay else {
            if audio_needed_ns > 0 {
                self.settle_audio_floor = self
                    .settle_audio_floor
                    .max(round_av_step(audio_needed_ns).min(MAX_AV_SYNC_DELAY_NS));
            }
            return None;
        };
        let base = self.base_delay.unwrap_or(current);
        let cap = MAX_AV_SYNC_DELAY_NS.max(base);
        let wanted = round_av_step(audio_needed_ns).clamp(base, cap);
        if wanted >= current.saturating_add(AV_SYNC_HYSTERESIS_NS) {
            self.av_down = None;
            match &mut self.av_up {
                Some((since, min_target)) => {
                    *min_target = (*min_target).min(wanted);
                    if now.saturating_sub(*since) >= AV_SYNC_UP_NS {
                        self.delay = Some(*min_target);
                        self.av_up = None;
                    }
                }
                None => self.av_up = Some((now, wanted)),
            }
        } else {
            self.av_up = None;
            let lower = current > base
                && (wanted == base || wanted.saturating_add(AV_SYNC_HYSTERESIS_NS) <= current);
            if lower {
                match &mut self.av_down {
                    // A sender can drain several held packets at once.
                    // Once the hold clears, time the return to base from
                    // there. Otherwise the first draining packet alone can
                    // set an intermediate delay for another four seconds.
                    Some((_, high)) if wanted == base && *high > base => {
                        self.av_down = Some((now, base));
                    }
                    Some((since, max_target)) => {
                        *max_target = (*max_target).max(wanted);
                        if now.saturating_sub(*since) >= AV_SYNC_DOWN_NS {
                            self.delay = Some(*max_target);
                            self.av_down = None;
                        }
                    }
                    None => self.av_down = Some((now, wanted)),
                }
            } else {
                self.av_down = None;
            }
        }
        self.delay
    }

    /// A frame captured at `capture` reached the source at `now`. Returns
    /// the delay once it is known.
    ///
    /// Once it is, a picture source's delay follows a level shift in how
    /// late frames arrive (OBS's raw output taking over from Faster Frame
    /// Capture) within about 3 s, and other lasting lateness (a link or a
    /// sender that got slower) within about 10 s; a stall moves nothing.
    /// After a clean minute or more it comes back down, never below what the
    /// picture and sound needed. See [`SHIFT_SPANS`], [`LASTING_SPANS`],
    /// [`LOWER_AFTER_NS`] and [`MOVES_BURST`].
    pub fn video(&mut self, now: u64, capture: u64, basis: Basis, interval: u64) -> Option<u64> {
        let late = now.saturating_sub(capture);
        match (self.delay, self.base_delay) {
            (None, _) => {
                let start = *self.start.get_or_insert(now);
                let from = self.startup.sample_from();
                if now.saturating_sub(start) >= from {
                    if late > self.late_max {
                        self.late_second = self.late_max;
                        self.late_max = late;
                    } else {
                        self.late_second = self.late_second.max(late);
                    }
                    self.samples += 1;
                    if self.lates.len() < MAX_SETTLE_SAMPLES {
                        self.lates.push(late);
                    }
                }
            }
            (Some(delay), Some(base)) if basis == Basis::Picture && base > 0 => {
                match self.late.add(now, late, base, self.floor(base), interval) {
                    Some(Move::Raise(to)) => self.raise(to),
                    // An A/V re-sync above the old delay steps down on its own.
                    Some(Move::Lower(to)) => {
                        self.base_delay = Some(to);
                        if delay == base {
                            self.delay = Some(to);
                        }
                        self.lowers += 1;
                    }
                    None => {}
                }
            }
            _ => {}
        }
        self.decide(now, basis, interval)
    }

    /// Sound captured at `capture` reached the source at `now`, with OBS's
    /// mixer `mixer_lag` behind now. While the connection settles, a
    /// picture source picks a delay that covers it too, so its sound plays
    /// with the picture from the start instead of the audio lead stepping
    /// in seconds later. Call it only for a sender that reports its audio
    /// timing (`AudioTiming`) and no audio buffering in its OBS, before
    /// [`Timing::audio`]. Its share of the delay is capped at
    /// [`MAX_AV_SYNC_DELAY_NS`], as the A/V re-sync's is.
    pub fn audio_arrived(&mut self, now: u64, capture: u64, mixer_lag: u64) {
        if self.delay.is_some() {
            return;
        }
        let start = *self.start.get_or_insert(now);
        let from = self.startup.sample_from();
        if now.saturating_sub(start) < from {
            return;
        }
        let late = now.saturating_sub(capture).saturating_sub(mixer_lag);
        self.audio_min = Some(self.audio_min.map_or(late, |min| min.min(late)));
        if late > self.audio_max {
            self.audio_second = self.audio_max;
            self.audio_max = late;
        } else {
            self.audio_second = self.audio_second.max(late);
        }
        self.audio_samples += 1;
    }

    /// What the picture and the sound each needed when the delay was
    /// picked; the sound's is zero without enough of it sampled.
    pub fn picked_from(&self) -> Option<(u64, u64)> {
        self.picked_from
    }

    /// How many times the delay rose because frames or sound kept arriving
    /// too late.
    pub fn raises(&self) -> u32 {
        self.raises
    }

    /// How many of those rises were for sound ([`Timing::audio_lead`]).
    pub fn sound_raises(&self) -> u32 {
        self.sound_raises
    }

    /// The least the delay comes back down to: what the picture and the
    /// sound needed when it was picked, and the sound since.
    fn floor(&self, base: u64) -> u64 {
        self.picked_from
            .map_or(base, |(picture, sound)| picture.max(sound))
            .max(self.sound_floor)
    }

    fn raise(&mut self, to: u64) {
        let delay = self.delay.unwrap_or(to);
        self.base_delay = Some(to);
        self.delay = Some(delay.max(to));
        self.raises += 1;
    }

    /// The audio lead a buffered picture source's sound played with at
    /// `now`: `Some` while [`Playout`](crate::audio_timeline::Playout) plays
    /// its sound later than the delay, because it kept arriving too late
    /// for it. Call it after each packet, for a sender that reports its
    /// audio timing and no audio buffering in its OBS (that is the A/V
    /// re-sync's).
    ///
    /// The lead stepping in once is left to it: a stall. Stepping in again
    /// within [`SOUND_AGAIN_NS`] of letting go, or staying in for
    /// [`SOUND_LASTING_NS`], raises the delay to the most it was, as a
    /// level shift of the picture does, within the same count of moves;
    /// the delay then never comes back down below it.
    pub fn audio_lead(&mut self, now: u64, basis: Basis, lead: Option<u64>) {
        let (Some(base), Basis::Picture) = (self.base_delay, basis) else {
            return;
        };
        if base == 0 {
            return;
        }
        let lead = lead.filter(|&lead| lead > base);
        let wanted = match (lead, self.lead_in) {
            (Some(lead), None) => {
                self.lead_in = Some((now, lead));
                let again = self
                    .lead_out
                    .filter(|&(out, _)| now.saturating_sub(out) <= SOUND_AGAIN_NS);
                again.map(|(_, most)| most.max(lead))
            }
            (Some(lead), Some((since, most))) => {
                let most = most.max(lead);
                self.lead_in = Some((since, most));
                (now.saturating_sub(since) >= SOUND_LASTING_NS).then_some(most)
            }
            (None, Some((_, most))) => {
                self.lead_in = None;
                self.lead_out = Some((now, most));
                None
            }
            (None, None) => None,
        };
        let Some(wanted) = wanted else {
            return;
        };
        let to = (wanted.div_ceil(STEP_NS) * STEP_NS).min(MAX_RAISE_NS.max(base));
        if to > base && self.late.budget.can_move(now) {
            self.late.budget.spend(now);
            self.sound_floor = to;
            self.raise(to);
            self.sound_raises += 1;
            self.lead_in = None;
            self.lead_out = None;
        }
    }

    /// How late the frames sampled while settling came, for the delay: the
    /// second latest (one frame held up once, a thread scheduled late, would
    /// otherwise set the delay for good), and half as much again as it lies
    /// above the median. Half a second of frames undersamples a jumpy
    /// link's tail; its spans would later need more than the second latest
    /// and move the delay. A steady link's frames lie close to their median,
    /// and this adds next to nothing.
    fn settle_late(&self) -> u64 {
        let mut lates = self.lates.clone();
        let mid = lates.len() / 2;
        let median = match lates.is_empty() {
            true => self.late_second,
            false => *lates.select_nth_unstable(mid).1,
        };
        self.late_second + self.late_second.saturating_sub(median) / 2
    }

    /// How many times a raised delay came back down.
    pub fn lowers(&self) -> u32 {
        self.lowers
    }

    /// Audio reached the source at `now`. Returns the delay once it is known.
    pub fn audio(&mut self, now: u64, basis: Basis, interval: u64) -> Option<u64> {
        if self.delay.is_none() {
            self.start.get_or_insert(now);
        }
        self.decide(now, basis, interval)
    }

    // One late frame or packet already falls out of the estimate. Look
    // for several, relative to this connection's own fastest arrival.
    fn startup_burst(&self) -> bool {
        (self.late_second > BURST_NS
            && self
                .lates
                .iter()
                .any(|&late| self.late_second.saturating_sub(late) > BURST_NS))
            || (self.audio_samples >= MIN_AUDIO_SAMPLES
                && self
                    .audio_min
                    .is_some_and(|min| self.audio_second.saturating_sub(min) > BURST_NS))
    }

    fn decide(&mut self, now: u64, basis: Basis, interval: u64) -> Option<u64> {
        // A track follows the picture's delay even after taking one: the
        // picture source picks again when it reconnects or "Show frames as
        // soon as they arrive" changes, and the track must move with it.
        if let (Basis::Follow(Some(delay)), Some(_)) = (basis, self.delay) {
            self.delay = Some(delay);
        }
        if self.delay.is_some() {
            return self.delay;
        }
        let elapsed = now.saturating_sub(self.start.unwrap_or(now));
        // Retry at most once. Keep the sender's reported hold, and leave
        // failover and immediate playback on their short paths.
        if basis == Basis::Picture
            && matches!(self.startup, Startup::Normal | Startup::Quick)
            && elapsed < GIVE_UP_NS - DRAIN_NS - SAMPLE_NS
            && self.startup_burst()
        {
            *self = Self {
                start: self.start,
                startup: Startup::Retry(elapsed + DRAIN_NS),
                settle_audio_floor: self.settle_audio_floor,
                ..Self::default()
            };
            return None;
        }
        let takeover = self.startup == Startup::Takeover;
        let picked = match basis {
            Basis::Immediate => Some(0),
            Basis::Picture if takeover && self.samples >= MIN_SAMPLES => {
                Some(pick_delay(self.settle_late(), interval))
            }
            // The picture source's delay so far; it picks again on its own
            // move, and the track follows.
            Basis::Follow(Some(delay)) if takeover => Some(delay),
            _ if elapsed < self.startup.sample_from() + SAMPLE_NS => None,
            Basis::Picture if self.samples >= MIN_SAMPLES => {
                Some(pick_delay(self.settle_late(), interval))
            }
            Basis::Picture if elapsed >= GIVE_UP_NS && self.samples > 0 => {
                Some(pick_delay(self.late_max, interval))
            }
            // No usable sample, even if a single frame arrived before sampling.
            Basis::Picture if elapsed >= GIVE_UP_NS => Some(0),
            Basis::Picture => None,
            Basis::Follow(Some(delay)) => Some(delay),
            Basis::Follow(None) if elapsed >= GIVE_UP_NS => Some(0),
            Basis::Follow(None) => None,
        };
        if let Some(picture) = picked {
            // The sound's need, only for a picture that has one: a sender
            // with no frames to measure plays at once.
            let sound = if basis == Basis::Picture
                && picture > 0
                && self.audio_samples >= MIN_AUDIO_SAMPLES
            {
                let late = if self.audio_max - self.audio_second > AUDIO_OUTLIER_NS {
                    self.audio_second
                } else {
                    self.audio_max
                };
                let fastest = self.audio_min.unwrap_or(late);
                pick_audio_delay(fastest, late).min(MAX_AV_SYNC_DELAY_NS)
            } else {
                0
            };
            self.picked_from = Some((picture, sound));
            let base = picture.max(sound);
            self.base_delay = Some(base);
            let initial = if basis == Basis::Picture && base > 0 && self.settle_audio_floor > base {
                self.settle_audio_floor.min(MAX_AV_SYNC_DELAY_NS.max(base))
            } else {
                base
            };
            self.delay = Some(initial);
        }
        self.delay
    }
}

/// Where the pacer hands frames: the OBS source, or a test's recorder.
pub trait Output: Send + Sync + 'static {
    fn video(&self, frame: &FrameRef<'_>, timestamp: u64, color: &ColorInfo, transfer: Transfer);
    /// Stop showing anything.
    fn clear(&self);
    /// When the host's latest render tick was due and the interval between
    /// ticks, on [`clock::now`](crate::clock::now)'s clock; `None` without
    /// video.
    fn ticks(&self) -> Option<(u64, u64)>;
    fn now(&self) -> u64;
}

struct Frame {
    release: u64,
    timestamp: u64,
    frame: OwnedFrame,
    color: ColorInfo,
    transfer: Transfer,
}

/// Counts for the lifetime of a video source. Depth is instantaneous.
#[derive(Clone, Copy, Default, Debug)]
pub struct Playback {
    pub queued: u64,
    pub dropped: u64,
    pub depth: usize,
}

#[derive(Default)]
struct Queue {
    playback: Playback,
    frames: VecDeque<Frame>,
    bytes: usize,
    /// Emptied frames, refilled by the next pushes.
    spare: Vec<OwnedFrame>,
    /// The tick picked for the latest frame.
    last_tick: Option<u64>,
    /// Bumped by [`Pacer::clear`]; media taken before it is not shown.
    epoch: u64,
    stop: bool,
}

impl Queue {
    fn recycle(&mut self, frame: OwnedFrame) {
        if self.spare.len() < 2 {
            self.spare.push(frame);
        }
    }

    /// Takes the newest frame due at `now`: older ones would be replaced
    /// before OBS's next tick anyway.
    fn take_due(&mut self, now: u64) -> Option<Frame> {
        let mut frame = None;
        while self.frames.front().is_some_and(|f| f.release <= now) {
            let due = self.frames.pop_front().expect("front");
            self.bytes -= due.frame.allocated_bytes();
            if let Some(old) = frame.replace(due) {
                self.playback.dropped += 1;
                self.recycle(old.frame);
            }
        }
        frame
    }
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    /// Held while handing a frame to OBS, so [`Pacer::clear`] cannot slip a
    /// clear between taking a frame and showing it.
    handing: Mutex<()>,
    output: Box<dyn Output>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Holds a source's frames until they are due and hands it to OBS on a thread
/// of its own. Stopped by [`stop`](Self::stop) or on drop.
pub struct Pacer {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Pacer {
    pub fn new(output: impl Output) -> Pacer {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            handing: Mutex::new(()),
            output: Box::new(output),
        });
        let thread = Builder::new()
            .name("teleport-pacer".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    while std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&shared)))
                        .is_err()
                    {
                        log::error!("the video pacer stopped after a panic; starting it again");
                        if lock(&shared.queue).stop {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .inspect_err(|e| log::error!("could not start video pacer: {e}"))
            .ok();
        Pacer {
            shared,
            thread: Mutex::new(thread),
        }
    }

    /// Queues a copy of `frame` to show at the tick nearest `due`, stamped
    /// `due`. A frame already late goes at once.
    pub fn video(&self, frame: &FrameRef<'_>, due: u64, color: &ColorInfo, transfer: Transfer) {
        let mut owned = lock(&self.shared.queue).spare.pop().unwrap_or_default();
        owned.copy_from(frame);
        self.video_owned(&mut owned, due, color, transfer);
        if owned.format().is_some() {
            lock(&self.shared.queue).recycle(owned);
        }
    }

    pub fn playback(&self) -> Playback {
        let queue = lock(&self.shared.queue);
        Playback {
            depth: queue.frames.len(),
            ..queue.playback
        }
    }

    /// The decoder gives its pixels to the queue and gets a released
    /// buffer in exchange. A rejected frame stays with the decoder.
    pub fn video_owned(
        &self,
        frame: &mut OwnedFrame,
        due: u64,
        color: &ColorInfo,
        transfer: Transfer,
    ) {
        let ticks = self.shared.output.ticks();
        let mut queue = lock(&self.shared.queue);
        if queue.stop || frame.format().is_none() {
            return;
        }
        // Never evict a future head on every push: it could then never
        // reach its tick. A single oversized frame can still make progress.
        let bytes = frame.allocated_bytes();
        if !queue.frames.is_empty()
            && (queue.frames.len() >= MAX_QUEUED_FRAMES || queue.bytes + bytes > MAX_QUEUE_BYTES)
        {
            queue.playback.dropped += 1;
            return;
        }
        let owned = std::mem::replace(frame, queue.spare.pop().unwrap_or_default());
        queue.playback.queued += 1;
        queue.bytes += bytes;
        let tick = display_tick(due, ticks, queue.last_tick);
        queue.last_tick = Some(tick);
        let release = release_for(tick, ticks);
        // If playback delay stepped down, drop superseded older frames
        // scheduled past this newer frame's release so the queue stays
        // monotonic and catches up cleanly without stalling.
        while queue
            .frames
            .back()
            .is_some_and(|back| back.release > release)
        {
            let stale = queue.frames.pop_back().expect("checked back");
            queue.bytes -= stale.frame.allocated_bytes();
            queue.playback.dropped += 1;
            queue.recycle(stale.frame);
        }
        queue.frames.push_back(Frame {
            release,
            timestamp: due,
            frame: owned,
            color: color.clone(),
            transfer,
        });
        drop(queue);
        self.shared.wake.notify_one();
    }

    /// Cancel delayed pictures before switching to immediate playback.
    pub fn discard(&self) {
        self.reset(false);
    }

    /// Drops what is queued and clears the source.
    pub fn clear(&self) {
        self.reset(true);
    }

    fn reset(&self, clear: bool) {
        let handing = lock(&self.shared.handing);
        let mut queue = lock(&self.shared.queue);
        queue.epoch += 1;
        queue.last_tick = None;
        queue.bytes = 0;
        queue.playback.dropped += queue.frames.len() as u64;
        queue.frames.clear();
        drop(queue);
        if clear {
            self.shared.output.clear();
        }
        drop(handing);
    }

    /// Hands nothing more to OBS and joins the thread. Later pushes are
    /// ignored.
    pub fn stop(&self) {
        lock(&self.shared.queue).stop = true;
        self.shared.wake.notify_one();
        if let Some(thread) = lock(&self.thread).take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Pacer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(shared: &Shared) {
    let mut queue = lock(&shared.queue);
    loop {
        if queue.stop {
            return;
        }
        let now = shared.output.now();
        let Some(frame) = queue.take_due(now) else {
            queue = match queue.frames.front().map(|f| f.release) {
                Some(due) => {
                    let wait = Duration::from_nanos(due.saturating_sub(now).max(1));
                    shared
                        .wake
                        .wait_timeout(queue, wait)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => shared
                    .wake
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner),
            };
            continue;
        };
        let epoch = queue.epoch;
        drop(queue);
        {
            let _handing = lock(&shared.handing);
            if lock(&shared.queue).epoch == epoch
                && let Some(view) = frame.frame.as_frame_ref()
            {
                shared
                    .output
                    .video(&view, frame.timestamp, &frame.color, frame.transfer);
            }
        }
        queue = lock(&shared.queue);
        queue.recycle(frame.frame);
    }
}

#[cfg(all(test, feature = "loom-tests"))]
mod schedules;

#[cfg(all(test, not(feature = "loom-tests")))]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const T: u64 = 16_666_667;

    #[test]
    fn a_delay_covers_the_latest_frame_half_a_tick_and_the_lead_in_whole_steps() {
        // 6.6 + 8.3 + 4 + 2 = 20.9 → 21.
        assert_eq!(pick_delay(6_600_000, T), 21 * MS);
        // 4 + 8.3 + 4 + 2 = 18.3 → 19.
        assert_eq!(pick_delay(4 * MS, T), 19 * MS);
        // Sound: the latest packet, 27, + the lead's 3 ms margin and 2 ms
        // cushion...
        assert_eq!(pick_audio_delay(15 * MS, 27 * MS), 32 * MS);
        assert_eq!(pick_audio_delay(15 * MS, 27 * MS + 1), 33 * MS);
        // ...or 10 ms over the fastest, when that is later.
        assert_eq!(pick_audio_delay(24 * MS, 26 * MS), 39 * MS);
        assert_eq!(pick_audio_delay(27 * MS, 27 * MS), 42 * MS);
    }

    #[test]
    fn a_frame_shows_at_the_tick_nearest_its_due_time() {
        let ticks = Some((1_000 * MS, T));
        // Due 3 ms after a tick: that tick.
        assert_eq!(display_tick(1_003 * MS, ticks, None), 1_000 * MS);
        // Due 10 ms after a tick: the next one.
        assert_eq!(display_tick(1_010 * MS, ticks, None), 1_000 * MS + T);
        // Due before the latest tick, on the grid behind it.
        assert_eq!(display_tick(1_000 * MS - T, ticks, None), 1_000 * MS - T);
        // No video: at the due time.
        assert_eq!(display_tick(50 * MS, None, None), 50 * MS);
        assert_eq!(release_for(1_000 * MS, ticks), 992 * MS);
    }

    #[test]
    fn ready_frames_have_time_for_a_late_wake_without_raising_the_delay() {
        let tick = 1_000 * MS;
        let release = release_for(tick, Some((tick - T, T)));
        // On macOS the pacer sometimes woke 6 ms late. Even allowing
        // another millisecond for OBS to copy the frame, it should make
        // its tick, without moving that tick or its sound any later.
        assert!(release + 7 * MS < tick);
        assert_eq!(pick_delay(4 * MS, T), 19 * MS);
        for fps in [24, 30, 60, 120, 144, 240] {
            let interval = 1_000 * MS / fps;
            let at = release_for(tick, Some((tick - interval, interval)));
            assert!((tick - interval / 2..tick).contains(&at));
            assert!(tick - at <= 8 * MS);
        }
        assert_eq!(release_for(tick, None), tick - 4 * MS);
    }

    #[test]
    fn frames_near_the_halfway_point_keep_to_consecutive_ticks() {
        let ticks = Some((0, T));
        // 60 fps frames due just either side of halfway between ticks, as
        // jitter puts them: each still takes the tick after the last.
        let mut previous = None;
        let mut picked = Vec::new();
        for (i, jitter) in [400_000i64, -300_000, 500_000, -200_000, 100_000]
            .iter()
            .enumerate()
        {
            let due = (10 * T + i as u64 * T + T / 2).saturating_add_signed(*jitter);
            let tick = display_tick(due, ticks, previous);
            previous = Some(tick);
            picked.push(tick / T);
        }
        assert_eq!(picked, [11, 12, 13, 14, 15]);
        // Starting just before halfway, the first frame takes the earlier
        // tick; at most one tick then repeats its frame before the rest
        // keep to the later ticks, never earlier than their nearest.
        let mut previous = None;
        let mut picked = Vec::new();
        for (i, jitter) in [-300_000i64, 400_000, -200_000, 500_000, -100_000]
            .iter()
            .enumerate()
        {
            let due = (10 * T + i as u64 * T + T / 2).saturating_add_signed(*jitter);
            let tick = display_tick(due, ticks, previous);
            assert!(
                tick + T / 2 >= due,
                "{tick} shows before {due}'s nearest tick"
            );
            previous = Some(tick);
            picked.push(tick / T);
        }
        assert_eq!(picked, [10, 12, 13, 14, 15]);
        // A frame far from the next tick (a gap in the stream) goes to the
        // nearest.
        assert_eq!(display_tick(20 * T, ticks, Some(15 * T)), 20 * T);
    }

    #[test]
    fn the_delay_is_picked_from_frames_after_the_first_half_second() {
        let mut timing = Timing::default();
        let start = 10_000 * MS;
        // Early frames are very late (decoder start); they do not count.
        assert_eq!(
            timing.video(start, start - 80 * MS, Basis::Picture, T),
            None
        );
        let mut now = start;
        while now + T < start + SETTLE_NS {
            now += T;
            assert_eq!(timing.video(now, now - 6 * MS, Basis::Picture, T), None);
        }
        now += T;
        assert_eq!(
            timing.video(now, now - 6 * MS, Basis::Picture, T),
            Some(pick_delay(6 * MS, T))
        );
        // Fixed from then on, however late frames get.
        assert_eq!(
            timing.video(now + T, now - 50 * MS, Basis::Picture, T),
            Some(pick_delay(6 * MS, T))
        );
        timing.reset();
        assert_eq!(timing.delay(), None);
    }

    #[test]
    fn a_connection_that_took_over_picks_its_delay_from_its_first_frames() {
        let mut timing = Timing::default();
        timing.took_over();
        let start = 10_000 * MS;
        // The connection's first frames are late; they do not count.
        assert_eq!(
            timing.video(start, start - 40 * MS, Basis::Picture, T),
            None
        );
        let mut now = start + T;
        assert_eq!(timing.video(now, now - 40 * MS, Basis::Picture, T), None);
        now = start + EARLY_SAMPLE_NS;
        let mut picked = None;
        for i in 0..MIN_SAMPLES {
            // One frame held up once does not set the delay.
            let late = if i == 3 { 30 * MS } else { 6 * MS };
            picked = timing.video(now, now - late, Basis::Picture, T);
            if i + 1 < MIN_SAMPLES {
                assert_eq!(picked, None, "frame {i}");
            }
            now += T;
        }
        assert_eq!(picked, Some(pick_delay(6 * MS, T)));
        assert!(now - start < SAMPLE_FROM_NS);
        // The next connection settles as usual.
        timing.reset();
        assert_eq!(timing.video(now, now - 6 * MS, Basis::Picture, T), None);

        // An audio track alone follows its picture source at once.
        let mut track = Timing::default();
        track.took_over();
        assert_eq!(
            track.audio(0, Basis::Follow(Some(25 * MS)), T),
            Some(25 * MS)
        );
        track.took_over();
        assert_eq!(track.audio(0, Basis::Follow(None), T), None);
    }

    #[test]
    fn fast_jpeg_still_samples_half_a_second_and_only_uses_a_precise_clock() {
        let start = 10_000 * MS;
        let mut timing = Timing::default();
        for (rtt, wait) in [
            (Some(2 * MS), 600 * MS),
            (Some(2 * MS + 1), SETTLE_NS),
            (Some(MS), 600 * MS),
            (None, SETTLE_NS),
        ] {
            timing.reset_jpeg(rtt);
            timing.video(start, start - 95 * MS, Basis::Picture, T);
            for i in 1..=60 {
                let now = start + i * T;
                // Both paths must leave the late first frames out.
                let lag = if i < 5 { 95 * MS } else { 15 * MS };
                let picked = timing.video(now, now - lag, Basis::Picture, T);
                if now < start + wait {
                    assert_eq!(picked, None);
                } else {
                    assert_eq!(picked, Some(pick_delay(15 * MS, T)));
                    break;
                }
            }
            assert!(timing.delay().is_some());
        }
    }

    #[test]
    fn one_burst_at_startup_does_not_set_the_delay_for_the_whole_connection() {
        // A queue stops draining for 150 ms in the middle of settling.
        // On some paths the stall only delays sound. In either case
        // settle from fresh samples of both streams once it clears.
        for (video, audio) in [(true, true), (true, false), (false, true)] {
            let start = 10_000 * MS;
            let mut timing = Timing::default();
            let mut arrivals = Vec::new();
            for (step, lag, blocked, picture) in
                [(T, 6 * MS, video, true), (21 * MS, 22 * MS, audio, false)]
            {
                for i in 0..110 {
                    let at = i * step;
                    let arrived = if blocked && (600 * MS..750 * MS).contains(&at) {
                        750 * MS
                    } else {
                        at
                    };
                    arrivals.push((start + arrived, start + at - lag, picture));
                }
            }
            arrivals.sort_unstable();
            for (now, capture, picture) in arrivals {
                if picture {
                    timing.video(now, capture, Basis::Picture, T);
                } else {
                    timing.audio_arrived(now, capture, 0);
                    timing.audio(now, Basis::Picture, T);
                }
                if let Some(delay) = timing.delay() {
                    assert!(now <= start + 1_850 * MS);
                    assert_eq!(delay, pick_audio_delay(22 * MS, 22 * MS));
                    break;
                }
            }
            assert_eq!(timing.picked_from(), Some((pick_delay(6 * MS, T), 37 * MS)));
        }
    }

    #[test]
    fn repeated_startup_bursts_still_pick_a_delay_and_keep_the_senders_buffering() {
        let start = 10_000 * MS;
        let mut timing = Timing::default();
        for i in 0..=120 {
            let at = i * T;
            // Each half second contains a real 70 ms interruption.
            let release = at / (500 * MS) * (500 * MS) + 70 * MS;
            let now = start + at.max(release);
            timing.video(now, start + at - 6 * MS, Basis::Picture, T);
            if i == 30 {
                timing.sync_audio(now, Basis::Picture, 165 * MS);
            }
            if timing.delay().is_some() {
                assert!(at < 2_000 * MS);
                break;
            }
        }
        let base = timing.base_delay().unwrap();
        assert!((50 * MS..165 * MS).contains(&base));
        assert_eq!(timing.delay(), Some(165 * MS));
    }

    #[test]
    fn one_late_frame_does_not_set_the_delay() {
        let mut timing = Timing::default();
        let start = 10_000 * MS;
        timing.video(start, start, Basis::Picture, T);
        let mut now = start + SAMPLE_FROM_NS;
        let mut delay = None;
        for i in 0.. {
            let late = if i == 5 { 30 * MS } else { 6 * MS };
            delay = timing.video(now, now - late, Basis::Picture, T);
            if delay.is_some() {
                break;
            }
            now += T;
        }
        assert_eq!(delay, Some(pick_delay(6 * MS, T)));
    }

    #[test]
    fn immediate_plays_at_once_and_audio_alone_follows_the_picture() {
        let mut timing = Timing::default();
        assert_eq!(timing.audio(5, Basis::Immediate, T), Some(0));

        let mut track = Timing::default();
        assert_eq!(track.audio(0, Basis::Follow(None), T), None);
        assert_eq!(track.audio(SETTLE_NS, Basis::Follow(None), T), None);
        assert_eq!(
            track.audio(SETTLE_NS + 1, Basis::Follow(Some(35 * MS)), T),
            Some(35 * MS)
        );

        // The picture source picked again: the track moves with it, and
        // keeps its delay while the picture source has none to share.
        assert_eq!(
            track.audio(SETTLE_NS + 2, Basis::Follow(Some(20 * MS)), T),
            Some(20 * MS)
        );
        assert_eq!(
            track.audio(SETTLE_NS + 3, Basis::Follow(None), T),
            Some(20 * MS)
        );

        let mut alone = Timing::default();
        assert_eq!(alone.audio(0, Basis::Follow(None), T), None);
        assert_eq!(alone.audio(GIVE_UP_NS, Basis::Follow(None), T), Some(0));
        // A picture source turns up after the track gave up waiting.
        assert_eq!(
            alone.audio(GIVE_UP_NS + 1, Basis::Follow(Some(35 * MS)), T),
            Some(35 * MS)
        );

        // A picture source whose sender sends no video.
        let mut audio_only = Timing::default();
        assert_eq!(audio_only.audio(0, Basis::Picture, T), None);
        assert_eq!(audio_only.audio(SETTLE_NS, Basis::Picture, T), None);
        assert_eq!(audio_only.audio(GIVE_UP_NS, Basis::Picture, T), Some(0));
    }

    /// Records what reaches OBS, on a clock the test moves.
    #[derive(Default)]
    struct Recorder {
        now: Mutex<u64>,
        shown: Mutex<Vec<(u64, u64, u8)>>,
        cleared: Mutex<u32>,
    }

    impl Output for Arc<Recorder> {
        fn video(&self, frame: &FrameRef<'_>, timestamp: u64, _: &ColorInfo, _: Transfer) {
            let at = *lock(&self.now);
            lock(&self.shown).push((at, timestamp, frame.planes()[0].data[0]));
        }
        fn clear(&self) {
            *lock(&self.cleared) += 1;
        }
        fn ticks(&self) -> Option<(u64, u64)> {
            Some((0, T))
        }
        fn now(&self) -> u64 {
            *lock(&self.now)
        }
    }

    fn color() -> ColorInfo {
        ColorInfo {
            matrix: [0.0; 16],
            range_min: [0.0; 3],
            range_max: [1.0; 3],
            full_range: true,
        }
    }

    fn wait_for(mut done: impl FnMut() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("timed out");
    }

    #[test]
    fn one_frame_before_sampling_does_not_mute_a_live_audio_track() {
        let mut timing = Timing::default();
        assert_eq!(timing.video(0, 0, Basis::Picture, T), None);
        assert_eq!(timing.audio(GIVE_UP_NS, Basis::Picture, T), Some(0));
    }

    #[test]
    fn a_slow_start_followed_by_fast_delivery_keeps_the_next_frame_due() {
        use media::{PixelFormat, Plane};
        let recorder = Arc::new(Recorder::default());
        let pacer = Pacer::new(recorder.clone());
        let frame = FrameRef::new(
            PixelFormat::Y800,
            1,
            1,
            &[Plane {
                data: &[9],
                linesize: 1,
            }],
        )
        .unwrap();
        let delay = pick_delay(180 * MS, T);
        // Delivery now takes only 5 ms. Eleven more frames can arrive
        // before the first release, even at 60 fps.
        for i in 0..12 {
            *lock(&recorder.now) = i * T + 5 * MS;
            pacer.video(&frame, i * T + delay, &color(), Transfer::Sdr);
        }
        *lock(&recorder.now) = 12 * T;
        pacer.shared.wake.notify_one();
        wait_for(|| !lock(&recorder.shown).is_empty());
        assert_eq!(lock(&recorder.shown)[0].1, delay);
    }

    #[test]
    fn pressure_preserves_the_next_due_frame_and_counts_rejections() {
        let recorder = Arc::new(Recorder::default());
        let pacer = Pacer::new(recorder);
        let mut frame = OwnedFrame::new();
        for n in 1..=MAX_QUEUED_FRAMES + 1 {
            frame.packed_mut(media::PixelFormat::Y800, 1, 1).unwrap();
            pacer.video_owned(&mut frame, n as u64 * T, &color(), Transfer::Sdr);
        }
        let playback = pacer.playback();
        assert_eq!(playback.depth, MAX_QUEUED_FRAMES);
        assert_eq!(playback.dropped, 1);
        assert_eq!(
            lock(&pacer.shared.queue).frames.front().unwrap().timestamp,
            T
        );
        assert!(frame.format().is_some());
    }

    #[test]
    fn decoder_storage_moves_into_the_queue_and_is_reused() {
        let recorder = Arc::new(Recorder::default());
        let pacer = Pacer::new(recorder.clone());
        let mut frame = OwnedFrame::new();
        let (data, _) = frame.packed_mut(media::PixelFormat::Y800, 16, 16).unwrap();
        let ptr = data.as_ptr();
        pacer.video_owned(&mut frame, T, &color(), Transfer::Sdr);
        assert!(frame.format().is_none());
        *lock(&recorder.now) = T;
        pacer.shared.wake.notify_one();
        wait_for(|| !lock(&pacer.shared.queue).spare.is_empty());
        frame.packed_mut(media::PixelFormat::Y800, 16, 16).unwrap();
        pacer.video_owned(&mut frame, 2 * T, &color(), Transfer::Sdr);
        assert_eq!(ptr, frame.as_frame_ref().unwrap().planes()[0].data.as_ptr());
    }

    #[test]
    fn the_pacer_hands_over_the_newest_due_frame_only() {
        use media::{PixelFormat, Plane};

        let recorder = Arc::new(Recorder::default());
        // The test's clock never reaches the due times by itself.
        let pacer = Pacer::new(recorder.clone());
        let luma = |y: u8| vec![y; 16 * 16];
        let push = |y: u8, due: u64| {
            let data = luma(y);
            let planes = [Plane {
                data: &data,
                linesize: 16,
            }];
            let frame = FrameRef::new(PixelFormat::Y800, 16, 16, &planes).unwrap();
            pacer.video(&frame, due, &color(), Transfer::Sdr);
        };
        // Due at ticks 3, 3 (a newer frame for the same tick) and 5.
        push(1, 3 * T);
        push(2, 3 * T + MS);
        push(3, 5 * T);

        *lock(&recorder.now) = 3 * T - 4 * MS;
        pacer.shared.wake.notify_one();
        wait_for(|| lock(&recorder.shown).len() == 1);
        assert_eq!(pacer.playback().queued, 3);
        assert_eq!(pacer.playback().dropped, 1);
        assert_eq!(pacer.playback().depth, 1);
        assert_eq!(lock(&recorder.shown)[0], (3 * T - 4 * MS, 3 * T + MS, 2));

        *lock(&recorder.now) = 5 * T;
        pacer.shared.wake.notify_one();
        wait_for(|| lock(&recorder.shown).len() == 2);
        assert_eq!(lock(&recorder.shown)[1], (5 * T, 5 * T, 3));

        // Cleared media never shows.
        push(4, 7 * T);
        pacer.clear();
        *lock(&recorder.now) = 8 * T;
        pacer.shared.wake.notify_one();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(lock(&recorder.shown).len(), 2);
        assert_eq!(*lock(&recorder.cleared), 1);

        pacer.stop();
        push(5, 0);
        assert_eq!(lock(&recorder.shown).len(), 2);
    }

    #[test]
    fn pacer_restarts_after_an_output_panic_and_keeps_delivering() {
        use media::{PixelFormat, Plane};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct PanicOnce {
            panicked: AtomicBool,
            shown: Mutex<Vec<u8>>,
        }

        impl Output for Arc<PanicOnce> {
            fn video(&self, frame: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {
                if !self.panicked.swap(true, Ordering::SeqCst) {
                    panic!("simulated output panic");
                }
                lock(&self.shown).push(frame.planes()[0].data[0]);
            }
            fn clear(&self) {}
            fn ticks(&self) -> Option<(u64, u64)> {
                None
            }
            fn now(&self) -> u64 {
                100 * MS
            }
        }

        let output = Arc::new(PanicOnce {
            panicked: AtomicBool::new(false),
            shown: Mutex::new(Vec::new()),
        });
        let pacer = Pacer::new(output.clone());
        let push = |v: u8| {
            let data = [v];
            let frame = FrameRef::new(
                PixelFormat::Y800,
                1,
                1,
                &[Plane {
                    data: &data,
                    linesize: 1,
                }],
            )
            .unwrap();
            pacer.video(&frame, 50 * MS, &color(), Transfer::Sdr);
        };
        push(1);
        wait_for(|| output.panicked.load(Ordering::SeqCst));
        push(2);
        wait_for(|| !lock(&output.shown).is_empty());
        assert_eq!(*lock(&output.shown), [2]);
        pacer.stop();
    }

    #[test]
    fn timing_syncs_picture_to_persistent_audio_buffering_with_cap_and_recovery() {
        let mut timing = Timing::default();
        let t0 = 10_000 * MS;
        // Normal settle picks 35 ms video delay (20 ms late + 8.3 + 4 + 2 = 34.3 -> 35 ms).
        for i in 0..70u64 {
            let cap = t0 + i * T;
            timing.video(cap + 20 * MS, cap, Basis::Picture, T);
        }
        let base = timing.delay().expect("settled");
        assert_eq!(timing.base_delay(), Some(base));
        assert_eq!(base, 35 * MS);

        // Brief 1 s spike to 130 ms must NOT move video delay.
        let mut now = t0 + 2_000 * MS;
        for _ in 0..50 {
            assert_eq!(timing.sync_audio(now, Basis::Picture, 130 * MS), Some(base));
            now += 20 * MS;
        }
        // Drops back to base before 2 s elapses.
        assert_eq!(timing.sync_audio(now, Basis::Picture, base), Some(base));

        // Persistent 130 ms for >= 2 s raises video delay to 130 ms.
        let start_up = now + 20 * MS;
        for step in 0..105u64 {
            now = start_up + step * 20 * MS;
            timing.sync_audio(now, Basis::Picture, 130 * MS);
        }
        assert_eq!(timing.delay(), Some(130 * MS));
        assert_eq!(timing.base_delay(), Some(base));

        // Runaway 500 ms sender buffering caps video sync at MAX_AV_SYNC_DELAY_NS (250 ms).
        let start_cap = now + 20 * MS;
        for step in 0..105u64 {
            now = start_cap + step * 20 * MS;
            timing.sync_audio(now, Basis::Picture, 500 * MS);
        }
        assert_eq!(timing.delay(), Some(MAX_AV_SYNC_DELAY_NS));

        // A short burst draining the queued sound reports shrinking holds
        // before clearing them. It must not pin the picture to the first
        // of those holds after four clear seconds.
        timing.sync_audio(now + MS, Basis::Picture, 105 * MS);
        timing.sync_audio(now + 2 * MS, Basis::Picture, 85 * MS);
        let start_down = now + 20 * MS;
        for step in 0..150u64 {
            now = start_down + step * 20 * MS;
            // Still elevated at 3 s (< 4 s down hold).
            assert_eq!(
                timing.sync_audio(now, Basis::Picture, base),
                Some(MAX_AV_SYNC_DELAY_NS)
            );
        }
        for step in 150..210u64 {
            now = start_down + step * 20 * MS;
            timing.sync_audio(now, Basis::Picture, base);
        }
        assert_eq!(timing.delay(), Some(base));

        // Immediate mode never delays video.
        let mut imm = Timing::default();
        assert_eq!(imm.video(t0, t0, Basis::Immediate, T), Some(0));
        assert_eq!(
            imm.sync_audio(t0 + 5_000 * MS, Basis::Immediate, 150 * MS),
            Some(0)
        );
    }

    #[test]
    fn a_buffered_sender_with_regular_callback_jitter_keeps_one_picture_delay() {
        use crate::audio_timeline::{AudioClock, Mixed, Playout};

        // A 48 kHz, 1024-sample OBS packet with one extra window
        // buffered leaves the sender at least 43 ms after capture.
        // The mixer thread wakes every 10 ms, so some take 52 ms.
        let hold = 43 * MS;
        let window = 1_024_000_000_000 / 48_000;
        let start = 10_000 * MS;
        let mut picture = Timing::default();
        let floor = buffered_audio_floor(hold, 0);
        picture.sync_audio(start, Basis::Picture, floor);
        for i in 0..70 {
            let cap = start + i * T;
            picture.video(cap + 16 * MS, cap, Basis::Picture, T);
        }
        let picked = picture.delay().expect("settled");
        let mut sound = Playout::default();
        for i in 0..1000 {
            let cap = start + 2_000 * MS + i * window;
            let now = (cap + hold).div_ceil(10 * MS) * 10 * MS;
            let clock = AudioClock {
                now,
                mixed: Some(Mixed {
                    until: now / window * window,
                    window,
                }),
                lag: 0,
            };
            let delay = picture.delay().unwrap();
            let packet = sound.schedule_with_sender_hold(cap, 1024, 48_000, delay, clock, hold);
            assert!(packet.is_some(), "skipped packet {i}");
            let needed = floor.max(sound.adaptive_delay().unwrap_or(0));
            picture.sync_audio(now, Basis::Picture, needed);
            assert_eq!(picture.delay(), Some(picked), "moved at packet {i}");
        }
        assert!(sound.adaptive_delay().is_none());
        assert!((hold + 10 * MS..=60 * MS).contains(&picked));
        assert_eq!(buffered_audio_floor(hold, window), floor - window);
        assert_eq!(buffered_audio_floor(hold, 3 * window), 0);
    }

    #[test]
    fn timing_starts_in_sync_when_sender_already_buffered_during_settle() {
        let mut timing = Timing::default();
        let t0 = 10_000 * MS;
        // Sender telemetry arrives early during settle reporting 112 ms needed.
        assert_eq!(
            timing.sync_audio(t0 + 100 * MS, Basis::Picture, 112 * MS),
            None
        );
        for i in 0..70u64 {
            let cap = t0 + i * T;
            timing.video(cap + 20 * MS, cap, Basis::Picture, T);
        }
        assert_eq!(timing.base_delay(), Some(35 * MS));
        assert_eq!(timing.delay(), Some(115 * MS));
    }

    /// Feeds a connection 60 fps frames `late(i)` after capture and, when
    /// `sound` is given, 1024-sample packets that late with OBS mixing 1 ms
    /// behind, from `t0` until `until`. Returns the time reached.
    fn stream(
        timing: &mut Timing,
        t0: u64,
        until: u64,
        late: impl Fn(u64) -> u64,
        sound: Option<u64>,
    ) -> u64 {
        const PACKET: u64 = 21_333_333;
        let (mut frame, mut packet) = (0u64, 0u64);
        loop {
            let video_at = t0 + frame * T;
            let audio_at = sound.map_or(u64::MAX, |_| t0 + packet * PACKET);
            if video_at.min(audio_at) >= until {
                return until;
            }
            if sound.is_none() || video_at <= audio_at {
                timing.video(video_at + late(frame), video_at, Basis::Picture, T);
                frame += 1;
            } else {
                let late = sound.unwrap_or_default();
                timing.audio_arrived(audio_at + late, audio_at, MS);
                timing.audio(audio_at + late, Basis::Picture, T);
                packet += 1;
            }
        }
    }

    #[test]
    fn the_delay_covers_the_sound_as_well_as_the_picture() {
        let t0 = 10_000 * MS;
        // Frames arrive 6 ms after capture, sound 28 ms, OBS mixes 1 ms behind.
        let mut timing = Timing::default();
        stream(
            &mut timing,
            t0,
            t0 + 2 * SETTLE_NS,
            |_| 6 * MS,
            Some(28 * MS),
        );
        let picture = pick_delay(6 * MS, T);
        let sound = pick_audio_delay(27 * MS, 27 * MS);
        assert_eq!(sound, 42 * MS);
        assert!(sound > picture);
        assert_eq!(timing.picked_from(), Some((picture, sound)));
        assert_eq!(timing.base_delay(), Some(sound));
        assert_eq!(timing.delay(), Some(sound));

        // Sound that is earlier than the picture leaves the picture's delay.
        let mut early = Timing::default();
        stream(
            &mut early,
            t0,
            t0 + 2 * SETTLE_NS,
            |_| 20 * MS,
            Some(10 * MS),
        );
        assert_eq!(early.delay(), Some(pick_delay(20 * MS, T)));

        // The latest packet counts, unless it was held up far longer than
        // the rest.
        let mut late_once = Timing::default();
        late_once.video(t0, t0, Basis::Picture, T);
        let at = t0 + SAMPLE_FROM_NS + MS;
        late_once.audio_arrived(at + 20 * MS, at, MS);
        late_once.audio_arrived(at + 35 * MS, at, MS);
        let mut far_once = Timing::default();
        far_once.video(t0, t0, Basis::Picture, T);
        far_once.audio_arrived(at + 20 * MS, at, MS);
        far_once.audio_arrived(at + 60 * MS, at, MS);
        for timing in [&mut late_once, &mut far_once] {
            stream(
                timing,
                t0 + SAMPLE_FROM_NS + 2 * MS,
                t0 + 2 * SETTLE_NS,
                |_| 6 * MS,
                Some(28 * MS),
            );
        }
        assert_eq!(late_once.delay(), Some(pick_audio_delay(19 * MS, 34 * MS)));
        assert_eq!(far_once.delay(), Some(pick_audio_delay(19 * MS, 27 * MS)));
        assert!(late_once.delay() > far_once.delay());

        // Sound held up far longer (an OBS whose buffering the sender has
        // not reported yet) waits no longer than the A/V re-sync would.
        let mut held = Timing::default();
        stream(
            &mut held,
            t0,
            t0 + 2 * SETTLE_NS,
            |_| 6 * MS,
            Some(900 * MS),
        );
        assert_eq!(held.delay(), Some(MAX_AV_SYNC_DELAY_NS));

        // Without the sender's audio timing nothing is sampled: today's pick.
        let mut old_sender = Timing::default();
        stream(&mut old_sender, t0, t0 + 2 * SETTLE_NS, |_| 6 * MS, None);
        assert_eq!(old_sender.delay(), Some(picture));
        assert_eq!(old_sender.picked_from(), Some((picture, 0)));
    }

    #[test]
    fn sound_counts_only_from_the_sampling_window_and_with_enough_packets() {
        let t0 = 10_000 * MS;
        let mut timing = Timing::default();
        // Very late sound before sampling starts is left out.
        timing.video(t0 + 6 * MS, t0, Basis::Picture, T);
        for i in 0..5 {
            timing.audio_arrived(t0 + i * MS, t0 - 200 * MS, 0);
        }
        // Four packets in the window are too few to count.
        for i in 0..4 {
            let at = t0 + SAMPLE_FROM_NS + i * 21 * MS;
            timing.audio_arrived(at + 40 * MS, at, 0);
        }
        stream(
            &mut timing,
            t0 + SAMPLE_FROM_NS,
            t0 + 2 * SETTLE_NS,
            |_| 6 * MS,
            None,
        );
        assert_eq!(timing.delay(), Some(pick_delay(6 * MS, T)));

        // A connection that took over counts sound from its first frames too.
        let mut moved = Timing::default();
        moved.took_over();
        stream(
            &mut moved,
            t0,
            t0 + SETTLE_NS / 2,
            |_| 6 * MS,
            Some(28 * MS),
        );
        assert_eq!(moved.delay(), Some(pick_audio_delay(27 * MS, 27 * MS)));
    }

    #[test]
    fn a_level_shift_raises_the_delay_once_within_three_seconds_and_a_recovery_brings_it_back() {
        let t0 = 10_000 * MS;
        let mut timing = Timing::default();
        let mut now = stream(&mut timing, t0, t0 + 2 * SETTLE_NS, |_| 6 * MS, None);
        let first = pick_delay(6 * MS, T);
        assert_eq!(timing.delay(), Some(first));

        // Every frame now arrives 15 ms later: OBS's raw output took over
        // from Faster Frame Capture. Two seconds of it are not enough...
        let later = |_| 21 * MS;
        now = stream(&mut timing, now, now + 4 * SPAN_NS, later, None);
        assert_eq!(timing.delay(), Some(first));
        assert_eq!(timing.raises(), 0);
        // ...but within about three, the delay covers it, in one move.
        now = stream(&mut timing, now, now + 3 * SPAN_NS, later, None);
        let raised = pick_delay(21 * MS, T);
        assert!(raised > first + RAISE_MARGIN_NS);
        assert_eq!(timing.delay(), Some(raised));
        assert_eq!(timing.base_delay(), Some(raised));
        assert_eq!(timing.raises(), 1);

        // It stays there while they do.
        now = stream(&mut timing, now, now + 600 * SETTLE_NS, later, None);
        assert_eq!(timing.delay(), Some(raised));
        assert_eq!((timing.raises(), timing.lowers()), (1, 0));

        // On time again: not straight away...
        now = stream(&mut timing, now, now + LOWER_AFTER_NS / 2, |_| 6 * MS, None);
        assert_eq!(timing.delay(), Some(raised));
        // ...but after a minute of it, back to the delay picked at settle.
        stream(&mut timing, now, now + LOWER_AFTER_NS, |_| 6 * MS, None);
        assert_eq!(timing.delay(), Some(first));
        assert_eq!(timing.base_delay(), Some(first));
        assert_eq!((timing.raises(), timing.lowers()), (1, 1));
    }

    #[test]
    fn a_level_shift_that_comes_and_goes_moves_the_delay_a_bounded_number_of_times() {
        let t0 = 10_000 * MS;
        let mut timing = Timing::default();
        let mut now = stream(&mut timing, t0, t0 + 2 * SETTLE_NS, |_| 6 * MS, None);
        let first = pick_delay(6 * MS, T);
        let raised = pick_delay(21 * MS, T);
        // Late for 4 s, then on time for 66 s, over and over for three
        // hours: steady enough to look like a level shift each time.
        let mut moves: Vec<(u64, u64)> = Vec::new();
        let mut last = timing.delay();
        for _ in 0..3 * 3600 / 70 {
            for (secs, late) in [(4, 21 * MS), (66, 6 * MS)] {
                for _ in 0..secs {
                    now = stream(&mut timing, now, now + SETTLE_NS, |_| late, None);
                    if timing.delay() != last {
                        last = timing.delay();
                        moves.push(((now - t0) / SETTLE_NS, last.unwrap_or(0) / MS));
                    }
                }
            }
        }
        // Up once, down after a minute, up again; then a minute is no
        // longer enough to come down (two are needed), and the delay stays
        // up until it has stayed put for half an hour.
        // up for as long as whatever moves it keeps coming back.
        assert_eq!(
            &moves,
            &[(6, raised / MS), (67, first / MS), (75, raised / MS)]
        );
        assert_eq!((timing.raises(), timing.lowers()), (2, 1));
    }

    #[test]
    fn the_delay_moves_at_most_three_times_and_once_more_per_twenty_minutes() {
        let t0 = 10_000 * MS;
        let mut timing = Timing::default();
        let mut now = stream(&mut timing, t0, t0 + 2 * SETTLE_NS, |_| 6 * MS, None);
        // A link that gets slower in steps of 9 ms every 10 s, five times,
        // and stays that way.
        let mut moves = Vec::new();
        let mut last = timing.delay();
        let mut late = 6 * MS;
        for second in 0..3 * 3600 {
            if second % 10 == 0 && second <= 50 {
                late += 9 * MS;
            }
            now = stream(&mut timing, now, now + SETTLE_NS, |_| late, None);
            if timing.delay() != last {
                last = timing.delay();
                moves.push(second);
            }
        }
        // Three moves within half a minute; the fourth waits for the first
        // to be earned back, and covers the frames from then on.
        assert_eq!(moves.len(), 4, "{moves:?}");
        assert!(moves[2] < 40, "{moves:?}");
        assert!((1_200..1_210).contains(&moves[3]), "{moves:?}");
        assert_eq!(timing.delay(), Some(pick_delay(late, T)));
    }

    #[test]
    fn the_delay_never_rises_past_what_the_audio_resync_could_reach() {
        let t0 = 10_000 * MS;
        let mut timing = Timing::default();
        let now = stream(&mut timing, t0, t0 + 2 * SETTLE_NS, |_| 6 * MS, None);
        // Far later for good: too large for a level shift, so only after
        // ten seconds of it.
        let now = stream(&mut timing, now, now + 9 * SETTLE_NS, |_| 600 * MS, None);
        assert_eq!(timing.raises(), 0);
        stream(&mut timing, now, now + 2 * SETTLE_NS, |_| 600 * MS, None);
        assert_eq!(timing.delay(), Some(MAX_RAISE_NS));
        assert_eq!(timing.raises(), 1);
    }

    #[test]
    fn a_stall_or_a_late_frame_now_and_then_does_not_raise_the_delay() {
        let t0 = 10_000 * MS;
        let mut timing = Timing::default();
        let now = stream(&mut timing, t0, t0 + 2 * SETTLE_NS, |_| 6 * MS, None);
        let first = timing.delay();
        // A 300 ms stall, its frames delivered in a burst after it, every
        // 1.5 s, straddling span boundaries; and one frame 40 ms late in
        // every span.
        let period = 3 * SPAN_NS / T;
        let stalled = |i: u64| {
            let at = (i % period) * T;
            let (from, to) = (SPAN_NS - 150 * MS, SPAN_NS + 150 * MS);
            if (from..to).contains(&at) {
                to - at + 6 * MS
            } else if i % 30 == 7 {
                40 * MS
            } else {
                6 * MS
            }
        };
        stream(&mut timing, now, now + 20 * SETTLE_NS, stalled, None);
        assert_eq!(timing.delay(), first);
        assert_eq!(timing.raises(), 0);
    }

    #[test]
    fn a_raised_delay_is_the_floor_audio_resync_steps_back_down_to() {
        let t0 = 10_000 * MS;
        let mut timing = Timing::default();
        let mut now = stream(&mut timing, t0, t0 + 2 * SETTLE_NS, |_| 6 * MS, None);
        // The sender's OBS buffers audio: the picture follows it up.
        for _ in 0..3 {
            now += SETTLE_NS;
            timing.sync_audio(now, Basis::Picture, 100 * MS);
        }
        assert_eq!(timing.delay(), Some(100 * MS));
        // Frames arrive later meanwhile: the floor rises, the delay stays.
        now = stream(&mut timing, now, now + 8 * SPAN_NS, |_| 21 * MS, None);
        let raised = pick_delay(21 * MS, T);
        assert_eq!(timing.base_delay(), Some(raised));
        assert_eq!(timing.delay(), Some(100 * MS));
        // The buffering clears: back down to the raised floor, not below.
        for _ in 0..6 {
            now += SETTLE_NS;
            timing.sync_audio(now, Basis::Picture, 0);
        }
        assert_eq!(timing.delay(), Some(raised));
    }

    #[test]
    fn pacer_stays_monotonic_when_delay_steps_down() {
        use media::{PixelFormat, Plane};

        #[derive(Default)]
        struct Rec {
            now: Mutex<u64>,
            shown: Mutex<Vec<u8>>,
        }
        impl Output for Arc<Rec> {
            fn video(&self, frame: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {
                lock(&self.shown).push(frame.planes()[0].data[0]);
            }
            fn clear(&self) {}
            fn ticks(&self) -> Option<(u64, u64)> {
                Some((0, T))
            }
            fn now(&self) -> u64 {
                *lock(&self.now)
            }
        }

        let rec = Arc::new(Rec {
            now: Mutex::new(10 * T),
            shown: Mutex::new(Vec::new()),
        });
        let pacer = Pacer::new(rec.clone());
        let push = |v: u8, due: u64| {
            let data = [v];
            let frame = FrameRef::new(
                PixelFormat::Y800,
                1,
                1,
                &[Plane {
                    data: &data,
                    linesize: 1,
                }],
            )
            .unwrap();
            pacer.video(&frame, due, &color(), Transfer::Sdr);
        };
        // Frames 1 and 2 queued at higher delay (20*T, 21*T).
        push(1, 20 * T);
        push(2, 21 * T);
        // Delay steps down: newer frame 3 due at 12*T supersedes 1 and 2.
        push(3, 12 * T);
        assert_eq!(pacer.playback().depth, 1);
        *lock(&rec.now) = 12 * T;
        pacer.shared.wake.notify_one();
        wait_for(|| !lock(&rec.shown).is_empty());
        assert_eq!(*lock(&rec.shown), [3]);
        pacer.stop();
    }

    /// Drives one connection for `secs` of 60 fps frames `late(t)` after
    /// capture (t in ns since start; 12 ms while it settles), with sound
    /// 28 ms late at settle, and returns every change of the delay as
    /// (seconds, ms), the delay picked at settle first.
    fn session(secs: u64, late: impl FnMut(u64) -> u64) -> (Timing, Vec<(u64, u64)>) {
        session_from(secs, |_| 12 * MS, Some(28 * MS), late)
    }

    fn session_from(
        secs: u64,
        settle: impl Fn(u64) -> u64,
        sound: Option<u64>,
        mut late: impl FnMut(u64) -> u64,
    ) -> (Timing, Vec<(u64, u64)>) {
        let t0 = 10_000 * MS;
        let mut timing = Timing::default();
        let now = stream(&mut timing, t0, t0 + 2 * SETTLE_NS, settle, sound);
        let mut changes = vec![((now - t0) / SETTLE_NS, timing.delay().unwrap() / MS)];
        let mut last = timing.delay();
        let mut i = 0u64;
        loop {
            let cap = now + i * T;
            if cap - t0 >= secs * SETTLE_NS {
                break;
            }
            timing.video(cap + late(cap - t0), cap, Basis::Picture, T);
            if timing.delay() != last {
                last = timing.delay();
                changes.push(((cap - t0) / SETTLE_NS, last.unwrap() / MS));
            }
            i += 1;
        }
        (timing, changes)
    }

    /// Exponential jitter with `mean_ms`, from a fixed seed.
    fn jitter(seed: u64, mean_ms: f64) -> impl FnMut() -> u64 {
        let mut state = 0x2545_f491_4f6c_dd1d ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let u = (state >> 11) as f64 / (1u64 << 53) as f64;
            (-(1.0 - u).ln() * mean_ms * 1e6) as u64
        }
    }

    /// A game's loading screen every 3 minutes starves the sender for 3 s:
    /// frames arrive 80 ms after capture meanwhile, 12 ms otherwise. A
    /// stall: its frames are shown late, as 1.8.8 does, and the delay
    /// stays where it was picked for all three hours.
    #[test]
    fn loading_screens_every_three_minutes_for_three_hours_leave_the_delay() {
        let loading = |t: u64| {
            let s = t / SETTLE_NS;
            if s >= 60 && s % 180 < 3 {
                80 * MS
            } else {
                12 * MS
            }
        };
        let (timing, changes) = session(3 * 3600, loading);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!((timing.raises(), timing.lowers()), (0, 0));
    }

    /// The receiver's CPU busy for 2 s every 4 minutes: frames reach the
    /// source 40 ms late meanwhile.
    #[test]
    fn a_busy_receiver_every_four_minutes_leaves_the_delay() {
        let busy = |t: u64| {
            let s = t / SETTLE_NS;
            if s >= 60 && s % 240 < 2 {
                40 * MS
            } else {
                12 * MS
            }
        };
        let (timing, changes) = session(3 * 3600, busy);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!((timing.raises(), timing.lowers()), (0, 0));
    }

    /// A jumpy link (Wi-Fi): frames 12 ms late plus a random tail
    /// (exponential, 3 ms mean) from just after settle on, the same for the
    /// rest of the hour. Frames needed more than at settle, so one move is
    /// right; the old rules crept up a millisecond or few at a time, four
    /// times in two minutes, each move placing the sound afresh and moving
    /// the lined-up microphone.
    #[test]
    fn jitter_that_starts_after_settle_moves_the_delay_once_at_most() {
        let mut tail = jitter(0, 3.0);
        let (timing, changes) = session(3600, |_| 12 * MS + tail());
        assert!(timing.raises() <= 1, "{changes:?}");
        assert_eq!(timing.lowers(), 0, "{changes:?}");
    }

    /// The same jumpy link while the connection settles too, from a sender
    /// that does not report its audio timing (no sound share to hide the
    /// picture's pick): the delay picked covers it, and nothing moves it in
    /// an hour, whatever the draw. Picking from the second latest frame
    /// alone moved it in two of these hours with a 5 ms tail (and in one of
    /// 20 with a 4 ms one).
    #[test]
    fn a_link_as_jumpy_at_settle_as_after_never_moves_the_delay() {
        for seed in 1..=10 {
            for mean in [1.0, 3.0, 5.0] {
                let mut tail = jitter(seed, mean);
                // `stream` takes an `Fn`.
                let settle_tail = std::cell::RefCell::new(jitter(seed + 100, mean));
                let (_, changes) = session_from(
                    3600,
                    |_| 12 * MS + (settle_tail.borrow_mut())(),
                    None,
                    |_| 12 * MS + tail(),
                );
                assert_eq!(changes.len(), 1, "seed {seed}, {mean} ms: {changes:?}");
            }
        }
    }

    /// The link slows for a minute (frames 30-36 ms late), then recovers:
    /// up within about 3 s, back down a minute after it recovers.
    #[test]
    fn a_link_slow_for_a_minute_moves_the_delay_up_and_back_once() {
        let slow = |t: u64| {
            let s = t / SETTLE_NS;
            if (600..660).contains(&s) {
                30 * MS + (t / T % 7) * MS
            } else {
                12 * MS
            }
        };
        let (timing, changes) = session(3600, slow);
        let settle = changes[0].1;
        assert_eq!(changes.len(), 3, "{changes:?}");
        assert!((602..=604).contains(&changes[1].0), "{changes:?}");
        assert_eq!(changes[1].1, pick_delay(36 * MS, T) / MS);
        assert!((720..=722).contains(&changes[2].0), "{changes:?}");
        assert_eq!(changes[2].1, settle);
        assert_eq!((timing.raises(), timing.lowers()), (1, 1));
    }

    /// The link gets much slower and jumpier for good 10 minutes in: frames
    /// 60 ms late plus a 3 ms tail. Too large for a level shift, so the
    /// delay follows after 10 s, once, to what nearly every span needs.
    #[test]
    fn a_link_that_degrades_for_good_is_covered_after_ten_seconds() {
        let mut tail = jitter(7, 3.0);
        let degraded = |t: u64| {
            if t >= 600 * SETTLE_NS {
                60 * MS + tail()
            } else {
                12 * MS
            }
        };
        let (timing, changes) = session(3600, degraded);
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert!((610..=612).contains(&changes[1].0), "{changes:?}");
        assert_eq!((timing.raises(), timing.lowers()), (1, 0));
        // Second latest of 30 frames with a 3 ms tail: about 69 ms late.
        assert!(changes[1].1 >= pick_delay(69 * MS, T) / MS, "{changes:?}");
    }

    /// Three hours of what a stream meets: a 1 ms tail on every frame,
    /// loading screens every 3 minutes (80 ms for 3 s), the receiver busy
    /// every 4 (40 ms for 2 s), a 300 ms link hiccup every 37 s, the link
    /// slow for a minute at 50 minutes, and the sender's capture falling
    /// back to OBS's raw output at 2 h 30 s (every frame 20 ms later; the
    /// sound's share of the delay covers less than that).
    #[test]
    fn three_hours_of_mixed_disturbances_move_the_delay_three_times() {
        let mut tail = jitter(11, 1.0);
        let mixed = |t: u64| {
            let s = t / SETTLE_NS;
            let ms_in = |period: u64| (t / MS) % (period * 1000);
            let mut late = 12 * MS + tail();
            if s >= 7230 {
                late += 20 * MS;
            }
            if (3000..3060).contains(&s) {
                late += 18 * MS + (t / T % 7) * MS;
            }
            if s >= 60 && s % 180 < 3 {
                late = late.max(80 * MS);
            }
            if s >= 60 && s % 240 < 2 {
                late = late.max(40 * MS);
            }
            // Frames held up by the hiccup arrive together at its end.
            let hiccup = ms_in(37);
            if hiccup < 300 {
                late = late.max((300 - hiccup) * MS + 12 * MS);
            }
            late
        };
        let (timing, changes) = session(3 * 3600, mixed);
        let settle = changes[0].1;
        // Up and back for the slow minute, up for the raw output.
        assert_eq!(changes.len(), 4, "{changes:?}");
        assert!((3002..=3004).contains(&changes[1].0), "{changes:?}");
        assert!((7232..=7234).contains(&changes[3].0), "{changes:?}");
        assert_eq!(changes[2].1, settle, "{changes:?}");
        // Above the delay picked at settle, before the raw output took over:
        // the slow minute and the minute after it, no more.
        let above: u64 = changes
            .windows(2)
            .filter(|pair| pair[0].1 > settle && pair[1].0 < 7200)
            .map(|pair| pair[1].0 - pair[0].0)
            .sum();
        assert!(above <= 125, "{above} s above {settle} ms: {changes:?}");
        assert_eq!(timing.raises() + timing.lowers(), 3);
    }
}

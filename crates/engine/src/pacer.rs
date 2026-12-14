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
//! from how late frames arrive while it settles.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use media::{FrameRef, OwnedFrame};
use proto::{ColorInfo, Transfer};

/// How long a connection streams before its delay is picked: the clock
/// estimate settles and a hardware decoder catches up within it.
pub const SETTLE_NS: u64 = 1_000_000_000;
/// Frames arriving from this long into a connection count toward its delay.
const SAMPLE_FROM_NS: u64 = 500_000_000;
/// Frames needed before a delay is picked from them.
const MIN_SAMPLES: u32 = 10;
/// In a connection that took over from another ([`Timing::took_over`]),
/// frames from this long in count toward its delay: its first frame or
/// two come late while the connection starts, as on any connection.
const TOOK_OVER_SAMPLE_FROM_NS: u64 = 100_000_000;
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
/// Delays are whole multiples of this, so connections over the same path
/// land on the same delay.
const STEP_NS: u64 = 5_000_000;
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

/// One connection's delay: unknown while the connection settles, then
/// follows video arrival (`base_delay`) and, if sender audio buffering stays
/// persistently higher, raises smoothly (up to [`MAX_AV_SYNC_DELAY_NS`]) to
/// keep picture and sound in sync, stepping back down if buffering clears.
/// Media arriving before it is known is dropped.
#[derive(Debug, Default)]
pub struct Timing {
    /// When the connection's first media arrived.
    start: Option<u64>,
    /// The two latest arrivals after capture among the frames sampled.
    late_max: u64,
    late_second: u64,
    samples: u32,
    /// Video-only delay picked when the connection settled.
    base_delay: Option<u64>,
    /// Active playback delay (`>= base_delay` when synced to persistent audio).
    delay: Option<u64>,
    /// Audio delay floor observed during initial settle (from sender telemetry),
    /// so a connection to an already-buffered sender starts in sync.
    settle_audio_floor: u64,
    /// Pending upward A/V sync step: `(since_ns, min_target_ns)`.
    av_up: Option<(u64, u64)>,
    /// Pending downward A/V sync step: `(since_ns, max_target_ns)`.
    av_down: Option<(u64, u64)>,
    /// The connection took over from another to the same sender: see
    /// [`Timing::took_over`].
    settled: bool,
}

fn round_step(ns: u64) -> u64 {
    ns.div_ceil(STEP_NS) * STEP_NS
}

impl Timing {
    /// A new connection: forget the old one's delay.
    pub fn reset(&mut self) {
        *self = Timing::default();
    }

    /// A new connection that took over from another to the same sender
    /// when that one's path went quiet (docs/DESIGN.md §5): forget the old
    /// one's delay, and pick the new one from `MIN_SAMPLES` frames from
    /// `TOOK_OVER_SAMPLE_FROM_NS` in, without waiting for [`SETTLE_NS`].
    /// The receiver kept its clock estimate of the sender across the move,
    /// so there is little to settle, and the picture is frozen until the
    /// delay is picked.
    pub fn took_over(&mut self) {
        *self = Timing {
            settled: true,
            ..Timing::default()
        };
    }

    pub fn delay(&self) -> Option<u64> {
        self.delay
    }

    /// The connection's video-only base delay, before any A/V sync raise.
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
                    .max(round_step(audio_needed_ns).min(MAX_AV_SYNC_DELAY_NS));
            }
            return None;
        };
        let base = self.base_delay.unwrap_or(current);
        let cap = MAX_AV_SYNC_DELAY_NS.max(base);
        let wanted = round_step(audio_needed_ns).clamp(base, cap);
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
    pub fn video(&mut self, now: u64, capture: u64, basis: Basis, interval: u64) -> Option<u64> {
        if self.delay.is_none() {
            let start = *self.start.get_or_insert(now);
            let from = if self.settled {
                TOOK_OVER_SAMPLE_FROM_NS
            } else {
                SAMPLE_FROM_NS
            };
            if now.saturating_sub(start) >= from {
                let late = now.saturating_sub(capture);
                if late > self.late_max {
                    self.late_second = self.late_max;
                    self.late_max = late;
                } else {
                    self.late_second = self.late_second.max(late);
                }
                self.samples += 1;
            }
        }
        self.decide(now, basis, interval)
    }

    /// Audio reached the source at `now`. Returns the delay once it is known.
    pub fn audio(&mut self, now: u64, basis: Basis, interval: u64) -> Option<u64> {
        if self.delay.is_none() {
            self.start.get_or_insert(now);
        }
        self.decide(now, basis, interval)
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
        let picked = match basis {
            Basis::Immediate => Some(0),
            Basis::Picture if self.settled && self.samples >= MIN_SAMPLES => {
                Some(pick_delay(self.late_second, interval))
            }
            // The picture source's delay so far; it picks again on its own
            // move, and the track follows.
            Basis::Follow(Some(delay)) if self.settled => Some(delay),
            _ if elapsed < SETTLE_NS => None,
            // The second latest: one frame held up once (a thread
            // scheduled late) would otherwise set the delay for good.
            Basis::Picture if self.samples >= MIN_SAMPLES => {
                Some(pick_delay(self.late_second, interval))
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
        if let Some(base) = picked {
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
        let thread = std::thread::Builder::new()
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

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;
    const T: u64 = 16_666_667;

    #[test]
    fn a_delay_covers_the_latest_frame_half_a_tick_and_the_lead_in_whole_steps() {
        // 6.6 + 8.3 + 4 + 2 = 20.9 → 25.
        assert_eq!(pick_delay(6_600_000, T), 25 * MS);
        // 4 + 8.3 + 4 + 2 = 18.3 → 20.
        assert_eq!(pick_delay(4 * MS, T), 20 * MS);
        // Nearby arrivals land on the same delay.
        assert_eq!(pick_delay(3 * MS, T), pick_delay(5_600_000, T));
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
        assert_eq!(pick_delay(4 * MS, T), 20 * MS);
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
        now = start + TOOK_OVER_SAMPLE_FROM_NS;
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
        // Normal settle picks 40 ms video delay (20 ms late + 8.3 + 4 + 2 = 34.3 -> 35 ms).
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

        // Once buffering clears for >= 4 s, video steps back down to base.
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
}

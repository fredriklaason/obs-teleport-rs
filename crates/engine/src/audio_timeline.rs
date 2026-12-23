//! Keeps the audio a source hands OBS in step with its timestamps, so the
//! sound stays at the connection's delay however far the two PCs' clocks
//! are apart. OBS-free: the plugin calls it for every packet.
//!
//! OBS plays a source's audio sample after sample: a packet whose timestamp
//! is within 70 ms of where the samples before it end plays there, not at
//! its timestamp (`source_output_audio_data` in libobs). Counted on the
//! receiving PC's clock, a sender makes a few samples a second too many or
//! too few (its clock runs tens of ppm fast or slow), so the sound slid
//! against the picture: later and later until OBS jumped it 70 ms back, or
//! earlier and earlier until OBS ran out of audio and moved the source
//! later, losing some (docs/PERFORMANCE.md, "Sound against picture when the
//! PCs' clocks differ").
//!
//! OBS also mixes in 1024-sample windows, and a window it mixes before a
//! source's audio for all of it is there skips the source but moves the
//! source's place on by the window (`discard_audio` in libobs): the late
//! samples then play a window (21.3 ms) late, and every packet after them
//! too, for good. A network or scheduling hiccup longer than the delay's
//! headroom did that, and each one added another window.
//!
//! [`AudioTimeline`] follows OBS's rules to know where each packet will
//! play: where the samples before it end, plus a window for each window
//! OBS mixed past the audio it had ([`Mixed`]). It adds or removes a sample
//! or a few so that the next packet plays at its timestamp, or after a long
//! stall leaves packets out until OBS places one at its timestamp. [`stretch`]
//! spreads them over a short stretch in the middle of the packet, so
//! nothing clicks and the rest is untouched.

/// OBS plays a packet where the samples before it end while its timestamp
/// is closer than this (`TS_SMOOTHING_THRESHOLD`), and at its timestamp
/// otherwise.
pub const OBS_SMOOTHING_NS: u64 = 70_000_000;
/// Error left alone, either way: a sample is 21 µs at 48 kHz.
pub const DEADBAND_NS: u64 = 500_000;
/// Samples added or removed per packet: one per half millisecond of error,
/// at least one and at most this many. One per 1024-sample packet follows a
/// clock 977 ppm off; eight catch up 7.8 ms a second, after a delay change.
pub const MAX_STEP: u32 = 8;
/// Samples each added or removed one is spread over.
pub const SPAN_PER_STEP: usize = 64;
/// Skip stale audio when it would still play this far behind its timestamp.
/// One missed 48 kHz window can be recovered in under three seconds by
/// shortening packets a few samples at a time.
pub const SKIP_FROM_NS: u64 = 40_000_000;
/// OBS places a packet at its timestamp only this far or more past where
/// it has mixed; one it places in the past makes it add audio buffering,
/// a delay on every source in OBS for the rest of the session
/// (`add_audio_buffering` in libobs), so such a packet is left out.
pub const PLACE_AHEAD_NS: u64 = 2_000_000;
/// Leave a placement margin before ordinary clock corrections can cross
/// OBS's smoothing threshold on their own.
const RESET_FROM_NS: u64 = OBS_SMOOTHING_NS - PLACE_AHEAD_NS;
/// OBS counts samples, so rounding can leave a window one short that ends
/// just before the sound does here. Count it when judging a dropped queue.
const ROUNDING_NS: u64 = 100_000;

/// How far OBS's mixer has got: the end of the last window it mixed, and a
/// window's length, both in ns on OBS's clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mixed {
    pub until: u64,
    pub window: u64,
}

impl Mixed {
    fn can_place(self, timestamp: u64) -> bool {
        timestamp >= self.until.saturating_add(PLACE_AHEAD_NS)
    }
}

/// Where OBS will play a source's next audio sample, as OBS works it out.
/// One per source, for its whole life: OBS keeps its own across
/// reconnects, and a new connection's timestamps carry on from it or jump.
#[derive(Debug, Default)]
pub struct AudioTimeline {
    /// Where the samples handed so far end, by OBS's sample-after-sample
    /// count (`next_audio_ts_min` in libobs).
    next: Option<u64>,
    /// Start of a queue OBS began afresh, until the mixer first reaches it.
    placed: Option<u64>,
    /// How much later than that OBS plays them: a window for each window
    /// it mixed before they were there.
    late: u64,
    /// Where the sound ended when OBS last got a packet, `late` included.
    ends: u64,
    /// OBS's `pending_stop`: two such windows in a row set it and only a
    /// full one clears it, not a packet, so the next two can drop the queue.
    stopping: bool,
    /// How far OBS had mixed when it last got a packet.
    mixed: u64,
}

impl AudioTimeline {
    pub fn new() -> AudioTimeline {
        AudioTimeline::default()
    }

    fn shortfall_ns(&self, mixed: Mixed) -> u64 {
        self.next.map_or(0, |next| {
            mixed.until.saturating_sub(next.saturating_add(self.late))
        })
    }

    /// Whether `short` undersized mixes without new samples made libobs
    /// clear the queue and forget its place (`discard_if_stopped`): a packet
    /// appended then lands where the sound ended, in the past.
    fn dropped(&self, short: u64) -> bool {
        short >= if self.stopping { 2 } else { 3 }
    }

    /// Once the accumulated shift reaches the smoothing limit, a packet
    /// can reset OBS's clock at the end of the queued sound. Keep it if
    /// that point is still ahead of the mix and close to its target.
    fn resume_at(&self, target: u64, mixed: Option<Mixed>) -> Option<u64> {
        if self.late < RESET_FROM_NS {
            return None;
        }
        // Three 44.1 kHz windows fall 0.34 ms short of a fresh placement.
        let at = self.next?.checked_add(self.late.max(OBS_SMOOTHING_NS))?;
        (at >= target && at - target < SKIP_FROM_NS && mixed?.can_place(at)).then_some(at)
    }

    /// For a packet of `frames` samples at `rate` stamped `timestamp` (ns,
    /// on OBS's clock), handed over when OBS has mixed up to `mixed`: how
    /// many samples to add to it (negative: remove) before handing it to OBS
    /// stamped `timestamp`, or `None` to leave it out. Records where OBS
    /// will then play the next sample, so call it once per packet, in order,
    /// and hand OBS every packet it does not leave out. `mixed` is `None`
    /// while OBS's mixer is not known to run, and windows mixed past the
    /// audio are then not counted.
    pub fn adjust(
        &mut self,
        timestamp: u64,
        frames: u32,
        rate: u32,
        mixed: Option<Mixed>,
    ) -> Option<i32> {
        if rate == 0 || frames == 0 {
            return Some(0);
        }
        let mixed = mixed.filter(|m| m.window > 0);
        // Windows OBS mixed without enough audio since it last got a packet,
        // whatever was left out in between.
        let short = mixed.filter(|_| self.next.is_some()).map_or(0, |m| {
            (m.until + ROUNDING_NS)
                .saturating_sub(self.ends)
                .div_ceil(m.window)
        });
        if short == 0 && mixed.is_some_and(|m| m.until > self.mixed.max(self.placed.unwrap_or(0))) {
            self.stopping = false;
        }
        let dropped = self.dropped(short);
        let plays_at = match self.next {
            Some(next) if next.abs_diff(timestamp) < OBS_SMOOTHING_NS => {
                if let Some(mixed) = mixed {
                    // Wait for a fresh placement instead of appending to a
                    // cursor that may no longer exist, even at 96 kHz.
                    if dropped {
                        return None;
                    }
                    // Windows OBS mixed past the audio it had: each moved
                    // the source on a window, with nothing played. In a
                    // queue begun mid-window, only the time since was lost.
                    let missed = self.shortfall_ns(mixed).div_ceil(mixed.window) * mixed.window;
                    self.late += self.placed.map_or(missed, |start| {
                        missed.min(mixed.until.saturating_sub(start))
                    });
                    if self.placed.is_some_and(|start| mixed.until > start) {
                        self.placed = None;
                    }
                }
                // `late` counts windows since OBS last placed a packet.
                // Shortening packets catches playback up by advancing
                // `next` less, without reducing that count. Skip only the
                // remaining backlog or request a fresh placement.
                if self.late >= RESET_FROM_NS
                    || (self.late >= SKIP_FROM_NS
                        && (next + self.late).saturating_sub(timestamp) >= SKIP_FROM_NS)
                {
                    return None;
                }
                next
            }
            // OBS places the packet at its timestamp, which ends any
            // lateness too, unless its time has passed.
            _ => {
                if mixed.is_some_and(|m| !m.can_place(timestamp)) {
                    return None;
                }
                self.late = 0;
                // With its place kept, OBS fills the gap with silence from
                // there, and a short window costs all of it.
                self.placed = (self.next.is_none() || dropped).then_some(timestamp);
                timestamp
            }
        };
        // Positive: the packet would play before its time, so it needs
        // samples in front of the next one.
        let error = i128::from(timestamp) - i128::from(plays_at) - i128::from(self.late);
        let room = (frames as usize / SPAN_PER_STEP) as u32;
        let step = if error.unsigned_abs() <= u128::from(DEADBAND_NS) {
            0
        } else {
            let wanted = (error.unsigned_abs() / 500_000).clamp(1, u128::from(MAX_STEP)) as u32;
            wanted.min(room) as i32 * error.signum() as i32
        };
        let out = u64::from(frames.saturating_add_signed(step));
        // OBS's own arithmetic: `util_mul_div64(frames, 1e9, rate)`.
        let next = plays_at + out * 1_000_000_000 / u64::from(rate);
        self.next = Some(next);
        self.ends = next + self.late;
        self.stopping |= short >= 2;
        self.mixed = mixed.map_or(0, |m| m.until);
        Some(step)
    }
}

/// Room [`Lead`] leaves ahead of where OBS will have mixed: OBS's own
/// [`PLACE_AHEAD_NS`], and a millisecond for its audio thread waking late.
pub const LEAD_MARGIN_NS: u64 = PLACE_AHEAD_NS + 1_000_000;
/// More on top, for packets handed over a little later than the ones the
/// lead was picked from.
pub const LEAD_CUSHION_NS: u64 = 2_000_000;
/// [`Lead`] judges the lead packets need over spans this long.
pub const LEAD_SPAN_NS: u64 = 1_000_000_000;
/// The lead goes up when [`LEAD_UP_SPANS`] spans in a row want at least
/// this much more, and down when [`LEAD_DOWN_SPANS`] want at least
/// [`LEAD_DOWN_NS`] less: a hiccup in one span moves nothing (the timeline
/// handles it), and jitter within the cushion moves nothing either, so the
/// sound stays put.
pub const LEAD_UP_NS: u64 = 1_000_000;
pub const LEAD_DOWN_NS: u64 = 3_000_000;
pub const LEAD_UP_SPANS: usize = 2;
pub const LEAD_DOWN_SPANS: usize = 3;

/// How far ahead to stamp audio so OBS has it before mixing. Used for
/// immediate playback and when the picture delay no longer covers the
/// sender's audio buffering.
///
/// Such a packet arrives after its timestamp: a sender stamps a packet at
/// its first sample and sends it after its last. OBS's mixer runs about
/// now, less any audio buffering, so a packet stamped then is placed in the
/// past and OBS adds 21–42 ms of buffering to every source in OBS for the
/// rest of the session (`add_audio_buffering` in libobs); or, already
/// playing, it misses its window and plays a window late. Stamped `lead`
/// later, it plays that much after its timestamp instead, with OBS
/// untouched.
///
/// A packet needs how late it is handed over, less how far behind now OBS
/// mixes, plus [`LEAD_MARGIN_NS`]. The lead is what a connection's first
/// packet needs plus [`LEAD_CUSHION_NS`]; then, at the end of each
/// [`LEAD_SPAN_NS`], it follows the most a span's packets needed (plus the
/// cushion) when it has moved far enough for long enough.
#[derive(Debug, Default)]
pub struct Lead {
    lead: u64,
    /// When the span under way began; `None` before the first packet.
    span_from: Option<u64>,
    /// The most a packet of the span under way needed, plus the cushion.
    span_most: u64,
    /// The same for each finished span, newest last.
    spans: std::collections::VecDeque<u64>,
}

impl Lead {
    pub fn new() -> Lead {
        Lead::default()
    }

    /// The lead last picked; `None` before a connection's first packet.
    pub fn current(&self) -> Option<u64> {
        self.span_from.map(|_| self.lead)
    }

    /// For a new connection: picks again from its first packet.
    pub fn reset(&mut self) {
        *self = Lead::default();
    }

    /// The lead for a packet stamped `timestamp` handed over at `now`, with
    /// OBS mixing `lag` behind now (the end of the window it mixed last, as
    /// it finished it, against the time then). All in ns on OBS's clock.
    pub fn pick(&mut self, now: u64, timestamp: u64, lag: u64) -> u64 {
        self.update(now, Self::needed(now, timestamp, lag))
    }

    fn needed(now: u64, timestamp: u64, lag: u64) -> u64 {
        (i128::from(now) - i128::from(timestamp) - i128::from(lag)
            + i128::from(LEAD_MARGIN_NS + LEAD_CUSHION_NS))
        .clamp(0, i128::from(u64::MAX)) as u64
    }

    fn update(&mut self, now: u64, wants: u64) -> u64 {
        let Some(from) = self.span_from else {
            self.span_from = Some(now);
            self.span_most = wants;
            self.lead = wants;
            return self.lead;
        };
        if now.saturating_sub(from) >= LEAD_SPAN_NS {
            self.spans.push_back(std::mem::take(&mut self.span_most));
            if self.spans.len() > LEAD_DOWN_SPANS.max(LEAD_UP_SPANS) {
                self.spans.pop_front();
            }
            self.span_from = Some(now);
            let last = |n: usize| self.spans.iter().rev().take(n);
            if self.spans.len() >= LEAD_UP_SPANS
                && last(LEAD_UP_SPANS).all(|&most| most >= self.lead + LEAD_UP_NS)
            {
                self.lead = last(LEAD_UP_SPANS).copied().min().unwrap_or(self.lead);
            } else if self.spans.len() >= LEAD_DOWN_SPANS
                && last(LEAD_DOWN_SPANS).all(|&most| most + LEAD_DOWN_NS <= self.lead)
            {
                self.lead = last(LEAD_DOWN_SPANS).copied().max().unwrap_or(self.lead);
            }
        }
        self.span_most = self.span_most.max(wants);
        self.lead
    }
}

/// Receiver clock and OBS mixer progress at packet delivery, in ns.
#[derive(Clone, Copy, Debug)]
pub struct AudioClock {
    pub now: u64,
    pub mixed: Option<Mixed>,
    /// How far behind the clock OBS mixes, excluding scheduling jitter.
    pub lag: u64,
}

impl AudioClock {
    /// The last completed window decides whether OBS can place a packet
    /// now. Between callbacks, also compare with where the mixer would be
    /// if it woke now. Otherwise the mixer phase can hide repeated misses.
    fn late(self, stamp: u64) -> bool {
        self.mixed
            .is_some_and(|m| !m.can_place(stamp) || stamp < self.now.saturating_sub(self.lag))
    }
}

/// Audio timing for one OBS source. Keep OBS's sample position across
/// reconnects but learn the sender's buffering afresh on each connection.
#[derive(Default)]
pub struct Playout {
    timeline: AudioTimeline,
    lead: Lead,
    delay: Option<u64>,
    misses: Option<Misses>,
}

/// Missed deadlines close together can leave only fragments audible,
/// even when an occasional packet makes it through.
struct Misses {
    first: u64,
    last: u64,
    skipped: u64,
    group_start: u64,
    group: usize,
    peaks: [u64; 3],
}

impl Misses {
    // Packets released together after a stall provide one observation,
    // regardless of the size of the backlog. Require three groups, so
    // even a link that drains in two bursts won't move the sound.
    const GROUP_NS: u64 = 80_000_000;
    const RECOVER_NS: u64 = 200_000_000;
    // Keep once-a-second stalls together even when the next packet
    // falls just across the second boundary.
    const EXPIRE_NS: u64 = LEAD_SPAN_NS + Self::GROUP_NS;

    fn new(now: u64) -> Self {
        Self {
            first: now,
            last: now,
            skipped: 0,
            group_start: now,
            group: 0,
            peaks: [0; 3],
        }
    }

    fn record(&mut self, now: u64, needed: u64) -> Option<u64> {
        self.last = now;
        if self.group < 2 && now.saturating_sub(self.group_start) >= Self::GROUP_NS {
            self.group_start = now;
            self.group += 1;
        }
        self.peaks[self.group] = self.peaks[self.group].max(needed);
        if self.group < 2 || now.saturating_sub(self.first) < Self::RECOVER_NS {
            return None;
        }
        // Cover a peak seen twice, without letting one old backlog
        // set the audio delay for the next several seconds.
        self.peaks.sort_unstable();
        Some(self.peaks[1])
    }
}

impl Playout {
    pub fn reset_connection(&mut self) {
        self.lead.reset();
        self.delay = None;
        self.misses = None;
    }

    /// Audio delay from capture, when adapting to late audio.
    pub fn adaptive_delay(&self) -> Option<u64> {
        self.lead.current()
    }

    /// How far the last completed OBS mix reached past the samples queued
    /// for this connection, before scheduling the arriving packet. This
    /// estimates missing input to the mixer, not the length of a dropout.
    pub fn mixer_shortfall_ns(&self, clock: AudioClock) -> u64 {
        match (self.delay, clock.mixed) {
            (Some(_), Some(mixed)) if mixed.window > 0 => self.timeline.shortfall_ns(mixed),
            _ => 0,
        }
    }

    /// Packets left out in the current run of missed deadlines.
    pub fn skipped(&self) -> u64 {
        self.misses.as_ref().map_or(0, |m| m.skipped)
    }

    /// Returns the timestamp and sample adjustment to hand OBS together.
    /// A buffered source normally follows the picture exactly. If OBS on
    /// the sender adds buffering, every subsequent packet can miss that
    /// deadline. In either playback mode, increase the lead after three
    /// groups of misses spanning at least 200 ms on the receiver clock.
    /// Keep the picture delay as a floor.
    pub fn schedule(
        &mut self,
        capture: u64,
        frames: u32,
        rate: u32,
        delay: u64,
        clock: AudioClock,
    ) -> Option<(u64, i32)> {
        self.schedule_with_sender_hold(capture, frames, rate, delay, clock, 0)
    }

    /// Like [`schedule`](Self::schedule), using `sender_hold_ns` (persistent
    /// capture-to-send delay reported by the sender, or `0` if unavailable) to
    /// raise the adaptive lead immediately before packets miss deadlines.
    pub fn schedule_with_sender_hold(
        &mut self,
        capture: u64,
        frames: u32,
        rate: u32,
        delay: u64,
        clock: AudioClock,
        sender_hold_ns: u64,
    ) -> Option<(u64, i32)> {
        if self.delay != Some(delay) {
            let prev = self.delay;
            self.delay = Some(delay);
            self.misses = None;
            match (prev, delay) {
                (Some(old), new) if old > 0 && new > 0 => {
                    // Buffered picture delay shifted (e.g. A/V re-sync): keep
                    // any active adaptive lead that still exceeds `new`, and
                    // release it cleanly once `new` covers it.
                    if self.lead.current().is_some_and(|lead| lead <= new) {
                        self.lead.reset();
                    }
                }
                _ => self.lead.reset(),
            }
        }
        let mut stamp = capture.saturating_add(delay);
        if delay == 0 || self.lead.current().is_some() {
            let needed = self.lead.pick(clock.now, capture, clock.lag);
            if delay > 0 && needed <= delay {
                self.lead.reset();
            } else {
                stamp = capture.saturating_add(needed);
            }
        }
        // Pre-emptive adaptation: when the sender reports persistent audio
        // buffering/hold that would land behind OBS's placement margin even
        // before network transit, move ahead right away instead of waiting
        // for missed deadlines.
        if sender_hold_ns > 0 && clock.mixed.is_some() {
            const MAX_TRANSIT_HEADROOM_NS: u64 = 20_000_000;
            let effective = stamp.saturating_sub(capture);
            if sender_hold_ns.saturating_add(PLACE_AHEAD_NS) > effective.saturating_add(clock.lag) {
                let hint_needed = sender_hold_ns
                    .saturating_add(LEAD_MARGIN_NS + LEAD_CUSHION_NS)
                    .saturating_sub(clock.lag);
                let actual = Lead::needed(clock.now, capture, clock.lag);
                let target = hint_needed.max(actual.min(hint_needed + MAX_TRANSIT_HEADROOM_NS));
                self.misses = None;
                self.lead.reset();
                stamp = capture.saturating_add(self.lead.update(clock.now, target));
            }
        }
        // OBS can accept a late packet by playing it after the previous
        // samples. That still leaves a hole when the mixer runs out. Track
        // missed placement deadlines even on packets we can hand to OBS.
        if self
            .misses
            .as_ref()
            .is_some_and(|m| clock.now.saturating_sub(m.last) >= Misses::EXPIRE_NS)
        {
            self.misses = None;
        }
        // After a real miss, count packets that only just fit as
        // evidence of recurring pressure. Otherwise jitter can put
        // alternate stalls either side of the deadline and reset the
        // history. An active Lead already tracks these near misses.
        let near = self.misses.is_some()
            && self.lead.current().is_none()
            && clock.mixed.is_some()
            && Lead::needed(clock.now, capture, clock.lag) > delay;
        if near || clock.late(stamp) {
            let misses = self.misses.get_or_insert_with(|| Misses::new(clock.now));
            let needed = Lead::needed(clock.now, capture, clock.lag);
            if let Some(peak) = misses.record(clock.now, needed) {
                self.misses = None;
                if peak > stamp.saturating_sub(capture) {
                    self.lead.reset();
                    stamp = capture.saturating_add(self.lead.update(clock.now, peak));
                }
            }
        }
        // A backlog or stale timestamps in consecutive sampling spans
        // can move fresh audio far into the future. If the unused lead
        // alone would cost a full missed-deadline recovery period, learn
        // it afresh. Leave the picture delay and actual sender hold intact.
        if capture <= clock.now
            && stamp > capture.saturating_add(delay)
            && stamp
                > capture
                    .max(clock.now.saturating_sub(clock.lag))
                    .saturating_add(Misses::RECOVER_NS)
        {
            self.lead.reset();
            let needed = Lead::needed(clock.now, capture, clock.lag);
            stamp = capture.saturating_add(if needed > delay {
                self.lead.update(clock.now, needed)
            } else {
                delay
            });
        }
        let mut step = self.timeline.adjust(stamp, frames, rate, clock.mixed);
        if step.is_none()
            && let Some(at) = self.timeline.resume_at(stamp, clock.mixed)
        {
            stamp = at;
            step = self.timeline.adjust(stamp, frames, rate, clock.mixed);
        }
        if step.is_none()
            && let Some(misses) = &mut self.misses
        {
            misses.skipped += 1;
        }
        step.map(|step| (stamp, step))
    }
}

/// 4-point Catmull-Rom cubic Hermite interpolation between `y1` and `y2` at
/// fractional offset `t` in `[0.0, 1.0]`.
#[inline]
fn hermite(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

/// `plane` with `step` samples added (negative: removed), written to `out`.
/// Resamples across the entire packet using 4-point Catmull-Rom cubic Hermite
/// interpolation so small drift steps spread evenly across the whole packet
/// (~0.1% rate change for ±1 sample on 1024 frames) with minimal high-frequency
/// roll-off, while keeping the first and last samples exact so adjacent packets
/// join seamlessly without clicks.
pub fn stretch(plane: &[f32], step: i32, out: &mut Vec<f32>) {
    out.clear();
    let n = plane.len();
    let k = step.unsigned_abs() as usize;
    if step == 0 || n < k + 2 {
        out.extend_from_slice(plane);
        return;
    }
    let len = n
        .checked_add_signed(step as isize)
        .expect("n covers the step");
    out.reserve(len);
    let scale = (n - 1) as f64 / (len - 1) as f64;
    out.push(plane[0]);
    for j in 1..len - 1 {
        let x = j as f64 * scale;
        let i = (x as usize).min(n - 2);
        let t = (x - i as f64) as f32;
        let y0 = if i > 0 {
            plane[i - 1]
        } else {
            2.0 * plane[0] - plane[1]
        };
        let y1 = plane[i];
        let y2 = plane[i + 1];
        let y3 = if i + 2 < n {
            plane[i + 2]
        } else {
            2.0 * plane[n - 1] - plane[n - 2]
        };
        out.push(hermite(y0, y1, y2, y3, t));
    }
    out.push(plane[n - 1]);
}

#[cfg(test)]
mod tests {
    mod chaos;
    use super::*;

    const RATE: u32 = 48_000;
    const FRAMES: u32 = 1024;
    const MS: f64 = 1e6;

    /// OBS's rule for where a source's audio packet plays, kept apart from
    /// the code under test.
    #[derive(Default)]
    struct Obs {
        next: Option<u64>,
    }

    impl Obs {
        fn play(&mut self, timestamp: u64, frames: u32, rate: u32) -> u64 {
            let at = match self.next {
                Some(next) if next.abs_diff(timestamp) < 70_000_000 => next,
                _ => timestamp,
            };
            self.next = Some(at + u64::from(frames) * 1_000_000_000 / u64::from(rate));
            at
        }
    }

    /// A sender whose clock runs `ppm` fast sends `FRAMES`-sample packets
    /// whose timestamps, on the receiver's clock, step by a packet's time
    /// less `ppm`. Returns the largest |played − stamped| after `settle_s`
    /// and the number of times OBS played a packet at its timestamp after
    /// the first.
    fn run(ppm: f64, seconds: f64, settle_s: f64, jump: Option<(f64, i64)>) -> (f64, usize) {
        let mut timeline = AudioTimeline::new();
        let mut obs = Obs::default();
        let packet_ns = f64::from(FRAMES) * 1e9 / f64::from(RATE) / (1.0 + ppm * 1e-6);
        let t0 = 10_000_000_000u64;
        let (mut worst, mut retimed) = (0.0f64, 0usize);
        let packets = (seconds * 1e9 / packet_ns) as u64;
        for i in 0..packets {
            let t = i as f64 * packet_ns;
            let shift = jump.map_or(0, |(at_s, by)| if t >= at_s * 1e9 { by } else { 0 });
            let timestamp = (t0 as i64 + t as i64 + shift) as u64;
            let step = timeline
                .adjust(timestamp, FRAMES, RATE, None)
                .expect("never left out");
            let frames = FRAMES.saturating_add_signed(step);
            let expected_next = obs.next;
            let played = obs.play(timestamp, frames, RATE);
            if i > 0 && expected_next != Some(played) {
                retimed += 1;
            }
            if t >= settle_s * 1e9 {
                worst = worst.max((played as f64 - timestamp as f64).abs());
            }
        }
        (worst, retimed)
    }

    #[test]
    fn exact_timestamps_are_left_alone() {
        let mut timeline = AudioTimeline::new();
        for i in 0..10_000u64 {
            let timestamp = 1_000_000_000 + i * u64::from(FRAMES) * 1_000_000_000 / u64::from(RATE);
            assert_eq!(
                timeline.adjust(timestamp, FRAMES, RATE, None),
                Some(0),
                "packet {i}"
            );
        }
    }

    #[test]
    fn windows_missed_across_a_left_out_packet_wait_for_a_fresh_placement() {
        const WINDOW: u64 = 20_000_000;
        let mixed = |until| {
            Some(Mixed {
                until,
                window: WINDOW,
            })
        };
        let start = 1_000_000_000;
        let mut timeline = AudioTimeline::new();
        assert_eq!(
            timeline.adjust(start, 960, RATE, mixed(start - WINDOW)),
            Some(0)
        );
        // Two windows past the 20 ms of sound, and a packet too old to use.
        let next = start + 20_000_000;
        assert_eq!(
            timeline.adjust(next, 960, RATE, mixed(next + 2 * WINDOW)),
            None
        );
        // A third: OBS has dropped its place, so a packet close to it would
        // be put there, in the past.
        let mixed = mixed(next + 3 * WINDOW);
        assert_eq!(timeline.adjust(next + 65_000_000, 960, RATE, mixed), None);
        assert_eq!(
            timeline.adjust(next + 85_000_000, 960, RATE, mixed),
            Some(0)
        );
    }

    #[test]
    fn eight_hours_of_a_clock_off_keep_the_sound_on_its_timestamps() {
        for ppm in [100.0, -100.0, 500.0, -500.0, 900.0, -900.0] {
            let (worst, retimed) = run(ppm, 8.0 * 3600.0, 0.0, None);
            assert!(worst < 0.6 * MS, "{ppm:+} ppm: worst {:.3} ms", worst / MS);
            assert_eq!(retimed, 0, "{ppm:+} ppm: OBS jumped the sound");
        }
    }

    #[test]
    fn uncorrected_a_fast_clock_makes_obs_jump_the_sound() {
        // What the plugin did before: the model shows the bug it fixes.
        let mut obs = Obs::default();
        let packet_ns = f64::from(FRAMES) * 1e9 / f64::from(RATE) / (1.0 + 500e-6);
        let mut worst = 0.0f64;
        for i in 0..(200e9 / packet_ns) as u64 {
            let timestamp = 10_000_000_000 + (i as f64 * packet_ns) as u64;
            let played = obs.play(timestamp, FRAMES, RATE);
            worst = worst.max(played as f64 - timestamp as f64);
        }
        assert!(worst > 60.0 * MS, "worst {:.1} ms", worst / MS);
    }

    #[test]
    fn a_delay_change_under_70_ms_is_caught_up_in_seconds() {
        // OBS would smooth a 30 ms step away for good; corrected, the sound
        // reaches the new delay within 5 s and stays there.
        let (worst, retimed) = run(100.0, 60.0, 15.0, Some((10.0, 30_000_000)));
        assert!(
            worst < 0.6 * MS,
            "worst {:.3} ms from 5 s after",
            worst / MS
        );
        assert_eq!(retimed, 0);
    }

    #[test]
    fn a_jump_obs_takes_is_followed_not_corrected() {
        // A sender gone 2 s: OBS plays the next packet at its timestamp, and
        // so does the timeline, with nothing to add.
        let mut timeline = AudioTimeline::new();
        let packet = u64::from(FRAMES) * 1_000_000_000 / u64::from(RATE);
        for i in 0..100 {
            timeline.adjust(1_000_000_000 + i * packet, FRAMES, RATE, None);
        }
        assert_eq!(
            timeline.adjust(
                1_000_000_000 + 100 * packet + 2_000_000_000,
                FRAMES,
                RATE,
                None
            ),
            Some(0)
        );
        assert_eq!(
            timeline.adjust(
                1_000_000_000 + 101 * packet + 2_000_000_000,
                FRAMES,
                RATE,
                None
            ),
            Some(0)
        );
    }

    #[test]
    fn missing_the_first_partial_mix_only_loses_the_remainder_of_that_window() {
        let mut timeline = AudioTimeline::new();
        // 10 ms of samples queued with 12 ms remaining in the first
        // window. OBS rolls all 10 ms forward to the next window.
        let first = 1_000_000_000;
        assert_eq!(timeline.adjust(first, 480, RATE, None), Some(0));
        let mixed = Mixed {
            until: first + 12_000_000,
            window: 21_333_333,
        };
        // A 12 ms lead increase already accounts for the entire hole.
        assert_eq!(
            timeline.adjust(first + 22_000_000, 1024, RATE, Some(mixed)),
            Some(0)
        );
    }

    #[test]
    fn three_empty_mixes_can_discard_the_queue_even_below_40_ms() {
        let mut timeline = AudioTimeline::new();
        let first = 1_000_000_000;
        let rate = 96_000;
        let window = 1_024_000_000_000 / u64::from(rate);
        assert_eq!(timeline.adjust(first, 1024, rate, None), Some(0));
        // After the first partial mix, a few samples remain. Three
        // undersized mixes can clear them and reset OBS's audio cursor.
        let next = first + window;
        let mixed = Mixed {
            until: next + 2 * window + window / 2,
            window,
        };
        assert_eq!(timeline.adjust(next, 1024, rate, Some(mixed)), None);
        assert_eq!(
            timeline.adjust(next + window, 1024, rate, Some(mixed)),
            None
        );
        assert_eq!(
            timeline.adjust(next + 7 * window, 1024, rate, Some(mixed)),
            Some(0)
        );
    }

    #[test]
    fn short_packets_are_not_stretched_past_their_length() {
        let mut timeline = AudioTimeline::new();
        timeline.adjust(1_000_000_000, 32, RATE, None);
        // 5 ms early, but 32 samples have no room for a 64-sample stretch.
        assert_eq!(timeline.adjust(1_005_666_667, 32, RATE, None), Some(0));
        assert!(timeline.adjust(1_005_666_667 + 666_666, 128, RATE, None) > Some(0));
    }

    /// One source in OBS's mixer, as libobs works: a packet within 70 ms
    /// of where the queued samples end goes on the end of the source's
    /// queue, one further off is placed at its timestamp; each 1024-sample
    /// window plays the front of the queue from where the source is, or,
    /// when the queue does not hold all of the window, plays nothing and
    /// moves the source on a window.
    #[derive(Default)]
    struct Mixer {
        next: Option<u64>,
        at: Option<u64>,
        /// Each queued sample's intended time.
        queue: std::collections::VecDeque<f64>,
        /// The end of the last window mixed.
        mixed: u64,
        /// Packets placed before `mixed`, each of which makes OBS add
        /// audio buffering for every source.
        placed_late: u32,
    }

    impl Mixer {
        fn output(&mut self, timestamp: u64, intended: impl Iterator<Item = f64>) {
            let before = self.queue.len();
            self.queue.extend(intended);
            let frames = (self.queue.len() - before) as u64;
            let label = match self.next {
                Some(next) if next.abs_diff(timestamp) < 70_000_000 => next,
                _ => {
                    if timestamp < self.mixed {
                        self.placed_late += 1;
                    }
                    self.queue.drain(..before);
                    self.at = Some(timestamp);
                    timestamp
                }
            };
            self.next = Some(label + frames * 1_000_000_000 / u64::from(RATE));
        }

        /// Mixes the window `start..end`; the worst |played − intended| of
        /// what it played.
        fn mix(&mut self, start: u64, end: u64) -> f64 {
            self.mixed = end;
            let Some(at) = self.at.filter(|&at| at < end) else {
                return 0.0;
            };
            let from = at.max(start);
            let need = (((end - from) * u64::from(RATE) + 500_000_000) / 1_000_000_000) as usize;
            self.at = Some(end);
            if self.queue.len() < need {
                return 0.0;
            }
            (0..need)
                .map(|j| {
                    let intended = self.queue.pop_front().expect("queued");
                    let played = from as f64 + j as f64 * 1e9 / f64::from(RATE);
                    (played - intended).abs()
                })
                .fold(0.0, f64::max)
        }
    }

    /// Packets of `FRAMES` samples from a sender `ppm` fast, each arriving
    /// 17 ms before its timestamp except during `stalls` (start s, length
    /// s), whose packets all arrive at the stall's end; OBS mixes each
    /// window 0.5 ms after it ends. Returns the worst |played − intended|
    /// from `from_s` on. `count` passes OBS's progress to the timeline.
    fn mixed_run(ppm: f64, seconds: f64, stalls: &[(f64, f64)], count: bool, from_s: f64) -> f64 {
        let t0 = 10_000_000_000u64;
        let packet_ns = f64::from(FRAMES) * 1e9 / f64::from(RATE) / (1.0 + ppm * 1e-6);
        let window = |k: u64| t0 - 5_000_000 + k * 1024 * 1_000_000_000 / u64::from(RATE);
        let mut playout = Playout::default();
        let mut mixer = Mixer::default();
        let (mut packet, mut k, mut worst) = (0u64, 1u64, 0.0f64);
        let mut mixed_until = window(0);
        loop {
            let timestamp = t0 + (packet as f64 * packet_ns) as u64;
            let mut arrives = timestamp as f64 - 17e6;
            for &(at, length) in stalls {
                let (at, end) = (t0 as f64 + at * 1e9, t0 as f64 + (at + length) * 1e9);
                if (at..end).contains(&arrives) {
                    arrives = end;
                }
            }
            let mix_at = window(k) as f64 + 0.5e6;
            if mix_at <= arrives {
                let w = mixer.mix(window(k - 1), window(k));
                if window(k) as f64 >= t0 as f64 + from_s * 1e9 {
                    worst = worst.max(w);
                }
                mixed_until = window(k);
                k += 1;
                continue;
            }
            if timestamp as f64 > t0 as f64 + seconds * 1e9 {
                assert_eq!(mixer.placed_late, 0, "OBS would add audio buffering");
                return worst;
            }
            let mixed = count.then_some(Mixed {
                until: mixed_until,
                window: window(1) - window(0),
            });
            let clock = AudioClock {
                now: arrives as u64,
                mixed,
                lag: 500_000,
            };
            const DELAY: u64 = 40_000_000;
            let Some((stamp, step)) =
                playout.schedule(timestamp - DELAY, FRAMES, RATE, DELAY, clock)
            else {
                packet += 1;
                continue;
            };
            assert_eq!(
                stamp, timestamp,
                "a transient stall changed the audio delay"
            );
            let out = FRAMES.saturating_add_signed(step);
            let spacing = f64::from(FRAMES) / f64::from(out) * 1e9 / f64::from(RATE);
            mixer.output(
                timestamp,
                (0..out).map(|j| timestamp as f64 + f64::from(j) * spacing),
            );
            packet += 1;
        }
    }

    #[test]
    fn uncorrected_a_stall_makes_obs_play_the_sound_late_for_good() {
        // What the plugin did before: 60 ms without audio puts it a window
        // (21.3 ms) behind, 150 ms several.
        let one = mixed_run(0.0, 30.0, &[(10.0, 0.06)], false, 12.0);
        assert!((20.0 * MS..23.0 * MS).contains(&one), "{:.1} ms", one / MS);
        let more = mixed_run(0.0, 30.0, &[(10.0, 0.15)], false, 12.0);
        assert!(more > 40.0 * MS, "{:.1} ms", more / MS);
    }

    #[test]
    fn after_a_stall_the_sound_returns_to_its_timestamps() {
        for (ppm, stalls) in [
            (0.0, vec![(10.0, 0.06)]),
            (0.0, vec![(10.0, 0.15)]),
            (300.0, vec![(10.0, 0.06), (20.0, 0.1)]),
            (-300.0, vec![(10.0, 0.04), (20.0, 0.2)]),
        ] {
            let before = mixed_run(ppm, 9.9, &[], true, 2.0);
            assert!(
                before < 0.6 * MS,
                "{ppm:+} ppm before: {:.3} ms",
                before / MS
            );
            let after = mixed_run(ppm, 40.0, &stalls, true, stalls.last().unwrap().0 + 6.0);
            assert!(
                after < 0.6 * MS,
                "{ppm:+} ppm {stalls:?}: {:.3} ms",
                after / MS
            );
        }
    }

    #[test]
    fn audio_that_arrives_in_time_counts_no_window() {
        let worst = mixed_run(100.0, 600.0, &[], true, 2.0);
        assert!(worst < 0.6 * MS, "{:.3} ms", worst / MS);
    }

    #[test]
    fn mixer_shortfall_reports_only_the_uncovered_part_before_recovery() {
        let mut playout = Playout::default();
        let first = 10_000_000_000;
        let delay = 37_000_000;
        let next = first + 21_333_333;
        let early = mix_clock(first + 26_000_000, 0, 0);
        assert_eq!(playout.mixer_shortfall_ns(early), 0);
        assert_eq!(
            playout.schedule(first, 1024, RATE, delay, early),
            Some((first + delay, 0))
        );
        // Packet timestamps are continuous, but the last mix needed 7 ms
        // of the second packet before it arrived.
        let late = mix_clock(next + delay + 8_000_000, 0, 1_000_000);
        assert_eq!(playout.mixer_shortfall_ns(late), 7_000_000);
        assert!(playout.schedule(next, 1024, RATE, delay, late).is_some());
        assert_eq!(playout.mixer_shortfall_ns(late), 0);
        playout.reset_connection();
        assert_eq!(
            playout.mixer_shortfall_ns(mix_clock(first + 1_000_000_000, 0, 0)),
            0
        );
    }

    #[test]
    fn isolated_misses_can_reset_obs_timing_without_discarding_audio() {
        // Each miss runs 10 ms into the next packet. By the time the
        // packet arrives it can still complete the following mix.
        for rate in [44_100, 48_000] {
            let mut playout = Playout::default();
            let window = 1_024_000_000_000 / u64::from(rate);
            let first = 10_000_000_000;
            let delay = 40_000_000;
            let mut until = first + delay + 10_000_000 - 2 * window;
            let mut now = first;
            for i in 0..1500 {
                let capture = first + i * window;
                let late = i % 300 == 100;
                now = now.max(capture + if late { 51_000_000 } else { 24_000_000 });
                while until + window <= now {
                    until += window;
                }
                let clock = AudioClock {
                    now,
                    mixed: Some(Mixed { until, window }),
                    lag: 0,
                };
                let (stamp, _) = playout
                    .schedule(capture, 1024, rate, delay, clock)
                    .unwrap_or_else(|| panic!("{rate} Hz, dropped packet {i}"));
                let target = capture + delay;
                if stamp != target {
                    assert!(stamp >= until + PLACE_AHEAD_NS);
                    assert!((target..=target + window + 2_000_000).contains(&stamp));
                }
            }
        }
    }

    /// One 1024-sample OBS mix at 48 kHz, observed `phase` ns after its
    /// callback with `lag` ns of buffering on the receiving PC.
    fn mix_clock(now: u64, lag: u64, phase: u64) -> AudioClock {
        AudioClock {
            now,
            mixed: Some(Mixed {
                until: now - lag - phase,
                window: 21_333_333,
            }),
            lag,
        }
    }

    #[test]
    fn buffered_sound_recovers_after_each_increase_in_sender_buffering() {
        // Raw OBS audio arrives a block after its first sample, plus the
        // sender's buffering and 1 ms transport. Video keeps its 30 ms delay.
        let block = |i: u64| i * 1024 * 1_000_000_000 / 48_000;
        for phase in [0, 7_000_000, 20_000_000] {
            let mut playout = Playout::default();
            let mut obs = Obs::default();
            for i in 0..600 {
                let added = match i {
                    0..141 => 0,
                    141..300 => 4,
                    _ => 8,
                };
                let capture = 10_000_000_000 + block(i);
                let now = 10_000_000_000 + block(i + 1 + added) + 1_000_000;
                let clock = mix_clock(now, 0, phase);
                let packet = playout.schedule(capture, FRAMES, RATE, 30_000_000, clock);
                // Allow 300 ms to establish a new delay at each change.
                if !(141..155).contains(&i) && !(300..314).contains(&i) {
                    assert!(packet.is_some(), "silent at packet {i}, phase {phase}");
                }
                if let Some((stamp, step)) = packet {
                    let played = obs.play(stamp, FRAMES.saturating_add_signed(step), RATE);
                    assert!(played >= now - phase, "OBS would add buffering at {i}");
                    if added == 0 {
                        assert_eq!(stamp, capture + 30_000_000);
                    } else {
                        assert!(played <= now + 10_000_000, "excess delay at {i}");
                    }
                }
            }
        }
    }

    #[test]
    fn buffered_sound_recovers_when_some_packets_still_make_the_mix() {
        // Delay now just covers the sender's buffering. Every 150 ms
        // four packets arrive together, then regular delivery resumes.
        for phase in [0, 7_000_000, 20_000_000] {
            let mut playout = Playout::default();
            let mut heard = 0;
            for i in 0..360u64 {
                let capture = 10_000_000_000 + i * 1_000_000_000 / 60;
                let late = 55_000_000u64.saturating_sub((i % 9) * 1_000_000_000 / 60);
                let now = capture + late + if i < 120 { 165_000_000 } else { 265_000_000 };
                let clock = mix_clock(now, 0, phase);
                let packet = playout.schedule(capture, 800, RATE, 265_000_000, clock);
                if i >= 240 && packet.is_some() {
                    heard += 1;
                }
            }
            assert_eq!(heard, 120, "phase {phase}");
        }
    }

    // The picture can almost cover an increase in audio buffering. OBS
    // accepts enough packets between dropouts that a run of rejected
    // packets alone never triggers recovery. Check what the mixer plays.
    fn check_intermittent_audio(frames: u32, delay: u64, delivery: u64, added: u64, jitter: u64) {
        // Change the sender after 240 packets. Allow 60 packets to
        // settle, then require continuous playback for the remaining 180.
        const CHANGE: u64 = 240;
        const SETTLED: u64 = CHANGE + 60;
        const START: u64 = 10_000_000_000;
        let ns = |samples: u64| samples * 1_000_000_000 / u64::from(RATE);
        let window = ns(1024);
        for phase in 0..10 {
            let mut mixer = Mixer::default();
            let mut playout = Playout::default();
            let mut end = START - window + phase * window / 10;
            let mut lost = 0;
            let mut silent = 0;
            for i in 0..480 {
                let capture = START + ns(i * u64::from(frames));
                let now = capture
                    + delivery
                    + (i * 73 % 101) * jitter / 100
                    + if i >= CHANGE { added } else { 0 };
                while end + window <= now {
                    let before = mixer.queue.len();
                    mixer.mix(end, end + window);
                    if i >= SETTLED && mixer.queue.len() == before {
                        silent += 1;
                    }
                    end += window;
                }
                let clock = mix_clock(now, 0, now - end);
                let Some((stamp, step)) = playout.schedule(capture, frames, RATE, delay, clock)
                else {
                    if !(CHANGE..SETTLED).contains(&i) {
                        lost += 1;
                    }
                    continue;
                };
                if i < CHANGE {
                    assert_eq!(stamp, capture + delay);
                } else {
                    assert!(stamp >= capture + delay);
                    assert!(stamp <= capture + delivery + added + jitter + 10_000_000);
                }
                let out = frames.saturating_add_signed(step);
                mixer.output(stamp, std::iter::repeat_n(stamp as f64, out as usize));
            }
            assert_eq!(mixer.placed_late, 0, "OBS added buffering at phase {phase}");
            assert_eq!(
                (lost, silent),
                (0, 0),
                "rejected packets and silent mixer windows at phase {phase}"
            );
        }
    }

    #[test]
    fn buffered_audio_just_past_the_picture_delay_stays_audible() {
        // The 60 Hz OBS smoke test, with 11 ms delivery and a 100 ms step.
        for delay in [95_000_000, 110_000_000] {
            check_intermittent_audio(800, delay, 11_000_000, 100_000_000, 0);
        }
    }

    #[test]
    fn buffered_obs_blocks_stay_audible_with_jitter_after_a_buffering_step() {
        // Real OBS blocks, 22–28 ms old at delivery, then four extra windows.
        for delay in [95_000_000, 110_000_000] {
            check_intermittent_audio(1024, delay, 22_000_000, 85_333_333, 6_000_000);
        }
    }

    #[test]
    fn buffered_audio_can_start_inside_the_placement_margin() {
        // Each packet is 1 ms ahead of the mix, but OBS needs 2 ms
        // to place it at startup. Waiting for an already-past timestamp
        // would leave this source silent indefinitely.
        let mut playout = Playout::default();
        for i in 0..100 {
            let capture = 10_000_000_000 + i * 21_333_333;
            let clock = mix_clock(capture + 22_000_000, 0, 0);
            let packet = playout.schedule(capture, FRAMES, RATE, 23_000_000, clock);
            if i >= 15 {
                assert!(packet.is_some(), "silent at packet {i}");
            }
        }
    }

    #[test]
    fn receiver_buffering_can_already_cover_the_sender_delay() {
        let mut playout = Playout::default();
        for i in 0..200 {
            let capture = 10_000_000_000 + i * 21_333_333;
            let clock = mix_clock(capture + 111_000_000, 21_333_333, 0);
            let packet = playout.schedule(capture, FRAMES, RATE, 95_000_000, clock);
            assert_eq!(packet, Some((capture + 95_000_000, 0)));
        }
    }

    #[test]
    fn buffered_sound_can_start_late_and_rejoin_the_picture() {
        // The sender is already buffering four windows when we connect.
        // Later the receiving mixer gains the same buffering, so the
        // original picture delay is enough again.
        let mut playout = Playout::default();
        for i in 0..500 {
            let capture = 10_000_000_000 + i * 21_333_333;
            let now = capture + 108_000_000;
            let lag = if i < 100 { 0 } else { 85_333_332 };
            let clock = mix_clock(now, lag, 0);
            let packet = playout.schedule(capture, FRAMES, RATE, 30_000_000, clock);
            if i >= 15 {
                let (stamp, _) = packet.expect("continuous audio after startup");
                assert!(stamp >= now - lag);
                if i >= 350 {
                    assert_eq!(stamp, capture + 30_000_000);
                }
            }
        }
    }

    #[test]
    fn reconnecting_does_not_carry_over_the_previous_senders_buffering() {
        let mut playout = Playout::default();
        for i in 0..50 {
            let capture = 10_000_000_000 + i * 21_333_333;
            let clock = mix_clock(capture + 108_000_000, 0, 0);
            let packet = playout.schedule(capture, FRAMES, RATE, 30_000_000, clock);
            if i >= 15 {
                assert!(packet.unwrap().0 > capture + 100_000_000);
            }
        }
        playout.reset_connection();
        let capture = 20_000_000_000;
        let clock = mix_clock(capture + 23_000_000, 0, 0);
        assert_eq!(
            playout.schedule(capture, FRAMES, RATE, 30_000_000, clock),
            Some((capture + 30_000_000, 0))
        );
    }

    #[test]
    fn a_stalled_link_delivering_two_bursts_keeps_the_picture_delay() {
        let mut playout = Playout::default();
        let mut heard = 0;
        for i in 0..200 {
            let capture = 10_000_000_000 + i * 21_333_333;
            // A few packets slip through halfway through a half-second stall.
            let now = match i {
                50..55 => 11_320_000_000,
                55..75 => 11_600_000_000,
                _ => capture + 22_000_000,
            };
            let clock = mix_clock(now, 0, 1_000_000);
            if let Some((stamp, _)) = playout.schedule(capture, FRAMES, RATE, 30_000_000, clock) {
                assert_eq!(stamp, capture + 30_000_000, "packet {i}");
                if i >= 80 {
                    heard += 1;
                }
            }
        }
        assert_eq!(heard, 120);
    }

    /// "Show frames as soon as they arrive": packets of `FRAMES` samples,
    /// each arriving `late_ms` after its timestamp plus up to 2 ms of
    /// jitter, as a real sender's do (sent after their last sample); OBS
    /// mixes each window 0.5 ms after it ends. With `lead`, stamped that
    /// much later and OBS's progress passed to the timeline; without, as
    /// the plugin did before. Returns the worst |played − stamped| from
    /// 3 s on, the times OBS placed a packet behind its mix (each adds audio
    /// buffering), and the lead at 3 s and at the end.
    fn immediate_run(late_ms: f64, lead: bool) -> (f64, u32, u64, u64) {
        let t0 = 10_000_000_000u64;
        let packet = u64::from(FRAMES) * 1_000_000_000 / u64::from(RATE);
        let window = |k: u64| t0 - 7_000_000 + k * packet;
        let (mut timeline, mut mixer, mut picker) =
            (AudioTimeline::new(), Mixer::default(), Lead::new());
        let (mut i, mut k, mut worst) = (0u64, 1u64, 0.0f64);
        let mut mixed_until = window(0);
        let mut lead_at_3s = 0;
        let mut last_lead = 0;
        loop {
            let timestamp = t0 + i * packet;
            // A fixed scatter of 0–2 ms.
            let jitter = (i * 7919 % 2000) as f64 * 1e3;
            let arrives = timestamp as f64 + late_ms * MS + jitter;
            let mix_at = window(k) as f64 + 0.5e6;
            if mix_at <= arrives {
                let w = mixer.mix(window(k - 1), window(k));
                if window(k) >= t0 + 3_000_000_000 {
                    worst = worst.max(w);
                }
                mixed_until = window(k);
                k += 1;
                continue;
            }
            if timestamp > t0 + 30_000_000_000 {
                return (worst, mixer.placed_late, lead_at_3s, last_lead);
            }
            let ahead = if lead {
                picker.pick(arrives as u64, timestamp, 500_000)
            } else {
                0
            };
            if timestamp <= t0 + 3_000_000_000 {
                lead_at_3s = ahead;
            }
            last_lead = ahead;
            let stamped = timestamp + ahead;
            // Unstamped, as before, the mixer was not passed either.
            let mixed = lead.then_some(Mixed {
                until: mixed_until,
                window: packet,
            });
            i += 1;
            let Some(step) = timeline.adjust(stamped, FRAMES, RATE, mixed) else {
                continue;
            };
            let out = FRAMES.saturating_add_signed(step);
            let spacing = f64::from(FRAMES) / f64::from(out) * 1e9 / f64::from(RATE);
            mixer.output(
                stamped,
                (0..out).map(|j| stamped as f64 + f64::from(j) * spacing),
            );
        }
    }

    #[test]
    fn unstamped_audio_after_its_timestamp_makes_obs_add_buffering() {
        // What the plugin did before: a real sender's packets land behind
        // OBS's mix.
        let (_, placed_late, _, _) = immediate_run(23.3, false);
        assert!(placed_late > 0);
    }

    #[test]
    fn audio_stamped_with_the_lead_lands_ahead_of_the_mix_and_stays() {
        for late_ms in [1.0, 23.3, 60.0] {
            let (worst, placed_late, at_3s, end) = immediate_run(late_ms, true);
            assert_eq!(placed_late, 0, "{late_ms} ms late");
            assert!(worst < 0.6 * MS, "{late_ms} ms late: {:.3} ms", worst / MS);
            assert_eq!(at_3s, end, "{late_ms} ms late: the lead moved");
            // Late by up to 2 ms more, less OBS's 0.5 ms, plus the room.
            let most = (late_ms + 2.0 - 0.5) * MS + (LEAD_MARGIN_NS + LEAD_CUSHION_NS) as f64;
            assert!(
                (end as f64) <= most && end as f64 > most - 2.0 * MS,
                "{late_ms} ms late: lead {:.1} ms",
                end as f64 / MS
            );
        }
    }

    #[test]
    fn the_lead_ignores_a_hiccup_and_follows_a_lasting_change() {
        const MS: u64 = 1_000_000;
        const ROOM: u64 = LEAD_MARGIN_NS + LEAD_CUSHION_NS;
        /// Packets every 20 ms for `seconds`, each handed over `late`
        /// after its timestamp; OBS mixes with no lag. The last lead.
        fn run(lead: &mut Lead, at: &mut u64, seconds: u64, late: u64) -> u64 {
            let mut picked = 0;
            for _ in 0..seconds * 50 {
                *at += 20 * MS;
                picked = lead.pick(*at + late, *at, 0);
            }
            picked
        }
        let (mut lead, mut at) = (Lead::new(), 0);
        assert_eq!(run(&mut lead, &mut at, 3, 10 * MS), 10 * MS + ROOM);
        // One packet 200 ms late: not followed.
        at += 20 * MS;
        lead.pick(at + 200 * MS, at, 0);
        assert_eq!(run(&mut lead, &mut at, 3, 10 * MS), 10 * MS + ROOM);
        // A little later, within the cushion: not followed either.
        assert_eq!(run(&mut lead, &mut at, 4, 10 * MS + MS / 2), 10 * MS + ROOM);
        // 20 ms late for good: followed within three spans.
        assert_eq!(run(&mut lead, &mut at, 3, 20 * MS), 20 * MS + ROOM);
        // 2 ms less: within the down step, kept.
        assert_eq!(run(&mut lead, &mut at, 5, 18 * MS), 20 * MS + ROOM);
        // Back to 10 ms: followed within four spans.
        assert_eq!(run(&mut lead, &mut at, 4, 10 * MS), 10 * MS + ROOM);
        // OBS buffering more than the lateness: no lead.
        let mut buffered = Lead::new();
        assert_eq!(buffered.pick(1_000 * MS + 10 * MS, 1_000 * MS, 42 * MS), 0);
    }

    #[test]
    fn stretch_resamples_full_packet_cubically_and_keeps_endpoints_exact() {
        let plane: Vec<f32> = (0..1024).map(|i| (i as f32 * 0.37).sin()).collect();
        let mut out = Vec::new();
        for step in [1, 3, 8, -1, -3, -8] {
            stretch(&plane, step, &mut out);
            assert_eq!(out.len() as i32, 1024 + step);
            assert_eq!(out[0], plane[0], "step {step} start");
            assert_eq!(
                out[out.len() - 1],
                plane[plane.len() - 1],
                "step {step} end"
            );
        }
        // High-frequency tones stretched by +1 sample across 1024 frames should
        // track the ideal resampled waveform much more closely than linear
        // interpolation (>50 dB SNR at 4 kHz, >25 dB SNR at 10 kHz).
        for (freq_hz, min_snr_db) in [(4_000.0, 50.0), (10_000.0, 25.0)] {
            let omega = 2.0 * std::f64::consts::PI * freq_hz / 48_000.0;
            let tone: Vec<f32> = (0..1024).map(|i| (i as f64 * omega).sin() as f32).collect();
            stretch(&tone, 1, &mut out);
            let scale = 1023.0 / 1024.0;
            let (mut sig, mut err) = (0.0f64, 0.0f64);
            for (j, &sample) in out.iter().enumerate() {
                let ideal = (j as f64 * scale * omega).sin();
                sig += ideal * ideal;
                let d = f64::from(sample) - ideal;
                err += d * d;
            }
            let snr_db = 10.0 * (sig / err).log10();
            assert!(
                snr_db > min_snr_db,
                "cubic stretch {freq_hz} Hz SNR too low: {snr_db:.1} dB"
            );
        }
    }

    #[test]
    fn stretch_keeps_a_constant_constant_and_a_ramp_rising() {
        let mut out = Vec::new();
        stretch(&[0.25; 800], 2, &mut out);
        assert!(out.iter().all(|&v| (v - 0.25).abs() < 1e-6));
        let ramp: Vec<f32> = (0..800).map(|i| i as f32).collect();
        stretch(&ramp, -2, &mut out);
        assert!(out.windows(2).all(|w| w[1] > w[0]));
        stretch(&ramp, 0, &mut out);
        assert_eq!(out, ramp);
    }

    #[test]
    fn sender_hold_hint_adapts_immediately_without_dropping_packets() {
        const MS_U64: u64 = 1_000_000;
        const BLOCK: u64 = 1_024_000_000_000 / 48_000;
        let mut playout = Playout::default();
        let delay = 40 * MS_U64;
        let t0 = 10_000 * MS_U64;

        // Connect to a sender that already has 106 ms of OBS audio buffering
        // (hold = 127 ms) and receiver OBS has 42 ms of audio buffering.
        let capture = t0;
        let now = capture + 129 * MS_U64;
        let clock = AudioClock {
            now,
            mixed: Some(Mixed {
                until: now - 42 * MS_U64,
                window: BLOCK,
            }),
            lag: 42 * MS_U64,
        };
        let (stamp, _step) = playout
            .schedule_with_sender_hold(capture, FRAMES, RATE, delay, clock, 127 * MS_U64)
            .expect("first packet must be accepted, not skipped");
        assert!(
            stamp >= clock.mixed.unwrap().until + PLACE_AHEAD_NS,
            "stamped ahead of mixer"
        );
        assert!(playout.adaptive_delay().is_some());
        assert_eq!(playout.skipped(), 0);

        // When picture delay catches up to cover the adaptive lead, Playout
        // hands off cleanly with zero skipped packets and clears adaptive_delay.
        let new_delay = 100 * MS_U64;
        let capture2 = t0 + BLOCK;
        let now2 = capture2 + 129 * MS_U64;
        let clock2 = AudioClock {
            now: now2,
            mixed: Some(Mixed {
                until: now2 - 42 * MS_U64,
                window: BLOCK,
            }),
            lag: 42 * MS_U64,
        };
        let (stamp2, _step2) = playout
            .schedule_with_sender_hold(capture2, FRAMES, RATE, new_delay, clock2, 127 * MS_U64)
            .expect("handoff to raised picture delay must not drop");
        assert_eq!(stamp2, capture2 + new_delay);
        assert_eq!(playout.adaptive_delay(), None);

        // When adaptive lead exceeds a capped picture delay (e.g. 400 ms > 250 ms),
        // raising picture delay to 250 ms preserves the active 400 ms lead.
        let mut capped = Playout::default();
        let capture3 = t0;
        let now3 = capture3 + 420 * MS_U64;
        let clock3 = AudioClock {
            now: now3,
            mixed: Some(Mixed {
                until: now3,
                window: BLOCK,
            }),
            lag: 0,
        };
        assert!(
            capped
                .schedule_with_sender_hold(
                    capture3,
                    FRAMES,
                    RATE,
                    40 * MS_U64,
                    clock3,
                    420 * MS_U64
                )
                .is_some()
        );
        let before = capped.adaptive_delay().expect("active lead");
        assert!(before >= 420 * MS_U64);
        let capture4 = t0 + BLOCK;
        let now4 = capture4 + 420 * MS_U64;
        let clock4 = AudioClock {
            now: now4,
            mixed: Some(Mixed {
                until: now4,
                window: BLOCK,
            }),
            lag: 0,
        };
        assert!(
            capped
                .schedule_with_sender_hold(
                    capture4,
                    FRAMES,
                    RATE,
                    250 * MS_U64,
                    clock4,
                    420 * MS_U64
                )
                .is_some()
        );
        assert_eq!(capped.adaptive_delay(), Some(before));
    }
}

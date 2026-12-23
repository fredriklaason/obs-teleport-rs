//! Lower JPEG quality when frames back up, before the sender has to
//! drop video. Raise it again when the network has room for a step.
//!
//! One encode serves every receiver, so one governor per sender follows the
//! busiest video receiver. Queueing and drops justify a step down.
//! A bandwidth estimate alone can only delay a step up.

use proto::ReceiverReport;

/// Quality never goes below this (or below the user's quality, if lower).
pub(crate) const FLOOR: u8 = 70;
/// The usual step down. Several steps can fit a link that lost a third of its capacity.
const STEP_DOWN: u8 = 4;
/// At most one step down per this long. A backlog takes time to drain after
/// a step, and the busy signals last until it has: at one step per 500 ms
/// a burst took the harness's `--rate` run from 84 to the floor in 2 s,
/// where one step would have done (p95 latency 55 ms in the step, against
/// 26 to 41 ms at one per second).
const DOWN_EVERY_NS: u64 = 1_000_000_000;
/// The network must be clear this long before quality climbs ...
const CLEAR_FOR_NS: u64 = 5_000_000_000;
/// ... one point per this long.
const UP_EVERY_NS: u64 = 1_000_000_000;
/// Two normal report periods, then require fresh evidence of congestion.
const REPORT_TTL_NS: u64 = 1_000_000_000;
/// A report usually takes slightly over 500 ms. Allow two reports plus
/// some slack so one short byte count cannot trigger a premature rise.
pub(crate) const HOLD_NS: u64 = 1_500_000_000;
/// A brief pause can leave several frames queued at once. Allow the
/// writer 50 ms to catch up before treating this as sustained pressure.
const BACKLOG_NS: u64 = 50_000_000;
/// An active queue this deep at high quality can reach the sender's
/// 500 ms limit before another step is due.
const DEEP_QUEUE_NS: u64 = 25_000_000;
/// A live receiver pings every 500 ms. A connection its receiver has given
/// up on can back up and drop video without ever sending another ping.
const HEARD_AFTER_NS: u64 = 2_000_000_000;

/// Ordered by severity so the busiest video receiver wins. Full only
/// postpones a step up. Busy and BackedUp can lower quality.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Load {
    Clear,
    Full,
    Busy,
    BackedUp,
}

/// Local evidence for one receiver, including older receivers that send
/// no reports. Only a drop is worth remembering after the queue drains.
#[derive(Default)]
pub(crate) struct Backlog {
    queued_since: Option<u64>,
    dropped_since: Option<u64>,
    drops_seen: u64,
}

impl Backlog {
    pub(crate) fn load(
        &mut self,
        now: u64,
        heard: u64,
        dropped: u64,
        span: u64,
        frame_interval: u64,
    ) -> Load {
        if self
            .dropped_since
            .is_some_and(|at| now.saturating_sub(at) > HEARD_AFTER_NS)
        {
            self.dropped_since = None;
        }
        if dropped > self.drops_seen {
            self.drops_seen = dropped;
            self.dropped_since.get_or_insert(now);
        }
        // Count a burst of drops once, on the next word from the receiver.
        let lost = self.dropped_since.take_if(|at| heard > *at).is_some();
        let sustained = if span > frame_interval {
            let since = *self.queued_since.get_or_insert(now);
            heard > since
                && now.saturating_sub(heard) <= HEARD_AFTER_NS
                && now.saturating_sub(since) >= BACKLOG_NS
        } else {
            self.queued_since = None;
            false
        };
        if sustained && span >= DEEP_QUEUE_NS {
            Load::BackedUp
        } else if lost || sustained {
            Load::Busy
        } else {
            Load::Clear
        }
    }
}

/// Evidence from the receiver. A stalled or abandoned path can stop
/// reporting at any time, including after two congested reports.
#[derive(Default)]
pub(crate) struct Feedback {
    usage: Utilization,
    full_until: u64,
    queueing_until: u64,
    previous_transit_us: u32,
    confirmed: bool,
    drops_until: u64,
}

impl Feedback {
    pub(crate) fn record(
        &mut self,
        now: u64,
        report: &ReceiverReport,
        frame_interval_ns: u64,
        sent: Option<u64>,
    ) {
        if sent.is_some_and(|bytes| self.usage.full(now, bytes, report)) {
            self.full_until = now.saturating_add(HOLD_NS);
        }
        let until = now.saturating_add(REPORT_TTL_NS);
        let queueing = congested(report, frame_interval_ns);
        // A queue can still exceed the limit while the previous cut is
        // draining it. Use the same margin as for detecting queueing so a
        // small fluctuation does not mask a persistently overloaded link.
        let fall = self
            .previous_transit_us
            .saturating_sub(report.transit_p50_us);
        let draining = u64::from(fall) * 1_000 > queueing_limit_ns(frame_interval_ns);
        self.confirmed = queueing && now < self.queueing_until && !draining;
        self.previous_transit_us = report.transit_p50_us;
        self.queueing_until = if queueing { until } else { 0 };
        if report.dropped > 0 {
            self.drops_until = until;
        }
    }

    pub(crate) fn load(&mut self, now: u64) -> Load {
        // Consider each report once, even during the cooldown. Otherwise a
        // stale report can cut quality again just before the next arrives.
        let dropped = now < std::mem::take(&mut self.drops_until);
        let queueing = now < self.queueing_until;
        let confirmed = std::mem::take(&mut self.confirmed);
        if dropped || confirmed && queueing {
            Load::Busy
        } else if queueing || now < self.full_until {
            Load::Full
        } else {
            Load::Clear
        }
    }
}

/// Estimate how much of one receiver's link this stream uses, including
/// audio. Sample the writer's existing byte counter between reports.
/// A point near quality 90 can add 8% on a detailed scene, so leave
/// 10% of the estimated bandwidth free before increasing quality.
#[derive(Default)]
struct Utilization {
    previous: Option<(u64, u64)>,
}

impl Utilization {
    fn full(&mut self, now: u64, sent: u64, report: &ReceiverReport) -> bool {
        let Some((at, before)) = self.previous.replace((now, sent)) else {
            return false;
        };
        let elapsed = now.saturating_sub(at);
        // Reports normally arrive every 500 ms. Ignore bunched reports
        // and long gaps, where the rate no longer describes this period.
        if report.capacity_kbps == 0
            || report.frames == 0
            || !(250_000_000..=1_000_000_000).contains(&elapsed)
        {
            return false;
        }
        let bits = u128::from(sent.saturating_sub(before)) * 8;
        // kb/s × nanoseconds / 1,000,000 gives bits.
        bits * 10 * 1_000_000 >= u128::from(report.capacity_kbps) * u128::from(elapsed) * 9
    }
}

/// Transit (capture to first arrival) this far over the connection's floor
/// is queueing: max(2 ms, 15 % of the frame interval).
fn queueing_limit_ns(frame_interval_ns: u64) -> u64 {
    (frame_interval_ns * 15 / 100).max(2_000_000)
}

/// Whether one report shows frames queueing on the way to its receiver.
/// The sender acts on two in a row, so a single slow frame does not count.
fn congested(report: &ReceiverReport, frame_interval_ns: u64) -> bool {
    report.frames > 0
        && u64::from(
            report
                .transit_p50_us
                .saturating_sub(report.transit_floor_us),
        ) * 1_000
            > queueing_limit_ns(frame_interval_ns)
}

#[derive(Debug)]
pub(crate) struct Governor {
    /// The user's quality: never exceeded.
    ceiling: u8,
    floor: u8,
    quality: u8,
    last_down: Option<u64>,
    clear_since: Option<u64>,
    last_up: Option<u64>,
}

impl Governor {
    pub(crate) fn new(ceiling: u8) -> Governor {
        Governor {
            ceiling,
            floor: FLOOR.min(ceiling),
            quality: ceiling,
            last_down: None,
            clear_since: None,
            last_up: None,
        }
    }

    #[cfg(test)]
    fn quality(&self) -> u8 {
        self.quality
    }

    /// The quality for the next frame, given the network load at `now` (ns).
    pub(crate) fn update(&mut self, now: u64, load: Load) -> u8 {
        if load >= Load::Busy {
            self.clear_since = None;
            let due = self
                .last_down
                .is_none_or(|at| now.saturating_sub(at) >= DOWN_EVERY_NS);
            if due && self.quality > self.floor {
                // At the top of the slider, a single step can still leave
                // the stream too large for a link that lost half its rate.
                // Only a sustained queue on a live path merits a double step.
                let step = if load == Load::BackedUp && self.quality >= 95 {
                    2 * STEP_DOWN
                } else {
                    STEP_DOWN
                };
                self.quality = self.quality.saturating_sub(step).max(self.floor);
                self.last_down = Some(now);
            }
        } else {
            let clear_since = *self.clear_since.get_or_insert(now);
            let clear = now.saturating_sub(clear_since) >= CLEAR_FOR_NS;
            let due = self
                .last_up
                .is_none_or(|at| now.saturating_sub(at) >= UP_EVERY_NS);
            if clear && due && load == Load::Clear && self.quality < self.ceiling {
                self.quality += 1;
                self.last_up = Some(now);
            }
        }
        self.quality
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Load::{BackedUp, Busy, Clear, Full};

    const MS: u64 = 1_000_000;
    const S: u64 = 1_000 * MS;

    #[test]
    fn busy_steps_down_by_four_at_most_once_a_second_and_stops_at_the_floor() {
        let mut g = Governor::new(90);
        assert_eq!(g.update(0, Busy), 86);
        assert_eq!(g.update(900 * MS, Busy), 86, "too soon for another step");
        assert_eq!(g.update(S, Busy), 82);
        for i in 2..20 {
            g.update(i * S, Busy);
        }
        assert_eq!(g.quality(), FLOOR);
    }

    #[test]
    fn only_a_deep_queue_at_high_quality_gets_one_larger_step() {
        let mut g = Governor::new(95);
        assert_eq!(g.update(0, BackedUp), 87);
        assert_eq!(g.update(900 * MS, BackedUp), 87);
        assert_eq!(g.update(S, BackedUp), 83);
        assert_eq!(Governor::new(95).update(0, Busy), 91);
        assert_eq!(Governor::new(94).update(0, BackedUp), 90);
        assert_eq!(Governor::new(90).update(0, BackedUp), 86);
        assert_eq!(Governor::new(100).update(0, BackedUp), 92);
    }

    #[test]
    fn a_deep_queue_requires_both_time_and_video_waiting() {
        let mut backlog = Backlog::default();
        let interval = S / 60;
        let mut at =
            |ms: u64, depth: u64| backlog.load(ms * MS, ms.min(101) * MS, 0, depth * MS, interval);
        assert_eq!(at(100, 30), Clear);
        assert_eq!(at(149, 30), Clear);
        assert_eq!(at(150, 24), Busy);
        assert_eq!(at(151, 25), BackedUp);
        assert_eq!(at(152, 15), Clear);
        assert_eq!(at(153, 40), Clear);
    }

    #[test]
    fn clear_for_five_seconds_climbs_one_point_a_second_up_to_the_ceiling() {
        let mut g = Governor::new(90);
        g.update(0, Busy);
        g.update(S, Busy);
        assert_eq!(g.quality(), 82);
        // Clear from 2 s: nothing until 7 s.
        assert_eq!(g.update(2 * S, Clear), 82);
        assert_eq!(g.update(6 * S + 900 * MS, Clear), 82);
        assert_eq!(g.update(7 * S, Clear), 83);
        assert_eq!(g.update(7 * S + 500 * MS, Clear), 83);
        assert_eq!(g.update(8 * S, Clear), 84);
        for i in 9..30 {
            g.update(i * S, Clear);
        }
        assert_eq!(g.quality(), 90, "never above the user's quality");
    }

    #[test]
    fn being_busy_again_restarts_the_clear_wait() {
        let mut g = Governor::new(90);
        g.update(0, Busy);
        g.update(S, Clear);
        g.update(4 * S, Busy);
        assert_eq!(g.quality(), 82);
        assert_eq!(g.update(8 * S, Clear), 82);
        assert_eq!(g.update(13 * S, Clear), 83);
    }

    #[test]
    fn a_quality_below_the_floor_is_never_lowered() {
        let mut g = Governor::new(60);
        assert_eq!(g.update(0, Busy), 60);
    }

    #[test]
    fn a_full_link_holds_without_lowering_and_recovers_as_soon_as_there_is_room() {
        let mut g = Governor::new(90);
        assert_eq!(g.update(0, Full), 90);
        assert_eq!(g.update(S, Busy), 86);
        assert_eq!(g.update(2 * S, Full), 86);
        assert_eq!(g.update(20 * S, Full), 86);
        assert_eq!(g.update(21 * S, Clear), 87);
        assert_eq!(g.update(21 * S + MS, Clear), 87);
        assert_eq!(g.update(22 * S, Busy), 83);
    }

    #[test]
    fn a_cut_waits_for_a_fresh_report_after_the_cooldown() {
        let mut feedback = Feedback::default();
        let mut governor = Governor::new(90);
        let report = ReceiverReport {
            frames: 30,
            transit_p50_us: 40_000,
            ..Default::default()
        };
        let mut tick = |ms: u64, new: bool| {
            let now = ms * MS;
            if new {
                feedback.record(now, &report, S / 60, None);
            }
            governor.update(now, feedback.load(now))
        };
        assert_eq!(tick(425, true), 90);
        assert_eq!(tick(938, true), 86);
        assert_eq!(tick(1454, true), 86);
        // The last report already counted during the cooldown.
        assert_eq!(tick(1951, false), 86);
        // A new one confirms the congestion is still there.
        assert_eq!(tick(1974, true), 82);
    }

    #[test]
    fn a_draining_link_holds_quality_unless_frames_were_dropped() {
        let mut feedback = Feedback::default();
        let mut sample = |ms: u64, transit_p50_us, dropped| {
            let report = ReceiverReport {
                frames: 30,
                transit_p50_us,
                dropped,
                ..Default::default()
            };
            feedback.record(ms * MS, &report, S / 60, None);
            feedback.load(ms * MS)
        };
        assert_eq!(sample(0, 70_000, 0), Full);
        assert_eq!(sample(500, 102_000, 0), Busy);
        assert_eq!(sample(1000, 31_000, 0), Full);
        // Falling by just 1 ms could be timing jitter.
        assert_eq!(sample(1500, 30_000, 0), Busy);
        assert_eq!(sample(2000, 14_000, 1), Busy);
        assert_eq!(sample(2500, 1_000, 0), Clear);
    }

    #[test]
    fn one_low_rate_sample_does_not_open_a_gap_just_before_the_next_report() {
        let mut feedback = Feedback::default();
        let report = ReceiverReport {
            frames: 30,
            capacity_kbps: 400_000,
            ..Default::default()
        };
        feedback.record(0, &report, S / 60, Some(0));
        feedback.record(500 * MS, &report, S / 60, Some(24_000_000));
        // Slightly under 90% in one sample, with reports 512 ms apart.
        feedback.record(1012 * MS, &report, S / 60, Some(46_800_000));
        assert_eq!(feedback.load(1516 * MS), Full);
        feedback.record(1524 * MS, &report, S / 60, Some(70_800_000));
        assert_eq!(feedback.load(1524 * MS), Full);
        assert_eq!(feedback.load(3024 * MS), Clear);
    }

    #[test]
    fn utilization_needs_a_recent_estimate_and_a_normal_report_interval() {
        let mut rate = Utilization::default();
        let mut report = ReceiverReport {
            frames: 30,
            capacity_kbps: 400_000,
            ..Default::default()
        };
        // 22.5 MB per half second uses exactly 90% of 400 Mbit/s.
        assert!(!rate.full(0, 0, &report));
        assert!(rate.full(500 * MS, 22_500_000, &report));
        assert!(!rate.full(S, 44_999_999, &report));
        assert!(!rate.full(S + MS, 70_000_000, &report));
        assert!(!rate.full(3 * S, 170_000_000, &report));
        report.frames = 0;
        assert!(!rate.full(3500 * MS, 195_000_000, &report));
        report.frames = 30;
        report.capacity_kbps = 0;
        assert!(!rate.full(4 * S, 220_000_000, &report));
    }

    #[test]
    fn a_report_is_congested_when_transit_rises_past_the_limit_over_its_floor() {
        let at = |p50: u32| ReceiverReport {
            frames: 30,
            transit_p50_us: p50,
            transit_floor_us: 1_000,
            ..ReceiverReport::default()
        };
        // 60 fps: 15 % of 16.7 ms is 2.5 ms, over the 2 ms minimum.
        let interval = 16_666_667;
        assert!(!congested(&at(3_400), interval));
        assert!(congested(&at(3_600), interval));
        // 240 fps: the 2 ms minimum applies.
        assert!(congested(&at(3_100), 4_166_667));
        // No frames, no verdict.
        assert!(!congested(
            &ReceiverReport {
                frames: 0,
                ..at(50_000)
            },
            interval
        ));
    }
}

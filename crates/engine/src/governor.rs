//! Adaptive JPEG quality (docs/plans/rate-control.md, phase 2): lower the
//! quality while the network is busy, before the sender's queue limit has
//! to drop video, and raise it again once the network is clear.
//!
//! One encode serves every receiver, so one governor per sender follows the
//! busiest receiver. The sender decides whether the network is busy
//! ([`congested`] for a receiver's reports, plus its own queue and drops);
//! the governor only paces the steps.

use proto::ReceiverReport;

/// Quality never goes below this (or below the user's quality, if lower).
pub(crate) const FLOOR: u8 = 70;
/// Each step down. At 90, 4 points cut about 10 % of the bytes
/// (docs/PERFORMANCE.md), so two or three steps fit a link that dropped
/// to two-thirds of what the stream needs.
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

/// Transit (capture to first arrival) this far over the connection's floor
/// is queueing: max(2 ms, 15 % of the frame interval).
pub(crate) fn queueing_limit_ns(frame_interval_ns: u64) -> u64 {
    (frame_interval_ns * 15 / 100).max(2_000_000)
}

/// Whether one report shows frames queueing on the way to its receiver.
/// The sender acts on two in a row, so a single slow frame does not count.
pub(crate) fn congested(report: &ReceiverReport, frame_interval_ns: u64) -> bool {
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

    /// The quality for the next frame, given whether the network is busy
    /// at `now` (ns).
    pub(crate) fn update(&mut self, now: u64, busy: bool) -> u8 {
        if busy {
            self.clear_since = None;
            let due = self
                .last_down
                .is_none_or(|at| now.saturating_sub(at) >= DOWN_EVERY_NS);
            if due && self.quality > self.floor {
                self.quality = self.quality.saturating_sub(STEP_DOWN).max(self.floor);
                self.last_down = Some(now);
            }
        } else {
            let clear_since = *self.clear_since.get_or_insert(now);
            let clear = now.saturating_sub(clear_since) >= CLEAR_FOR_NS;
            let due = self
                .last_up
                .is_none_or(|at| now.saturating_sub(at) >= UP_EVERY_NS);
            if clear && due && self.quality < self.ceiling {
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

    const MS: u64 = 1_000_000;
    const S: u64 = 1_000 * MS;

    #[test]
    fn busy_steps_down_by_four_at_most_once_a_second_and_stops_at_the_floor() {
        let mut g = Governor::new(90);
        assert_eq!(g.update(0, true), 86);
        assert_eq!(g.update(900 * MS, true), 86, "too soon for another step");
        assert_eq!(g.update(S, true), 82);
        for i in 2..20 {
            g.update(i * S, true);
        }
        assert_eq!(g.quality(), FLOOR);
    }

    #[test]
    fn clear_for_five_seconds_climbs_one_point_a_second_up_to_the_ceiling() {
        let mut g = Governor::new(90);
        g.update(0, true);
        g.update(S, true);
        assert_eq!(g.quality(), 82);
        // Clear from 2 s: nothing until 7 s.
        assert_eq!(g.update(2 * S, false), 82);
        assert_eq!(g.update(6 * S + 900 * MS, false), 82);
        assert_eq!(g.update(7 * S, false), 83);
        assert_eq!(g.update(7 * S + 500 * MS, false), 83);
        assert_eq!(g.update(8 * S, false), 84);
        for i in 9..30 {
            g.update(i * S, false);
        }
        assert_eq!(g.quality(), 90, "never above the user's quality");
    }

    #[test]
    fn being_busy_again_restarts_the_clear_wait() {
        let mut g = Governor::new(90);
        g.update(0, true);
        g.update(S, false);
        g.update(4 * S, true);
        assert_eq!(g.quality(), 82);
        assert_eq!(g.update(8 * S, false), 82);
        assert_eq!(g.update(13 * S, false), 83);
    }

    #[test]
    fn a_quality_below_the_floor_is_never_lowered() {
        let mut g = Governor::new(60);
        assert_eq!(g.update(0, true), 60);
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

//! Feedback for a live, dynamically adjustable OBS encoder. The transport
//! still sees complete access units. Never shed individual reference frames.
use super::{Kind, Sender, clock, lock, read_lock};
use std::sync::atomic::Ordering;

const MS: u64 = 1_000_000;
const MIN_KBPS: u32 = 4_000;
const START_KBPS: u32 = 16_000;
/// A large backlog must drain before the 500 ms sender queue overflows.
/// Halving a high target several times can take longer than a GOP.
const DRAIN_KBPS: u32 = 12_000;
/// Intermediate drain step before dropping all the way to [`MIN_KBPS`], so a
/// transient backlog on a fast link does not collapse straight to poor-Wi-Fi
/// rates while a genuinely slow Wi-Fi link can still drain down to 4 Mbit/s.
const LOW_DRAIN_KBPS: u32 = 8_000;
/// Roughly one poll per picture at 60 fps, including bursty callbacks.
const CHECK_NS: u64 = 15 * MS;
/// Three missed ping intervals indicate a path we should stop following.
const LIVE_NS: u64 = 1_500 * MS;
/// Ignore initial decoder startup and don't reuse a report for multiple cuts.
const REPORT_NS: u64 = 1_000 * MS;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pressure {
    Clear,
    Hold,
    Reduce,
    Drain,
}

/// One controller per encoder lifetime. The configured bitrate is a ceiling.
pub struct Bitrate {
    ceiling: u32,
    current: u32,
    last_check: u64,
    clear_since: Option<u64>,
    last_cut: Option<u64>,
}

impl Bitrate {
    pub fn new(ceiling_kbps: u32) -> Self {
        Self {
            ceiling: ceiling_kbps,
            current: ceiling_kbps.min(START_KBPS),
            last_check: 0,
            clear_since: None,
            last_cut: None,
        }
    }

    pub fn kbps(&self) -> u32 {
        self.current
    }

    /// Poll after submitting a video packet. Only receivers that take video
    /// and recently sent control traffic can constrain a shared encoder.
    pub fn update(&mut self, sender: &Sender) -> Option<u32> {
        let now = clock::now();
        if now.saturating_sub(self.last_check) < CHECK_NS {
            return None;
        }
        let since = std::mem::replace(&mut self.last_check, now);
        let pressure = read_lock(&sender.shared.conns)
            .iter()
            .filter(|c| c.video && now.saturating_sub(c.heard_ns.load(Ordering::Relaxed)) < LIVE_NS)
            .map(|c| {
                let queue = lock(&c.queue);
                let span = queue.span_ns(Kind::Video);
                let report = queue.report.filter(|_| {
                    now.saturating_sub(queue.report_at) < REPORT_NS
                        && queue.report_at.saturating_sub(c.connected_at) >= REPORT_NS
                });
                pressure(span, report, queue.report_at > since)
            })
            .max()
            .unwrap_or(Pressure::Hold);
        self.step(now, pressure)
    }

    fn step(&mut self, now: u64, pressure: Pressure) -> Option<u32> {
        let before = self.current;
        match pressure {
            Pressure::Drain => {
                self.clear_since = None;
                self.current = if self.current > DRAIN_KBPS {
                    DRAIN_KBPS
                } else if self.current > LOW_DRAIN_KBPS {
                    LOW_DRAIN_KBPS
                } else {
                    MIN_KBPS.min(self.current)
                };
                self.last_cut = Some(now);
            }
            Pressure::Reduce => {
                self.clear_since = None;
                if self
                    .last_cut
                    .is_none_or(|t| now.saturating_sub(t) >= 600 * MS)
                {
                    self.current = (self.current / 2).max(MIN_KBPS.min(self.ceiling));
                    self.last_cut = Some(now);
                }
            }
            Pressure::Hold => self.clear_since = None,
            Pressure::Clear => {
                let since = *self.clear_since.get_or_insert(now);
                if now.saturating_sub(since) >= 2000 * MS {
                    self.current = self
                        .current
                        .saturating_add(self.current / 3)
                        .min(self.ceiling);
                    self.clear_since = Some(now);
                }
            }
        }
        (self.current != before).then_some(self.current)
    }
}

fn pressure(span: u64, report: Option<proto::ReceiverReport>, fresh: bool) -> Pressure {
    if span >= 65 * MS {
        return Pressure::Drain;
    }
    if span >= 25 * MS {
        return Pressure::Hold;
    }
    // A compressed picture can take an extra compositor tick and a
    // keyframe can be much larger than its neighbours. Use the median
    // and a generous margin instead of chasing individual slow frames.
    if let Some(r) = report.filter(|r| r.frames > 0) {
        let added = r.transit_p50_us.saturating_sub(r.transit_floor_us);
        if fresh && (added >= 60_000 || r.transit_p50_us >= 150_000) {
            return Pressure::Drain;
        }
        if added >= 35_000
            || r.transit_p50_us >= 120_000
            || (r.dropped >= 3 && r.transit_p90_us >= 90_000)
        {
            return if fresh {
                Pressure::Reduce
            } else {
                Pressure::Hold
            };
        }
        if added >= 20_000 || r.transit_p90_us >= 90_000 {
            return Pressure::Hold;
        }
    }
    Pressure::Clear
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_steps_ignore_a_stale_report_and_back_off_on_new_pressure() {
        let mut rate = Bitrate::new(25_000);
        assert_eq!(rate.kbps(), 16_000);
        assert_eq!(rate.step(0, Pressure::Clear), None);
        assert_eq!(rate.step(2000 * MS, Pressure::Clear), Some(21_333));
        assert_eq!(rate.step(4000 * MS, Pressure::Clear), Some(25_000));
        let report = Some(proto::ReceiverReport {
            frames: 22,
            transit_p50_us: 100_000,
            transit_floor_us: 45_000,
            ..Default::default()
        });
        assert_eq!(
            rate.step(4100 * MS, pressure(0, report, true)),
            Some(12_500)
        );
        assert_eq!(rate.step(4300 * MS, pressure(0, report, true)), None);
        assert_eq!(rate.step(4800 * MS, pressure(0, report, false)), None);
        assert_eq!(rate.step(5100 * MS, pressure(0, report, true)), Some(6_250));
        assert_eq!(rate.step(6100 * MS, pressure(0, report, true)), Some(4_000));
        assert_eq!(rate.step(7100 * MS, pressure(0, report, true)), None);
        assert_eq!(rate.step(8000 * MS, Pressure::Clear), None);
        assert_eq!(rate.step(9900 * MS, Pressure::Hold), None);
        assert_eq!(rate.step(10000 * MS, Pressure::Clear), None);
        assert_eq!(rate.step(12000 * MS, Pressure::Clear), Some(5_333));
    }

    #[test]
    fn a_deep_queue_can_drain_before_the_next_report() {
        let mut rate = Bitrate::new(100_000);
        for second in 0..=16 {
            rate.step(second * 1000 * MS, Pressure::Clear);
        }
        assert_eq!(rate.kbps(), 100_000);
        assert_eq!(
            rate.step(16_010 * MS, pressure(70 * MS, None, false)),
            Some(12_000)
        );
        assert_eq!(
            rate.step(16_030 * MS, pressure(90 * MS, None, false)),
            Some(8_000)
        );
        assert_eq!(
            rate.step(16_050 * MS, pressure(90 * MS, None, false)),
            Some(4_000)
        );
        assert_eq!(rate.step(16_070 * MS, pressure(90 * MS, None, false)), None);
        assert_eq!(rate.step(16_500 * MS, pressure(0, None, false)), None);
        assert_eq!(
            rate.step(18_500 * MS, pressure(0, None, false)),
            Some(5_333)
        );
    }

    #[test]
    fn a_keyframe_spike_alone_does_not_cut_bitrate() {
        let mut rate = Bitrate::new(100_000);
        let report = Some(proto::ReceiverReport {
            frames: 30,
            transit_p50_us: 48_000,
            transit_floor_us: 43_000,
            transit_p90_us: 105_000,
            ..Default::default()
        });
        assert_eq!(rate.step(0, pressure(0, report, true)), None);
        assert_eq!(rate.kbps(), 16_000);
    }

    #[test]
    fn low_ceiling_is_respected_even_during_congestion() {
        let mut rate = Bitrate::new(3_000);
        assert_eq!(rate.kbps(), 3_000);
        assert_eq!(rate.step(0, Pressure::Reduce), None);
        assert_eq!(rate.step(1000 * MS, Pressure::Clear), None);
        assert_eq!(rate.step(4000 * MS, Pressure::Clear), None);
    }
}

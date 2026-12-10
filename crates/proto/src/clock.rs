//! Clock offset between a receiver and its sender (docs/DESIGN.md §7).
//!
//! The receiver sends `Ping { t1 }`, the sender answers `Pong { t1, t2, t3 }`
//! and the receiver notes `t4` on arrival. Each exchange gives an offset
//! estimate `((t2 - t1) + (t3 - t4)) / 2` whose error is at most half the
//! round trip, so the estimate from the fastest exchange in a sliding window
//! is used. The offset handed out moves toward new estimates at no more than
//! [`MAX_SLEW_PER_SECOND`], so OBS never sees a timestamp jump.
//!
//! The first exchange sets the starting offset, and it can be off by half
//! a stalled round trip (a pong held 20 ms behind video under load reads as
//! 10 ms). Until the window is full the offset may therefore move at
//! [`SETTLING_SLEW_PER_SECOND`], fixing such a start within a second.

use std::collections::VecDeque;

/// Exchanges kept: 16 at one per 500 ms is the last 8 s.
pub const WINDOW: usize = 16;

/// Fastest the handed-out offset may move: 1 ms per second.
pub const MAX_SLEW_PER_SECOND: f64 = 0.001;

/// Fastest it may move while the window fills (the first 8 s): 20 ms per
/// second, at most 0.33 ms between two 60 fps frames, so timestamps still
/// only move forward and frame spacing changes by 2 % at most.
pub const SETTLING_SLEW_PER_SECOND: f64 = 0.02;

/// One Ping/Pong exchange. `t1`, `t4` are on the local clock, `t2`, `t3` on
/// the remote clock, all in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exchange {
    pub t1: u64,
    pub t2: u64,
    pub t3: u64,
    pub t4: u64,
}

impl Exchange {
    /// `remote - local` for this exchange, or `None` if the times are
    /// inconsistent (remote processing longer than the round trip).
    fn sample(self) -> Option<(u64, i128)> {
        let round_trip = i128::from(self.t4) - i128::from(self.t1);
        let processing = i128::from(self.t3) - i128::from(self.t2);
        if round_trip < 0 || processing < 0 || processing > round_trip {
            return None;
        }
        let rtt = u64::try_from(round_trip - processing).ok()?;
        let offset = ((i128::from(self.t2) - i128::from(self.t1))
            + (i128::from(self.t3) - i128::from(self.t4)))
            / 2;
        Some((rtt, offset))
    }
}

/// Maps remote timestamps onto the local clock.
#[derive(Debug, Default)]
pub struct ClockEstimator {
    window: VecDeque<(u64, i128)>,
    /// Offset handed out now (`remote - local`), and the local time it was
    /// last advanced.
    current: Option<(f64, u64)>,
}

impl ClockEstimator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one exchange. Inconsistent exchanges are ignored.
    pub fn add(&mut self, exchange: Exchange) {
        let Some(sample) = exchange.sample() else {
            return;
        };
        if self.window.len() == WINDOW {
            self.window.pop_front();
        }
        self.window.push_back(sample);
        if self.current.is_none() {
            self.current = Some((sample.1 as f64, exchange.t4));
        }
    }

    /// The estimate from the fastest exchange in the window.
    fn target(&self) -> Option<i128> {
        self.window
            .iter()
            .min_by_key(|(rtt, _)| *rtt)
            .map(|(_, offset)| *offset)
    }

    /// Whether `exchange` puts the remote clock more than `by_ns` away from
    /// the current estimate: a different clock, such as a sender's after a
    /// reboot. `false` before the first exchange and for inconsistent ones.
    pub fn disagrees(&self, exchange: Exchange, by_ns: u64) -> bool {
        match (exchange.sample(), self.target()) {
            (Some((_, offset)), Some(target)) => {
                (offset - target).unsigned_abs() > u128::from(by_ns)
            }
            _ => false,
        }
    }

    /// Fastest round trip in the window, in nanoseconds.
    pub fn rtt_ns(&self) -> Option<u64> {
        self.window.iter().map(|(rtt, _)| *rtt).min()
    }

    /// The `remote - local` offset to use at local time `now`, slewed toward
    /// the current estimate. `None` before the first exchange.
    pub fn offset_at(&mut self, now: u64) -> Option<i64> {
        let target = self.target()? as f64;
        let (current, since) = self.current?;
        let elapsed = now.saturating_sub(since) as f64;
        let rate = if self.window.len() < WINDOW {
            SETTLING_SLEW_PER_SECOND
        } else {
            MAX_SLEW_PER_SECOND
        };
        let step = elapsed * rate;
        let next = current + (target - current).clamp(-step, step);
        self.current = Some((next, now.max(since)));
        Some(next.round() as i64)
    }

    /// `remote` (a remote timestamp) on the local clock at local time `now`.
    pub fn to_local(&mut self, remote: u64, now: u64) -> Option<u64> {
        let offset = self.offset_at(now)?;
        u64::try_from(i128::from(remote) - i128::from(offset)).ok()
    }
}

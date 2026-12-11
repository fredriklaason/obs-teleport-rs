//! The clock estimator against a simulated remote clock with skew, drift and
//! asymmetric network jitter.

use proto::clock::{
    ClockEstimator, Exchange, MAX_SLEW_PER_SECOND, SETTLING_SLEW_PER_SECOND, WINDOW,
};

const MS: u64 = 1_000_000;

/// A remote clock `skew` ns ahead of ours, drifting by `drift_ppm`.
struct Remote {
    skew: i64,
    drift_ppm: f64,
}

impl Remote {
    fn at(&self, local: u64) -> u64 {
        (local as f64 + self.skew as f64 + local as f64 * self.drift_ppm * 1e-6) as u64
    }
    fn offset(&self, local: u64) -> i64 {
        self.at(local) as i64 - local as i64
    }
}

/// Deterministic pseudo-random delays in 0..max_ns.
struct Jitter(u64);

impl Jitter {
    fn next(&mut self, max_ns: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % max_ns
    }
}

/// Runs `seconds` of pings every 500 ms and returns the worst error and the
/// largest change of handed-out offset per second of local time, both after
/// `settle_s`.
fn simulate(remote: &Remote, jitter_ms: u64, seconds: u64, settle_s: u64) -> (f64, f64) {
    let (errors, worst_step) = errors(remote, jitter_ms, seconds, settle_s);
    let worst_error = errors.iter().map(|&(_, e)| e.abs()).fold(0.0, f64::max);
    (worst_error, worst_step)
}

/// The same run's error (handed-out offset minus the true one, ns) after
/// every exchange from `settle_s` on, by local seconds since the start, and
/// the largest change of handed-out offset per second.
fn errors(remote: &Remote, jitter_ms: u64, seconds: u64, settle_s: u64) -> (Vec<(f64, f64)>, f64) {
    let mut clock = ClockEstimator::new();
    let mut jitter = Jitter(7);
    let start = 10_000 * MS;
    let mut errors = Vec::new();
    let mut worst_step = 0.0f64;
    let mut last: Option<(i64, u64)> = None;
    for i in 0..seconds * 2 {
        let t1 = start + i * 500 * MS;
        // Base one-way delay 0.3 ms plus asymmetric jitter.
        let there = 300_000 + jitter.next(jitter_ms * MS);
        let back = 300_000 + jitter.next(jitter_ms * MS);
        let t2 = remote.at(t1 + there);
        let t3 = t2 + 50_000;
        let t4 = t1 + there + 50_000 + back;
        clock.add(Exchange { t1, t2, t3, t4 });

        let offset = clock.offset_at(t4).expect("an estimate after one exchange");
        let settled = t4 >= start + settle_s * 1_000 * MS;
        if let Some((last_offset, last_t4)) = last
            && settled
        {
            let seconds = (t4 - last_t4) as f64 / 1e9;
            worst_step = worst_step.max((offset - last_offset).abs() as f64 / seconds);
        }
        last = Some((offset, t4));
        if settled {
            let error = (offset - remote.offset(t4)) as f64;
            errors.push(((t4 - start) as f64 / 1e9, error));
        }
    }
    (errors, worst_step)
}

#[test]
fn a_fixed_skew_is_found_within_a_millisecond() {
    let remote = Remote {
        skew: 5_000_000_000,
        drift_ppm: 0.0,
    };
    let (error, _) = simulate(&remote, 3, 20, 1);
    assert!(error < MS as f64, "error {error} ns");
}

#[test]
fn drift_and_jitter_stay_within_a_millisecond() {
    let remote = Remote {
        skew: -2_000_000_000,
        drift_ppm: 80.0,
    };
    // LAN jitter of a few milliseconds; quartz drift of tens of ppm.
    let (error, _) = simulate(&remote, 2, 120, 10);
    assert!(error < MS as f64, "error {error} ns");
}

/// The delay a connection picks stays put only while the offset keeps up
/// with the sender's clock: at 100 ppm an uncorrected offset would be 2.9 s
/// off after eight hours. The estimate lags by up to the drift over the
/// window (the fastest exchange can be 8 s old: 0.8 ms at 100 ppm), so it
/// wobbles by more than at 80 ppm over two minutes, but no more in the
/// eighth hour than in the first.
#[test]
fn eight_hours_of_100_ppm_either_way_do_not_add_up() {
    const HOUR: f64 = 3600.0;
    for drift_ppm in [100.0, -100.0] {
        let remote = Remote {
            skew: 3_000_000_000,
            drift_ppm,
        };
        let (errors, _) = errors(&remote, 2, 8 * 3600, 10);
        let hour = |h: f64| {
            let e: Vec<f64> = errors
                .iter()
                .filter(|&&(t, _)| t >= h * HOUR && t < (h + 1.0) * HOUR)
                .map(|&(_, e)| e)
                .collect();
            let mean = e.iter().sum::<f64>() / e.len() as f64;
            let worst = e.iter().map(|e| e.abs()).fold(0.0, f64::max);
            (mean, worst)
        };
        let (first_mean, first_worst) = hour(0.0);
        let (last_mean, last_worst) = hour(7.0);
        let worst = errors.iter().map(|&(_, e)| e.abs()).fold(0.0, f64::max);
        let p = format!("{drift_ppm:+} ppm");
        assert!(worst < 2.0 * MS as f64, "{p}: worst error {worst} ns");
        assert!(
            (last_mean - first_mean).abs() < 0.05 * MS as f64,
            "{p}: mean error {first_mean} ns in the first hour, {last_mean} ns in the eighth"
        );
        assert!(
            last_worst <= first_worst + 0.25 * MS as f64,
            "{p}: worst error {first_worst} ns in the first hour, {last_worst} ns in the eighth"
        );
    }
}

#[test]
fn once_settled_the_offset_never_moves_faster_than_the_slew_limit() {
    let remote = Remote {
        skew: 1_000_000_000,
        drift_ppm: 80.0,
    };
    // The window is full after WINDOW exchanges, one every 500 ms.
    let settled_s = WINDOW as u64 / 2 + 1;
    let (_, step) = simulate(&remote, 20, 60, settled_s);
    // Rounding to whole nanoseconds adds at most 2 ns per interval.
    let limit = 1e9 * MAX_SLEW_PER_SECOND + 4.0;
    assert!(step <= limit, "step {step} ns over limit {limit}");
}

#[test]
fn while_settling_the_offset_never_moves_faster_than_the_settling_limit() {
    let remote = Remote {
        skew: 1_000_000_000,
        drift_ppm: 80.0,
    };
    let (_, step) = simulate(&remote, 20, 60, 0);
    let limit = 1e9 * SETTLING_SLEW_PER_SECOND + 4.0;
    assert!(step <= limit, "step {step} ns over limit {limit}");
}

#[test]
fn inconsistent_exchanges_are_ignored() {
    let mut clock = ClockEstimator::new();
    clock.add(Exchange {
        t1: 100,
        t2: 50,
        t3: 500,
        t4: 200,
    });
    assert_eq!(clock.offset_at(300), None);
}

#[test]
fn remote_timestamps_map_onto_the_local_clock() {
    let mut clock = ClockEstimator::new();
    // Remote is 1 s ahead; symmetric 1 ms each way.
    clock.add(Exchange {
        t1: 10 * MS,
        t2: 1_011 * MS,
        t3: 1_011 * MS,
        t4: 12 * MS,
    });
    assert_eq!(clock.to_local(1_500 * MS, 12 * MS), Some(500 * MS));
    assert_eq!(clock.rtt_ns(), Some(2 * MS));
}

#[test]
fn a_bad_first_exchange_is_corrected_within_a_second() {
    let mut clock = ClockEstimator::new();
    // Same clocks. The first pong is held 20 ms on its way back (a stall
    // under load), which reads as the remote being 10 ms behind.
    clock.add(Exchange {
        t1: 0,
        t2: 300_000,
        t3: 350_000,
        t4: 20_650_000,
    });
    for i in 1..=3 {
        let t1 = i * 500 * MS;
        clock.add(Exchange {
            t1,
            t2: t1 + 300_000,
            t3: t1 + 350_000,
            t4: t1 + 650_000,
        });
        clock.offset_at(t1 + 650_000);
    }
    let offset = clock.offset_at(1_500 * MS + 650_000).unwrap();
    assert!(offset.abs() < MS as i64, "offset {offset} ns after 1.5 s");
}

#[test]
fn an_exchange_from_another_clock_disagrees_and_a_slow_one_does_not() {
    let mut clock = ClockEstimator::new();
    let exchange = |t1: u64, offset: u64, one_way: u64| Exchange {
        t1,
        t2: t1 + one_way + offset,
        t3: t1 + one_way + offset,
        t4: t1 + 2 * one_way,
    };
    assert!(!clock.disagrees(exchange(10 * MS, 5 * MS, MS), MS));
    clock.add(exchange(10 * MS, 5 * MS, MS));
    // A pong held 200 ms on its way back reads 100 ms off: the same clock.
    let held = Exchange {
        t4: 10 * MS + 202 * MS,
        ..exchange(10 * MS, 5 * MS, MS)
    };
    assert!(!clock.disagrees(held, 1_000 * MS));
    assert!(clock.disagrees(exchange(20 * MS, 3_000 * MS, MS), 1_000 * MS));
}

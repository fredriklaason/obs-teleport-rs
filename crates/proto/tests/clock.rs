//! The clock estimator against a simulated remote clock with skew, drift and
//! asymmetric network jitter.

use proto::clock::{
    ClockEstimator, ClockPath, Exchange, MAX_SLEW_PER_SECOND, SETTLING_SLEW_PER_SECOND, WINDOW,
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
    errors_with(remote, jitter_ms, seconds, settle_s, ClockEstimator::add)
}

fn errors_with(
    remote: &Remote,
    jitter_ms: u64,
    seconds: u64,
    settle_s: u64,
    mut add: impl FnMut(&mut ClockEstimator, Exchange),
) -> (Vec<(f64, f64)>, f64) {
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
        add(&mut clock, Exchange { t1, t2, t3, t4 });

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
fn a_busy_link_still_tracks_drift_when_even_the_fastest_reply_is_queued() {
    for drift_ppm in [-100.0, 100.0] {
        for delayed_reply in [true, false] {
            let remote = Remote {
                skew: -2_000_000_000,
                drift_ppm,
            };
            let mut clock = ClockEstimator::new();
            let mut path = ClockPath::default();
            let mut jitter = Jitter(31);
            for i in 0..3_600 {
                // The handshake is clear. Then 6–26 ms of video gets in
                // the way for the entire half hour, in one direction.
                let queued = if i == 0 {
                    0
                } else {
                    6 * MS + jitter.next(20 * MS)
                };
                let mut there = 100_000 + jitter.next(100_000);
                let mut back = 100_000 + jitter.next(100_000);
                if delayed_reply {
                    back += queued;
                } else {
                    there += queued;
                }
                let t1 = 10_000 * MS + i * 500 * MS;
                let t2 = remote.at(t1 + there);
                let t3 = remote.at(t1 + there + 50_000);
                let t4 = t1 + there + 50_000 + back;
                clock.add_on_path(Exchange { t1, t2, t3, t4 }, &mut path);
                let error = clock.offset_at(t4).unwrap() - remote.offset(t4);
                assert!(error.unsigned_abs() < MS, "exchange {i}: {error} ns");
            }
            // Timing correction cannot hide the queue from the stats.
            assert!(path.rtt_ns().unwrap() >= 6 * MS);
            assert_eq!(path.rtt_ns(), clock.rtt_ns());
        }
    }
}

#[test]
fn a_single_fast_but_ambiguous_exchange_does_not_move_the_clock_for_eight_seconds() {
    let mut clock = ClockEstimator::new();
    let mut path = ClockPath::default();
    for i in 0..80 {
        let t1 = i * 500 * MS;
        // A busy sender usually queues replies by 16 ms. Once, the
        // request is delayed 2 ms as well, but the reply by only 8 ms.
        // That one exchange wins on RTT until it leaves the window.
        let (there, back) = match i {
            0 => (1, 1),
            30 | 50.. => (3, 9),
            _ => (1, 17),
        };
        let t2 = t1 + there * MS;
        let t4 = t2 + back * MS;
        clock.add_on_path(Exchange { t1, t2, t3: t2, t4 }, &mut path);
        let offset = clock.offset_at(t4);
        if i < 50 {
            assert_eq!(offset, Some(0), "exchange {i}");
        } else if i >= 75 {
            // With nothing but ambiguous exchanges, the reference
            // expires and the unadjusted midpoint takes over.
            assert_eq!(offset, Some(-3 * MS as i64), "exchange {i}");
        }
        if (30..46).contains(&i) {
            assert_eq!(path.rtt_ns(), Some(12 * MS));
        }
    }
}

#[test]
fn slowly_growing_queues_in_both_directions_do_not_look_like_clock_drift() {
    for delayed_reply in [true, false] {
        let mut clock = ClockEstimator::new();
        let mut path = ClockPath::default();
        for i in 0..240u64 {
            // Both clocks agree. After a clear handshake, one direction
            // takes 10 ms longer. Then both queues grow by 1 ms/s for a
            // minute, leaving the midpoint error unchanged at 5 ms.
            let common = MS + i.saturating_sub(40).min(120) * (MS / 2);
            let delay = if i == 0 { 0 } else { 10 * MS };
            let t1 = i * 500 * MS;
            let t2 = t1 + common + if delayed_reply { 0 } else { delay };
            let t4 = t1 + 2 * common + delay;
            clock.add_on_path(Exchange { t1, t2, t3: t2, t4 }, &mut path);
            let error = clock.offset_at(t4).unwrap();
            assert!(error.unsigned_abs() <= 5 * MS, "exchange {i}: {error} ns");
        }
    }
}

#[test]
fn ambiguous_delays_and_a_stale_reference_keep_the_unadjusted_midpoint() {
    let mut plain = ClockEstimator::new();
    let mut clock = ClockEstimator::new();
    let mut path = ClockPath::default();
    for i in 0..40 {
        let t1 = i * 500 * MS;
        // Both directions slow down first. When the request becomes fast
        // again, it has been four seconds since the last reliable sample.
        let (there, back) = match i {
            0 => (1, 1),
            1..8 => (5, 5),
            _ => (1, 9),
        };
        let exchange = Exchange {
            t1,
            t2: t1 + there * MS,
            t3: t1 + there * MS,
            t4: t1 + (there + back) * MS,
        };
        plain.add(exchange);
        clock.add_on_path(exchange, &mut path);
        assert_eq!(clock.offset_at(exchange.t4), plain.offset_at(exchange.t4));
    }
}

#[test]
fn ordinary_two_way_jitter_stays_bounded_with_path_timing() {
    for drift_ppm in [-100.0, 100.0] {
        let remote = Remote {
            skew: 3_000_000_000,
            drift_ppm,
        };
        let mut path = ClockPath::default();
        let (errors, step) = errors_with(&remote, 2, 8 * 3600, 10, |clock, exchange| {
            clock.add_on_path(exchange, &mut path);
        });
        let worst = errors.iter().map(|(_, e)| e.abs()).fold(0.0, f64::max);
        assert!(worst < 2.0 * MS as f64, "worst error {worst} ns");
        assert!(step <= 1e9 * MAX_SLEW_PER_SECOND + 4.0);
    }
}

#[test]
fn each_connection_measures_its_own_round_trip_and_the_fastest_still_wins() {
    let mut clock = ClockEstimator::new();
    let mut video = ClockPath::default();
    let mut audio = ClockPath::default();
    let exchange = |n: u64, there: u64, back: u64| {
        let t1 = n * 500 * MS;
        Exchange {
            t1,
            t2: t1 + there * MS,
            t3: t1 + there * MS,
            t4: t1 + (there + back) * MS,
        }
    };
    // The video's handshake is fast. Then even the fastest video reply
    // waits 20 ms more, while the separate audio connection stays clear.
    clock.add_on_path(exchange(0, 1, 1), &mut video);
    for i in 1..=WINDOW as u64 {
        clock.add_on_path(exchange(i, 1, 21), &mut video);
        clock.add_on_path(exchange(i, 2, 2), &mut audio);
    }
    assert_eq!(video.rtt_ns(), Some(22 * MS));
    assert_eq!(audio.rtt_ns(), Some(4 * MS));
    assert_eq!(clock.rtt_ns(), audio.rtt_ns());
    assert_eq!(clock.offset_at(10_000 * MS), Some(0));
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
    let mut path = ClockPath::default();
    let invalid = Exchange {
        t1: 100,
        t2: 50,
        t3: 500,
        t4: 200,
    };
    clock.add(invalid);
    clock.add_on_path(invalid, &mut path);
    assert_eq!(path.rtt_ns(), None);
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

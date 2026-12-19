//! Exercise the receiver with continuous audio timestamps, even when
//! packets arrive in clumps. Count silent windows in the simulated OBS mix.
use super::{AudioClock, Mixed, Mixer, Playout, RATE, mix_clock};

const MS: u64 = 1_000_000;
const START: u64 = 10_000 * MS;

#[derive(Clone, Copy, Debug)]
struct Stream {
    frames: u32,
    delay_ms: u64,
    phase: u64,
}

#[derive(Default)]
struct Playback {
    silent: Vec<u64>,
    last_delay: u64,
    peak_after_start: u64,
}

impl Stream {
    fn run(self, seconds: u64, mut age: impl FnMut(u64) -> u64) -> Playback {
        let ns = |samples: u64| samples * 1_000_000_000 / u64::from(RATE);
        let window = ns(1024);
        let mut end = START - window + self.phase * window / 10;
        let mut now = START;
        let mut mixer = Mixer::default();
        let mut playout = Playout::default();
        let mut playback = Playback::default();
        for i in 0..seconds * u64::from(RATE) / u64::from(self.frames) {
            let t = ns(i * u64::from(self.frames));
            let capture = START + t;
            // Ordered transport: a delayed packet holds up those behind it.
            now = now.max(capture + age(t / MS) * MS);
            while end + window <= now {
                let before = mixer.queue.len();
                mixer.mix(end, end + window);
                if mixer.queue.len() == before && end >= START {
                    playback.silent.push((end - START) / MS);
                }
                end += window;
            }
            let clock = mix_clock(now, 0, now - end);
            let delay = self.delay_ms * MS;
            if let Some((stamp, step)) = playout.schedule(capture, self.frames, RATE, delay, clock)
            {
                assert!(stamp >= capture + delay);
                playback.last_delay = stamp - capture;
                if t >= 3000 * MS {
                    playback.peak_after_start = playback.peak_after_start.max(playback.last_delay);
                }
                let out = self.frames.saturating_add_signed(step);
                mixer.output(stamp, std::iter::repeat_n(stamp as f64, out as usize));
            }
        }
        assert_eq!(mixer.placed_late, 0, "{self:?}: OBS added buffering");
        playback
    }
}

#[test]
fn isolated_mixer_misses_do_not_add_up_after_catching_up() {
    // Both pauses leave less than a window of sound missing. In the six
    // seconds between them the first window has been fully recovered.
    for phase in 0..10 {
        let stream = Stream {
            frames: 1024,
            delay_ms: 40,
            phase,
        };
        let playback = stream.run(12, |t| match t {
            2000..2021 | 8000..8021 => 59,
            _ => 24,
        });
        for at in [2000, 8000] {
            let silent = playback
                .silent
                .iter()
                .filter(|&&t| (at..at + 1000).contains(&t))
                .count();
            if phase == 0 {
                // This phase really misses both deadlines.
                assert_eq!(silent, 1, "at {at}: {:?}", playback.silent);
            } else {
                assert!(silent <= 1, "{stream:?} at {at}: {:?}", playback.silent);
            }
        }
    }
}

#[test]
fn recurring_stalls() {
    for delay_ms in [40, 0] {
        for phase in 0..10 {
            let stream = Stream {
                frames: 1024,
                delay_ms,
                phase,
            };
            for period in [320, 1000] {
                let Playback { silent, .. } = stream.run(10, |t| {
                    24 + if t >= 2000 && t % period < 22 { 85 } else { 0 }
                });
                assert!(
                    silent.iter().all(|&t| t < 2400 + 3 * period),
                    "{stream:?}, period {period}: {silent:?}"
                );
            }
        }
    }
}

#[test]
fn immediate_buffering_step() {
    for phase in 0..10 {
        let stream = Stream {
            frames: 1024,
            delay_ms: 0,
            phase,
        };
        let Playback { silent, .. } = stream.run(8, |t| if t < 2050 { 24 } else { 125 });
        assert!(silent.iter().all(|&t| t < 2600), "{stream:?}: {silent:?}");
    }
}

#[test]
fn old_backlog_does_not_set_the_delay_after_a_game_switch() {
    let stream = Stream {
        frames: 1024,
        delay_ms: 40,
        phase: 0,
    };
    // A one-off stall while the sender adds 100 ms of buffering.
    let playback = stream.run(8, |t| match t {
        0..2000 => 24,
        2000..2022 => 750,
        _ => 124,
    });
    assert!(playback.silent.iter().all(|&t| t < 3100));
    assert_eq!(playback.peak_after_start, 129 * MS);
}

#[test]
fn game_switches_with_jitter_and_repeated_stalls() {
    // Sender buffering rises twice, then drains all at once. The receiver
    // must sustain sound between changes and shed the extra delay at the end.
    for frames in [480, 800, 1024] {
        for delay_ms in [0, 40, 95, 110] {
            for phase in 0..10 {
                let stream = Stream {
                    frames,
                    delay_ms,
                    phase,
                };
                let period = [150, 260, 420, 860, 1000][phase as usize % 5];
                let playback = stream.run(20, |t| {
                    let jitter = (t * 73 + phase) % 7;
                    let added = match t {
                        2000..6000 => 85,
                        6000..12000 => 128 + if t % period < 22 { 85 } else { 0 },
                        _ => 0,
                    };
                    24 + jitter + added
                });
                let bad: Vec<_> = playback
                    .silent
                    .into_iter()
                    .filter(|t| {
                        (3000..6000).contains(t) || (9200..12000).contains(t) || *t >= 17000
                    })
                    .collect();
                assert!(bad.is_empty(), "{stream:?} silent at {bad:?}");
                assert!(
                    playback.last_delay <= delay_ms.max(36) * MS,
                    "{stream:?}: {} ms",
                    playback.last_delay / MS
                );
            }
        }
    }
}

#[test]
fn jitter_near_the_deadline_does_not_restart_dropouts() {
    // Sweep scheduler decisions without allocating a sample queue. The
    // tests above separately check what OBS actually mixes at 48 kHz.
    let seed = std::env::var("TELEPORT_AUDIO_SEED")
        .map(|value| value.parse::<u64>().expect("integer seed"))
        .unwrap_or(7);
    let mut state = seed.max(1);
    let mut draw = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    for case in 0..20_000 {
        let frames = [480u32, 800, 1024][draw(3) as usize];
        let rate = [44100, 48000, 96000][draw(3) as usize];
        let ppm = draw(1001) as i64 - 500;
        let delay = [0, 20, 30, 40, 55, 95, 110, 165][draw(8) as usize] * MS;
        let window = 1024 * 1_000_000_000 / rate;
        let lag = window * draw(4);
        let phase = draw(window);
        let period = 150 + draw(851);
        let age = 22 + draw(9);
        let added = draw(180);
        let stall = 20 + draw(100);
        let mut now = START;
        let mut playout = Playout::default();
        for i in 0..16 * rate / u64::from(frames) {
            let t = i * u64::from(frames) * 1_000_000_000 / rate;
            let capture = START + t.saturating_add_signed(ppm * t as i64 / 1_000_000);
            let ms = t / MS;
            let mut wait = age + draw(7);
            if ms >= 2000 {
                wait += added;
                if ms % period < 24 {
                    wait += stall;
                }
            }
            now = now.max(capture + wait * MS);
            let until = now - lag - (now - lag + phase) % window;
            let clock = AudioClock {
                now,
                mixed: Some(Mixed { until, window }),
                lag,
            };
            let packet = playout.schedule(capture, frames, rate as u32, delay, clock);
            if ms >= 8000 {
                assert!(
                    packet.is_some(),
                    "seed {seed}, case {case}, packet {i}: {frames} frames at {rate} Hz, {ppm} ppm, delay {delay} ns, lag {lag} ns, phase {phase} ns, age {age} + {added} ms, stalls {stall} ms every {period} ms"
                );
            }
        }
    }
}

/// Like [`Stream::run`], but the delay comes from a picture source's
/// [`Timing`](crate::pacer::Timing), as in the plugin: frames 12 ms late at
/// 60 fps, the sound sampled while it settles and the audio lead reported
/// after each packet. Returns the silent windows (ms in) and the timing.
fn run_timed(
    phase: u64,
    seconds: u64,
    mut age: impl FnMut(u64) -> u64,
) -> (Vec<u64>, crate::pacer::Timing) {
    use crate::pacer::{Basis, Timing};
    const T: u64 = 16_666_667;
    const FRAMES: u32 = 1024;
    let ns = |samples: u64| samples * 1_000_000_000 / u64::from(RATE);
    let window = ns(1024);
    let mut end = START - window + phase * window / 10;
    let mut now = START;
    let mut mixer = Mixer::default();
    let mut playout = Playout::default();
    let mut timing = Timing::default();
    let mut silent = Vec::new();
    let mut frame = 0u64;
    for i in 0..seconds * u64::from(RATE) / u64::from(FRAMES) {
        let t = ns(i * u64::from(FRAMES));
        let capture = START + t;
        now = now.max(capture + age(t / MS) * MS);
        while START + frame * T + 12 * MS <= now {
            let at = START + frame * T;
            timing.video(at + 12 * MS, at, Basis::Picture, T);
            frame += 1;
        }
        while end + window <= now {
            let before = mixer.queue.len();
            mixer.mix(end, end + window);
            if mixer.queue.len() == before && end >= START {
                silent.push((end - START) / MS);
            }
            end += window;
        }
        // OBS mixes right at now, as in `Stream`.
        timing.audio_arrived(now, capture, 0);
        let Some(delay) = timing.audio(now, Basis::Picture, T) else {
            continue;
        };
        let clock = mix_clock(now, 0, now - end);
        if let Some((stamp, step)) = playout.schedule(capture, FRAMES, RATE, delay, clock) {
            assert!(stamp >= capture + delay);
            let out = FRAMES.saturating_add_signed(step);
            mixer.output(stamp, std::iter::repeat_n(stamp as f64, out as usize));
        }
        timing.audio_lead(now, Basis::Picture, playout.adaptive_delay());
    }
    assert_eq!(mixer.placed_late, 0, "phase {phase}: OBS added buffering");
    (silent, timing)
}

/// Sound 24-26 ms late while the connection settles, then jumpier (Wi-Fi,
/// a busy switch): one packet in four `extra` ms later than usual, for
/// 1.5 s every 10 s.
fn jumpier_after_settle(extra: u64) -> impl FnMut(u64) -> u64 {
    let mut i = 0u64;
    move |t_ms| {
        let jitter = (i * 37) % 3;
        let late = if t_ms >= 2000 && t_ms % 10_000 < 1_500 && i % 4 == 1 {
            24 + jitter + extra
        } else {
            24 + jitter
        };
        i += 1;
        late
    }
}

/// The delay picked covers the sound with room for jitter over its fastest
/// packet: sound that gets 10 ms jumpier after settle plays through, where
/// the latest packet sampled and 5 ms over it (31 ms) left 34 windows a
/// minute silent at 2 of 10 mixer phases. 1.8.8, picking 45 ms from the
/// picture alone with OBS's raw output, lost none.
#[test]
fn sound_jumpier_after_settle_drops_out_no_more_than_1_8_8() {
    use crate::pacer::{Basis, Timing};
    const T: u64 = 16_666_667;
    // What the receiver picks: frames 12 ms late (Faster Frame Capture),
    // sound as above, OBS mixing right at now (lag 0, as in `Stream`).
    let mut age = jumpier_after_settle(10);
    let mut timing = Timing::default();
    let packet = 1024 * 1_000_000_000 / u64::from(RATE);
    let (mut f, mut p) = (0u64, 0u64);
    while timing.delay().is_none() {
        let (vt, at) = (f * T, p * packet);
        if vt <= at {
            timing.video(START + vt + 12 * MS, START + vt, Basis::Picture, T);
            f += 1;
        } else {
            let now = START + at + age(at / MS) * MS;
            timing.audio_arrived(now, START + at, 0);
            timing.audio(now, Basis::Picture, T);
            p += 1;
        }
    }
    let joint = timing.delay().unwrap() / MS;
    assert_eq!(joint, 39);
    // The two clocks drift, so over a session the mix passes every phase.
    let mut total = [0usize; 2];
    for phase in 0..10 {
        for (k, delay_ms) in [joint, 45].into_iter().enumerate() {
            let stream = Stream {
                frames: 1024,
                delay_ms,
                phase,
            };
            let silent = stream.run(60, jumpier_after_settle(10)).silent;
            total[k] += silent.iter().filter(|&&t| t >= 2000).count();
        }
    }
    assert_eq!(total, [0, 0], "{joint} ms against 1.8.8's 45 ms");
    // And through the receiver's own timing, nothing moves.
    for phase in 0..10 {
        let (silent, timing) = run_timed(phase, 60, jumpier_after_settle(10));
        assert!(
            silent.iter().all(|&t| t < 2000),
            "phase {phase}: {silent:?}"
        );
        assert_eq!(timing.raises(), 0);
    }
}

/// Sound that gets jumpier after settle than the room it was given (one
/// packet in four 20 ms later, for 1.5 s every 10 s): the audio lead steps
/// in at the first burst and again at the second, and the delay then rises
/// to cover it, once. Later bursts play through.
#[test]
fn sound_that_keeps_arriving_too_late_raises_the_delay_once() {
    for phase in 0..10 {
        let (silent, timing) = run_timed(phase, 120, jumpier_after_settle(20));
        let late: Vec<_> = silent.iter().filter(|&&t| t >= 21_500).collect();
        assert!(late.is_empty(), "phase {phase}: {silent:?}");
        assert!(timing.sound_raises() <= 1, "phase {phase}");
        assert_eq!(timing.raises(), timing.sound_raises(), "phase {phase}");
        assert_eq!(timing.lowers(), 0, "phase {phase}");
    }
}

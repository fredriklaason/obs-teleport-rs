//! Virtual OBS clock. A trace contains inputs only, so it can be run on
//! another build without depending on the generator or the host scheduler.
use crate::chaos::Rng;
use engine::audio_timeline::{AudioClock, Mixed, Playout};
use engine::pacer::{Basis, Timing, buffered_audio_floor, display_tick};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MS: u64 = 1_000_000;
const START: u64 = 60_000 * MS;
pub enum Mode {
    Generate(u64),
    Replay(PathBuf),
    Minimize(PathBuf),
}
impl Mode {
    pub fn parse(flag: &str, value: &str) -> Result<Self, String> {
        Ok(match flag {
            "--simulate" => Self::Generate(
                value
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("expected a positive case count")?,
            ),
            "--replay" => Self::Replay(value.into()),
            _ => Self::Minimize(value.into()),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Trace {
    seed: u64,
    case: u64,
    rate: u32,
    ppm: i32,
    phase_ns: u64,
    render_hz: u32,
    events: Vec<(u32, Action)>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Action {
    Buffer(u16),
    Stall(u16),
    Silence(u16),
    Jump(i16),
    Duplicate,
    Packet(u16),
    MixerLag(u16),
    Immediate(bool),
    Reconnect,
    Takeover,
    VideoPause(u16),
    Fps(u16),
}

fn generate(r: &mut Rng, seed: u64, case: u64) -> Trace {
    use Action::*;
    let rate = r.pick(&[44100, 48000, 96000]);
    let mut trace = Trace {
        seed,
        case,
        rate,
        ppm: (r.next_u64() % 1001) as i32 - 500,
        phase_ns: r.next_u64() % (1_024_000_000_000 / u64::from(rate)),
        render_hz: r.pick(&[30, 60, 120, 144]),
        events: vec![],
    };
    let mut at = 1500;
    for _ in 0..15 {
        let d = r.pick(&[5, 21, 50, 85, 100, 150, 230, 500, 1100]);
        let action = match r.next_u64() % 14 {
            0 | 1 => Buffer(r.pick(&[0, 21, 42, 64, 85, 128, 149, 213])),
            2 | 3 => Stall(d),
            4 => Silence(d),
            5 => Jump(r.pick(&[-2000, -100, -16, 16, 150, 1000])),
            6 => Duplicate,
            7 => Packet(r.pick(&[256, 480, 800, 1024, 2048])),
            8 => MixerLag(r.pick(&[0, 21, 42, 85, 128])),
            9 => Immediate(r.next_u64().is_multiple_of(2)),
            10 => Reconnect,
            11 => Takeover,
            12 => VideoPause(d),
            _ => Fps(r.pick(&[30, 60, 120, 144])),
        };
        trace.events.push((at, action));
        at += r.pick(&[10, 20, 50, 100, 333, 500, 1000]);
    }
    trace
}

// Independent model of OBS's sample queue. A missed window advances the
// mixer cursor but consumes no samples. Counts suffice, even for long traces.
#[derive(Default)]
struct Mixer {
    end: u64,
    cursor: Option<u64>,
    next: Option<u64>,
    queued: u64,
}
impl Mixer {
    fn advance(&mut self, to: u64, rate: u64, check_from: u64) -> Result<(), String> {
        let window = 1_024_000_000_000 / rate;
        while self.end + window <= to {
            let start = self.end;
            self.end += window;
            if let Some(at) = self.cursor.filter(|&t| t < self.end) {
                // OBS truncates the first window's starting sample.
                let need = 1024 - at.saturating_sub(start) * rate / 1_000_000_000;
                self.cursor = Some(self.end);
                if self.queued >= need {
                    self.queued -= need;
                    continue;
                }
            }
            if start >= check_from {
                return Err("silent mixer window".into());
            }
        }
        Ok(())
    }
    fn output(&mut self, stamp: u64, frames: u64, rate: u64) -> Result<(), String> {
        let label = match self.next {
            Some(n) if n.abs_diff(stamp) < 70 * MS => n,
            _ => {
                if stamp < self.end {
                    return Err("OBS would add buffering".into());
                }
                self.queued = 0;
                self.cursor = Some(stamp);
                stamp
            }
        };
        self.queued += frames;
        self.next = Some(label + frames * 1_000_000_000 / rate);
        Ok(())
    }
}

impl Trace {
    fn validate(&self) -> Result<(), String> {
        if !matches!(self.rate, 44100 | 48000 | 96000)
            || self.ppm.unsigned_abs() > 1000
            || !(24..=240).contains(&self.render_hz)
            || self.phase_ns >= 1_024_000_000_000 / u64::from(self.rate)
            || self.events.len() > 4096
            || self.events.windows(2).any(|w| w[0].0 > w[1].0)
            || self.events.iter().any(|&(t, a)| {
                t > 3_600_000
                    || match a {
                        Action::Fps(f) => !(1..=240).contains(&f),
                        Action::Packet(n) => !(64..=4096).contains(&n),
                        _ => false,
                    }
            })
        {
            return Err("invalid or unsorted simulation trace".into());
        }
        Ok(())
    }
    fn play(&self) -> Result<(), String> {
        use Action::*;
        let rate = u64::from(self.rate);
        let interval = 1_000_000_000 / u64::from(self.render_hz);
        let window = 1_024_000_000_000 / rate;
        let mut mix = Mixer {
            end: START - self.phase_ns,
            ..Mixer::default()
        };
        let mut playout = Playout::default();
        let mut picture = Timing::default();
        let mut track = Timing::default();
        let mut events = self.events.iter().peekable();
        let mut frames = 1024u32;
        let mut samples = 0;
        let mut last_stamp = START;
        let mut now = START;
        let (mut video, mut prev_tick, mut fps) = (START, None, 60u64);
        let (mut pause, mut silence, mut blocked, mut lag, mut buffer) = (0, 0, 0, 0, 0);
        let mut immediate = false;
        // Restore the feed independently of event deletion during shrinking.
        let restore = START + (u64::from(self.events.last().map_or(0, |e| e.0)) + 1500) * MS;
        let settled = restore + 10_000 * MS;
        let mut restored = false;
        loop {
            let time = samples * 1_000_000_000 / rate;
            let capture =
                START + time.saturating_add_signed(time as i64 * i64::from(self.ppm) / 1_000_000);
            if capture >= settled + 10_000 * MS {
                break;
            }
            let mut stamp = capture;
            while let Some(&&(at, a)) = events.peek() {
                if START + u64::from(at) * MS > capture {
                    break;
                }
                events.next();
                match a {
                    Buffer(ms) => buffer = u64::from(ms) * MS,
                    Stall(ms) => blocked = capture + u64::from(ms) * MS,
                    Silence(ms) => silence = capture + u64::from(ms) * MS,
                    Jump(ms) => stamp = capture.saturating_add_signed(i64::from(ms) * MS as i64),
                    Duplicate => stamp = last_stamp,
                    Packet(n) => frames = u32::from(n),
                    MixerLag(ms) => lag = u64::from(ms) * MS,
                    Immediate(on) => {
                        immediate = on;
                        picture.reset()
                    }
                    Reconnect => {
                        picture.reset();
                        track.reset();
                        playout.reset_connection()
                    }
                    Takeover => {
                        picture.took_over();
                        track.took_over()
                    }
                    VideoPause(ms) => pause = capture + u64::from(ms) * MS,
                    Fps(n) => fps = u64::from(n),
                }
            }
            if !restored && capture >= restore {
                restored = true;
                buffer = 0;
                lag = 0;
                pause = 0;
                silence = 0;
                blocked = 0;
                frames = 1024;
                fps = 60;
            }
            samples += u64::from(frames);
            while video <= capture {
                if video >= pause {
                    let basis = if immediate {
                        Basis::Immediate
                    } else {
                        Basis::Picture
                    };
                    if let Some(delay) = picture.video(video + 18 * MS, video, basis, interval) {
                        let due = video + delay;
                        let tick = display_tick(
                            due,
                            Some((video / interval * interval, interval)),
                            prev_tick,
                        );
                        if tick + interval / 2 < due || tick > due + interval / 2 + 3 * MS {
                            return Err("picture outside render tolerance".into());
                        }
                        prev_tick = Some(tick);
                    }
                }
                video += 1_000_000_000 / fps;
            }
            if capture < silence {
                continue;
            }
            last_stamp = stamp;
            let age = u64::from(frames) * 1_000_000_000 / rate + 3 * MS;
            now = now.max(capture + buffer + age).max(blocked);
            mix.advance(now.saturating_sub(lag), rate, settled)?;
            let Some(delay) = track.audio(now, Basis::Follow(picture.delay()), interval) else {
                if capture > settled {
                    return Err("track never started".into());
                }
                continue;
            };
            let clock = AudioClock {
                now,
                mixed: Some(Mixed {
                    until: mix.end,
                    window,
                }),
                lag,
            };
            let hold = buffer + age.saturating_sub(3 * MS);
            let Some((out, step)) =
                playout.schedule_with_sender_hold(stamp, frames, self.rate, delay, clock, hold)
            else {
                if capture >= settled {
                    return Err("dropped settled packet".into());
                }
                continue;
            };
            let confirmed_needed = if buffer >= 20 * MS {
                playout
                    .adaptive_delay()
                    .unwrap_or(0)
                    .max(buffered_audio_floor(hold, lag))
            } else {
                0
            };
            let basis = if immediate {
                Basis::Immediate
            } else {
                Basis::Picture
            };
            picture.sync_audio(now, basis, confirmed_needed);
            if out < stamp + delay || step.unsigned_abs() > 8 {
                return Err("invalid sample correction".into());
            }
            if capture >= settled {
                if picture.delay() != Some(delay) {
                    return Err("track missed picture delay".into());
                }
                if out > capture + delay.max(age + 8 * MS) {
                    return Err("persistent excess delay".into());
                }
            }
            mix.output(out, u64::from(frames.saturating_add_signed(step)), rate)?;
        }
        Ok(())
    }
}

// Delete chunks, then individual actions, preserving the original failure.
fn minimize(trace: &mut Trace, failure: &str) {
    shrink(trace, |t| t.play().err().as_deref() == Some(failure));
}

fn shrink(trace: &mut Trace, reproduces: impl Fn(&Trace) -> bool) {
    let mut chunk = trace.events.len().div_ceil(2);
    while chunk > 0 {
        let mut i = 0;
        while i < trace.events.len() {
            let mut candidate = trace.clone();
            candidate
                .events
                .drain(i..(i + chunk).min(trace.events.len()));
            if reproduces(&candidate) {
                *trace = candidate;
                i = 0
            } else {
                i += chunk
            }
        }
        chunk /= 2;
    }
}
fn save(out: &Path, name: &str, t: &Trace) -> Result<(), String> {
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    std::fs::write(out.join(name), serde_json::to_vec_pretty(t).unwrap()).map_err(|e| e.to_string())
}
pub fn run(mode: Mode, seed: u64, out: &Path) -> Result<(), String> {
    match mode {
        Mode::Generate(n) => {
            let mut r = Rng::new(seed);
            for case in 0..n {
                let mut trace = generate(&mut r, seed, case);
                if let Err(failure) = trace.play() {
                    save(out, "failure.json", &trace)?;
                    minimize(&mut trace, &failure);
                    save(out, "minimal.json", &trace)?;
                    return Err(format!(
                        "seed {seed}, case {case}: {failure}; replay {}/minimal.json",
                        out.display()
                    ));
                }
            }
            println!("{n} virtual streams passed (seed {seed})");
            Ok(())
        }
        Mode::Replay(ref path) | Mode::Minimize(ref path) => {
            let mut trace: Trace =
                serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            trace.validate()?;
            if matches!(mode, Mode::Minimize(_)) {
                let failure = trace.play().err().ok_or("trace no longer fails")?;
                minimize(&mut trace, &failure);
                save(out, "minimal.json", &trace)?;
                println!("{} events reproduce {failure}", trace.events.len());
                Ok(())
            } else {
                trace.play()?;
                println!("replay passed");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shrinking_keeps_the_triggering_events_at_their_original_times() {
        let mut trace = generate(&mut Rng::new(7), 7, 0);
        let first = trace.events[2].0;
        let second = trace.events[8].0;
        shrink(&mut trace, |t| {
            [first, second]
                .iter()
                .all(|at| t.events.iter().any(|e| e.0 == *at))
        });
        assert_eq!(
            trace.events.iter().map(|e| e.0).collect::<Vec<_>>(),
            [first, second]
        );
    }

    #[test]
    fn invalid_timing_inputs_are_rejected_before_playback() {
        let mut trace = generate(&mut Rng::new(7), 7, 0);
        trace.events = vec![(5, Action::Packet(0))];
        assert!(trace.validate().is_err());
        trace.events = vec![(10, Action::Takeover), (5, Action::Duplicate)];
        assert!(trace.validate().is_err());
        trace.events.clear();
        trace.rate = 0;
        assert!(trace.validate().is_err());
    }

    #[test]
    fn recovering_near_the_obs_smoothing_limit_does_not_leave_a_later_hole() {
        // Reduced from --simulate 20000 --seed 42. At 44.1 kHz, three
        // missed windows move the mixer by 69.66 ms. A later correction
        // can cross OBS's 70 ms threshold long after the feed recovers.
        use Action::*;
        Trace {
            seed: 42,
            case: 376,
            rate: 44_100,
            ppm: 80,
            phase_ns: 14_239_766,
            render_hz: 144,
            events: vec![
                (1863, Buffer(42)),
                (2863, Immediate(true)),
                (4512, MixerLag(128)),
                (4845, Silence(85)),
                (5045, Buffer(128)),
            ],
        }
        .play()
        .unwrap();
    }

    #[test]
    fn seeded_traces_round_trip_and_recover() {
        let mut r = Rng::new(7);
        for case in 0..100 {
            let trace = generate(&mut r, 7, case);
            let restored: Trace =
                serde_json::from_slice(&serde_json::to_vec(&trace).unwrap()).unwrap();
            restored.validate().unwrap();
            restored.play().unwrap_or_else(|e| panic!("{e}: {trace:?}"));
        }
    }
}

//! Virtual OBS clock. A trace contains inputs only, so it can be run on
//! another build without depending on the generator or the host scheduler.
use crate::Rng;
use engine::audio_timeline::{AudioClock, Mixed, Playout};
use engine::pacer::{Basis, Timing, buffered_audio_floor, display_tick};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MS: u64 = 1_000_000;
const START: u64 = 60_000 * MS;
// Allow a missed-deadline recovery (200 ms) plus queue refill, but
// catch interruptions substantially shorter than the settled tail.
const INTERRUPTION: u64 = 350 * MS;
const STARTUP: u64 = 3000 * MS;

pub enum Mode {
    Generate(u64),
    Replay(PathBuf),
    ReplayFuzz(PathBuf),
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
            "--replay-fuzz" => Self::ReplayFuzz(value.into()),
            "--replay" => Self::Replay(value.into()),
            "--minimize" => Self::Minimize(value.into()),
            _ => return Err(format!("unknown simulation mode {flag}")),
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

// Judge progress only while input is available. Startup and reconnects
// can legitimately wait for Timing's three-second fallback. Once running,
// even a gap that heals before the end of the trace matters.
#[derive(Default)]
struct Progress {
    waiting: Option<u64>,
    last_tick: Option<u64>,
}

impl Progress {
    fn video(&mut self, capture: u64, tick: Option<u64>) -> Result<(), String> {
        if let Some(tick) = tick
            && self.last_tick.is_none_or(|last| tick > last)
        {
            self.last_tick = Some(tick);
            self.waiting = None;
            return Ok(());
        }
        let since = *self.waiting.get_or_insert(capture);
        let budget = if self.last_tick.is_some() {
            INTERRUPTION
        } else {
            STARTUP
        };
        if capture - since >= budget {
            return Err("picture stopped advancing with video input".into());
        }
        Ok(())
    }
}

// Room and cushion the scheduler adds when it moves the sound later. OBS
// can leave that much silence, but settled playback needs it once at most.
const LEAD_STEP: u64 = 5 * MS;

// Independent model of OBS's sample queue. A missed window advances the
// mixer cursor but consumes no samples. Counts suffice, even for long traces.
#[derive(Default)]
struct Mixer {
    end: u64,
    cursor: Option<u64>,
    next: Option<u64>,
    queued: u64,
    // Silent stretches of the queue, as sample offsets from its front.
    gaps: Vec<(u64, u64)>,
    // Gaps of at most `LEAD_STEP` played in settled playback.
    steps: u32,
    // OBS's `last_audio_input_buf_size` and `pending_stop`.
    short_at: u64,
    stopping: bool,
    // First mix due after startup or an input discontinuity, then the
    // end of the last audible window. Settled playback permits no gaps.
    expected_from: Option<u64>,
    previous_delay: u64,
    excess_since: Option<(u64, u64)>,
    sync_target: u64,
}
impl Mixer {
    fn interrupted(&mut self) {
        self.expected_from = None;
        self.excess_since = None;
    }

    fn expect_audio(&mut self, input: u64, capture: u64, delay: u64) {
        // Increasing picture delay intentionally leaves room to refill
        // the queue. Charge only the increase, once.
        if let Some(from) = &mut self.expected_from {
            *from += delay.saturating_sub(self.previous_delay);
        } else {
            self.expected_from = Some(self.end.max(input).max(capture + delay));
        }
        self.previous_delay = delay;
    }

    // Compare the actual sample position to the picture, accounting for
    // audio that could not possibly have arrived in time. Allow three
    // complete one-second lead spans, a partial span and two seconds
    // of correction (about 7 ms even at 2048 frames and 44.1 kHz).
    fn check_sync(&mut self, capture: u64, target: u64, first: u64) -> Result<(), String> {
        // A change in packet duration, hold, mixer lag or picture delay
        // can move the target even as the queue is catching up. Compare
        // progress only across packets with the same target latency.
        if self.sync_target != target {
            self.sync_target = target;
            self.excess_since = None;
        }
        let skew = first.abs_diff(capture + target);
        if skew <= 70 * MS {
            self.excess_since = None;
        } else {
            // Gradual correction (up to eight samples per block) can
            // take longer. Require measurable progress each interval.
            let (since, peak) = self.excess_since.get_or_insert((capture, skew));
            *peak = (*peak).max(skew);
            if capture - *since >= 6000 * MS {
                if skew + 5 * MS > *peak {
                    return Err("sustained audio drift from picture".into());
                }
                self.excess_since = Some((capture, skew));
            }
        }
        Ok(())
    }

    fn advance(&mut self, to: u64, rate: u64, check_from: u64) -> Result<(), String> {
        let window = 1_024_000_000_000 / rate;
        while self.end + window <= to {
            let start = self.end;
            self.end += window;
            if let Some(at) = self.cursor.filter(|&t| t < self.end) {
                // OBS truncates the first window's starting sample.
                let need = 1024 - at.saturating_sub(start) * rate / 1_000_000_000;
                self.cursor = Some(self.end);
                if self.queued < need {
                    self.discard_if_stopped();
                } else {
                    self.queued -= need;
                    self.short_at = 0;
                    self.stopping = false;
                    let short = LEAD_STEP * rate / 1_000_000_000;
                    let mut silent = false;
                    for &(from, to) in self.gaps.iter().filter(|gap| gap.0 < need) {
                        silent |= to - from > short;
                        if start >= check_from && to <= need {
                            self.steps += 1;
                            silent |= self.steps > 1;
                        }
                    }
                    self.gaps.retain_mut(|gap| {
                        *gap = (gap.0.saturating_sub(need), gap.1.saturating_sub(need));
                        gap.1 > 0
                    });
                    if !silent {
                        self.expected_from = self.expected_from.map(|from| from.max(self.end));
                        continue;
                    }
                }
            }
            if start >= check_from {
                return Err("silent mixer window".into());
            }
            if self
                .expected_from
                .is_some_and(|from| self.end >= from + INTERRUPTION)
            {
                return Err("sustained mixer silence with audio input".into());
            }
        }
        Ok(())
    }

    // Too little queued for a window, and nothing new in three of them:
    // OBS drops the rest and places the next packet afresh.
    fn discard_if_stopped(&mut self) {
        if self.queued == 0 {
        } else if self.short_at != self.queued {
            self.short_at = self.queued;
        } else if !self.stopping {
            self.stopping = true;
        } else {
            self.queued = 0;
            self.gaps.clear();
            self.short_at = 0;
            self.stopping = false;
            self.cursor = None;
        }
    }

    // OBS writes the packet at its timestamp (`source_output_audio_place`):
    // what is queued before that still plays, a gap in between is silent and
    // anything queued after it goes.
    fn place(&mut self, stamp: u64, rate: u64) {
        let Some(cursor) = self.cursor.filter(|&cursor| cursor <= stamp) else {
            self.queued = 0;
            self.gaps.clear();
            self.cursor = Some(stamp);
            return;
        };
        let at = (stamp - cursor) * rate / 1_000_000_000;
        self.gaps.retain_mut(|gap| {
            gap.1 = gap.1.min(at);
            gap.0 < gap.1
        });
        if at > self.queued {
            self.gaps.push((self.queued, at));
        }
        self.queued = at;
    }

    // Where the first sample actually plays, including any queued audio.
    fn output(&mut self, stamp: u64, frames: u64, rate: u64) -> Result<u64, String> {
        let near = self.next.filter(|n| n.abs_diff(stamp) < 70 * MS);
        let label = near.unwrap_or(stamp);
        if near.is_none() || self.cursor.is_none() {
            if label < self.end {
                return Err("OBS would add buffering".into());
            }
            self.place(label, rate);
        }
        let first = self.cursor.expect("packet placed") + self.queued * 1_000_000_000 / rate;
        self.queued += frames;
        self.short_at = 0;
        self.next = Some(label + frames * 1_000_000_000 / rate);
        Ok(first)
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
        let mut progress = Progress::default();
        let mut waiting_for_track = None;
        let mut last_input = None;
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
                if matches!(a, Immediate(_) | Reconnect | Takeover) {
                    progress = Progress::default();
                }
                if matches!(a, Reconnect | Takeover) {
                    mix.interrupted();
                    waiting_for_track = None;
                }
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
                    VideoPause(ms) => {
                        progress.waiting = None;
                        pause = capture + u64::from(ms) * MS;
                    }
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
                        progress.video(video, Some(tick))?;
                    } else {
                        progress.video(video, None)?;
                    }
                }
                video += 1_000_000_000 / fps;
            }
            if capture < silence {
                mix.interrupted();
                continue;
            }
            last_stamp = stamp;
            let age = u64::from(frames) * 1_000_000_000 / rate + 3 * MS;
            now = now.max(capture + buffer + age).max(blocked);
            let input = now.saturating_sub(lag);
            // A stall, missing source packets, or a step in sender hold
            // or mixer lag can move the mixer past a stretch with no data.
            if stamp != capture || last_input.is_some_and(|last| input > last + age + 2 * MS) {
                mix.interrupted();
            }
            last_input = Some(input);
            mix.advance(input, rate, settled)?;
            let Some(delay) = track.audio(now, Basis::Follow(picture.delay()), interval) else {
                if capture > settled || now - *waiting_for_track.get_or_insert(now) >= STARTUP {
                    return Err("track never started".into());
                }
                continue;
            };
            waiting_for_track = None;
            if stamp == capture {
                mix.expect_audio(input, capture, delay);
            }
            if picture.delay().is_some_and(|d| d != delay) {
                return Err("track missed picture delay".into());
            }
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
            let placed = u64::from(frames.saturating_add_signed(step));
            let first = mix.output(out, placed, rate)?;
            if stamp == capture {
                mix.check_sync(capture, delay.max(input.saturating_sub(capture)), first)?;
            }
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
// Fixed-width records keep mutations local. Every byte string maps to a
// bounded trace, so the fuzzer spends its budget inside the timing engine.
fn decode(bytes: &[u8]) -> Trace {
    use Action::*;
    let mut header = [0; 6];
    let len = bytes.len().min(header.len());
    header[..len].copy_from_slice(&bytes[..len]);
    let rate = [48000, 44100, 96000][usize::from(header[0] % 3)];
    let window = 1_024_000_000_000 / u64::from(rate);
    let mut at = 1500;
    let mut events = Vec::new();
    for record in bytes[len..].as_chunks::<5>().0.iter().take(64) {
        let value = u16::from_le_bytes([record[1], record[2]]);
        at += u32::from(u16::from_le_bytes([record[3], record[4]]) % 2001);
        let action = match record[0] % 12 {
            0 => Buffer(value % 251),
            1 => Stall(value % 1501),
            2 => Silence(value % 1501),
            3 => Jump((value % 4001) as i16 - 2000),
            4 => Duplicate,
            5 => Packet(256 + value % 1793),
            6 => MixerLag(value % 151),
            7 => Immediate(value & 1 != 0),
            8 => Reconnect,
            9 => Takeover,
            10 => VideoPause(value % 1501),
            _ => Fps(24 + value % 217),
        };
        events.push((at, action));
    }
    Trace {
        seed: 0,
        case: 0,
        rate,
        ppm: i32::from(u16::from_le_bytes([header[2], header[3]]) % 1001) - 500,
        phase_ns: u64::from(u16::from_le_bytes([header[4], header[5]])) * window / 65536,
        render_hz: 24 + u32::from(header[1] % 217),
        events,
    }
}

fn check(mut trace: Trace, out: &Path) -> Result<(), String> {
    if let Err(failure) = trace.play() {
        save(out, "failure.json", &trace)?;
        minimize(&mut trace, &failure);
        save(out, "minimal.json", &trace)?;
        return Err(format!(
            "seed {}, case {}: {failure}; replay {}/minimal.json",
            trace.seed,
            trace.case,
            out.display()
        ));
    }
    Ok(())
}

#[cfg(feature = "libfuzzer-sys")]
pub fn fuzz(bytes: &[u8]) -> Result<(), String> {
    check(decode(bytes), Path::new("harness-report/fuzz"))
}

pub fn run(mode: Mode, seed: u64, out: &Path) -> Result<(), String> {
    match mode {
        Mode::Generate(n) => {
            let mut r = Rng::new(seed);
            for case in 0..n {
                check(generate(&mut r, seed, case), out)?;
            }
            println!("{n} virtual streams passed (seed {seed})");
            Ok(())
        }
        Mode::ReplayFuzz(path) => {
            let input = decode(&std::fs::read(path).map_err(|e| e.to_string())?);
            save(out, "trace.json", &input)?;
            check(input, out)?;
            println!("fuzz replay passed");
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
    fn fuzz_records_are_bounded_and_replay_as_ordinary_traces() {
        let mut bytes = vec![1, 120, 0, 0, 255, 255];
        for i in 0..80 {
            bytes.extend_from_slice(&[i, 255, 255, 255, 255]);
        }
        for len in 0..=bytes.len() {
            let trace = decode(&bytes[..len]);
            trace.validate().unwrap();
            assert_eq!(trace.events.len(), (len.saturating_sub(6) / 5).min(64));
        }
        let trace = decode(&bytes);
        let saved = serde_json::to_vec(&trace).unwrap();
        let replay: Trace = serde_json::from_slice(&saved).unwrap();
        assert_eq!(serde_json::to_vec(&replay).unwrap(), saved);
        replay.play().unwrap();
    }

    #[test]
    fn silence_before_the_settled_tail_is_detected_even_with_queued_samples() {
        let mut mix = Mixer::default();
        mix.advance(1500 * MS, 48000, 10_000 * MS).unwrap();
        mix.expected_from = Some(1500 * MS);
        mix.output(2200 * MS, 48000, 48000).unwrap();
        mix.advance(1800 * MS, 48000, 10_000 * MS).unwrap();
        assert_eq!(
            mix.advance(1900 * MS, 48000, 10_000 * MS).unwrap_err(),
            "sustained mixer silence with audio input"
        );
    }

    #[test]
    fn a_packet_placed_past_the_queue_keeps_it_and_leaves_only_the_gap_silent() {
        // 480 ms queued from 0, then a packet at 600 ms: 120 ms of silence.
        let queue = || {
            let mut mix = Mixer::default();
            mix.output(0, 480 * 48, 48000).unwrap();
            mix.output(600 * MS, 480 * 48, 48000).unwrap();
            mix
        };
        // 22 windows of 21.3 ms play before the gap, and it fails there.
        queue().advance(469 * MS, 48000, 0).unwrap();
        assert_eq!(
            queue().advance(491 * MS, 48000, 0).unwrap_err(),
            "silent mixer window"
        );
        // Sound again from 618.7 ms, the first whole window after it, to 1080.
        queue().advance(1067 * MS, 48000, 618 * MS).unwrap();
        assert!(queue().advance(1100 * MS, 48000, 618 * MS).is_err());
    }

    #[test]
    fn one_lead_step_is_allowed_but_not_a_second_or_a_longer_one() {
        // 480 ms packets, each placed `gap` ms after the one before ends.
        let play = |gap: u64, packets: u64| {
            let mut mix = Mixer::default();
            for i in 0..packets {
                mix.output(i * (480 + gap) * MS, 480 * 48, 48000).unwrap();
                mix.next = None;
            }
            mix.advance((packets * 480 - 22) * MS, 48000, 0)
        };
        assert_eq!(play(4, 2), Ok(()));
        assert!(play(4, 3).is_err());
        assert!(play(6, 2).is_err());
    }

    #[test]
    fn a_packet_placed_inside_the_queue_replaces_only_what_follows() {
        let mut mix = Mixer::default();
        mix.output(0, 480 * 48, 48000).unwrap();
        mix.output(200 * MS, 100 * 48, 48000).unwrap();
        assert_eq!(mix.queued, 300 * 48);
        mix.advance(298 * MS, 48000, 0).unwrap();
        assert!(mix.advance(330 * MS, 48000, 0).is_err());
    }

    #[test]
    fn leftover_sound_is_dropped_after_three_short_windows() {
        let left = |windows: u64| {
            let mut mix = Mixer::default();
            mix.output(0, 1500, 48000).unwrap();
            mix.advance((1 + windows) * 1024 * 1_000_000 / 48, 48000, u64::MAX)
                .unwrap();
            (mix.queued, mix.cursor.is_some())
        };
        assert_eq!(left(2), (476, true));
        assert_eq!(left(3), (0, false));
    }

    #[test]
    fn sound_queued_before_a_pause_still_plays() {
        // Reduced from --simulate 1000000 --seed 51273644044, case 860718.
        // OBS mixes 128 ms behind, so 200 ms is queued when the sound pauses.
        use Action::*;
        Trace {
            seed: 51_273_644_044,
            case: 860_718,
            rate: 44_100,
            ppm: -130,
            phase_ns: 21_018_621,
            render_hz: 60,
            events: vec![
                (1500, Stall(500)),
                (1833, Immediate(true)),
                (1893, Buffer(42)),
                (2513, Packet(2048)),
                (3683, Buffer(0)),
                (4183, MixerLag(128)),
                (4233, Packet(1024)),
                (5733, Silence(85)),
            ],
        }
        .play()
        .unwrap();
    }

    #[test]
    fn a_stall_that_makes_obs_drop_the_queue_adds_no_buffering() {
        // Reduced from --simulate 1000000 --seed 1003, case 2762. OBS mixes
        // two windows without the stream, a packet too late to use is left
        // out, and it mixes a third.
        use Action::*;
        Trace {
            seed: 1003,
            case: 2762,
            rate: 48_000,
            ppm: 180,
            phase_ns: 19_468_403,
            render_hz: 60,
            events: vec![(1500, Stall(85)), (1520, Buffer(42))],
        }
        .play()
        .unwrap();
    }

    #[test]
    fn drift_must_shrink_while_the_stream_runs() {
        let mut mix = Mixer::default();
        mix.check_sync(0, 0, 120 * MS).unwrap();
        mix.check_sync(6000 * MS, 0, 6100 * MS).unwrap();
        assert_eq!(
            mix.check_sync(12000 * MS, 0, 12100 * MS).unwrap_err(),
            "sustained audio drift from picture"
        );
        // The target moves by 20 ms while the queue drains.
        mix.check_sync(18000 * MS, 20 * MS, 18120 * MS).unwrap();
    }

    #[test]
    fn old_timestamps_do_not_open_a_hole_in_fresh_audio() {
        let trace: Trace =
            serde_json::from_str(include_str!("../../../fixtures/stale-lead.json")).unwrap();
        trace.validate().unwrap();
        trace.play().unwrap();
    }

    #[test]
    fn planned_silence_with_a_simultaneous_lag_change_is_not_a_dropout() {
        let mut trace = decode(&[]);
        trace.events = vec![
            (1833, Action::Buffer(213)),
            (3913, Action::Buffer(0)),
            (4973, Action::Silence(100)),
            (4983, Action::MixerLag(128)),
        ];
        trace.play().unwrap();
    }

    #[test]
    fn a_repeated_render_tick_is_only_allowed_briefly_after_startup() {
        let mut progress = Progress::default();
        progress.video(0, None).unwrap();
        progress.video(1000 * MS, Some(1)).unwrap();
        progress.video(1010 * MS, Some(1)).unwrap();
        assert!(progress.video(1400 * MS, Some(1)).is_err());
    }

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

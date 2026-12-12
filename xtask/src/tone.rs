//! Audio for the smoke test's round trip through OBS: a Teleport sender in
//! this process sends known packets to a Teleport RS source, OBS hands them
//! to a Teleport RS (Audio) filter on that source, and a receiver here
//! checks what the filter sends back. That covers the plugin's audio glue
//! on both sides: OBS's output-audio call and its audio filter callback.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use engine::media::FrameRef;
use engine::proto::clock::SETTLING_SLEW_PER_SECOND;
use engine::proto::{ColorInfo, Transfer};
use engine::{AudioFrame, FrameSink, Sender, Status};

/// OBS's mixer format: 48 kHz stereo in 1024-sample packets.
pub const RATE: u32 = 48_000;
const FRAMES: u32 = 1024;
const CHANNELS: usize = 2;
/// Two seconds of audio.
pub const PACKETS: u64 = 94;

fn offset_ns(n: u64) -> u64 {
    (u128::from(n) * u128::from(FRAMES) * 1_000_000_000 / u128::from(RATE)) as u64
}

/// Packet `n`: a quiet ramp per channel whose first left sample names the
/// packet (`n / 65536`, exact in f32), all within ±1 so nothing clips.
fn packet(n: u64) -> [Vec<f32>; CHANNELS] {
    std::array::from_fn(|channel| {
        let mut plane: Vec<f32> = (0..u64::from(FRAMES))
            .map(|i| {
                let k = (n * u64::from(FRAMES) + i) * (channel as u64 + 1);
                (k % 2000) as f32 / 4000.0 - 0.25
            })
            .collect();
        if channel == 0 {
            plane[0] = n as f32 / 65536.0;
        }
        plane
    })
}

/// Pushes [`PACKETS`] packets on `track` (OBS mix index) in real time and
/// returns when each was pushed, on [`engine::clock`].
pub fn send(sender: &Sender, track: u8) -> Vec<u64> {
    let start = Instant::now();
    // This round trip checks every sample through the source and filter.
    // Send the tone 300 ms ahead of playback so a scheduling stall does
    // not make OBS mix past it and trigger the receiver's time correction.
    // The latency smoke sends at playback time to measure no-delay audio.
    const PREROLL_NS: u64 = 300_000_000;
    let t0 = engine::clock::now() + PREROLL_NS;
    let mut pushed = Vec::with_capacity(PACKETS as usize);
    for n in 0..PACKETS {
        let due = start + Duration::from_nanos(offset_ns(n));
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let planes = packet(n);
        let planes: Vec<&[f32]> = planes.iter().map(Vec::as_slice).collect();
        pushed.push(engine::clock::now());
        sender.push_audio(track, &planes, FRAMES, RATE, t0 + offset_ns(n));
    }
    pushed
}

/// One received packet: its index if readable, whether every sample and
/// its shape match, its timestamp, and when it arrived (on
/// [`engine::clock`]).
struct Got {
    n: Option<u64>,
    exact: bool,
    timestamp_ns: u64,
    arrived_ns: u64,
}

/// The receiving end: records audio and the connection status.
#[derive(Default)]
pub struct Listener {
    state: Mutex<(Vec<Got>, Option<Status>)>,
    changed: Condvar,
}

impl FrameSink for Listener {
    fn video(&self, _: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {}

    fn audio(&self, audio: &AudioFrame<'_>) {
        self.heard(audio, engine::clock::now());
    }

    fn clear(&self) {}

    fn status(&self, status: &Status) {
        self.state.lock().unwrap().1 = Some(status.clone());
        self.changed.notify_all();
    }
}

impl Listener {
    /// Records `audio`, which arrived at `arrived_ns`.
    fn heard(&self, audio: &AudioFrame<'_>, arrived_ns: u64) {
        let samples: Vec<f32> = audio
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        let n = samples
            .first()
            .map(|s| f64::from(*s) * 65536.0)
            .filter(|v| *v >= 0.0 && v.fract() == 0.0 && *v < PACKETS as f64)
            .map(|v| v as u64);
        let exact = n.is_some_and(|n| {
            audio.sample_rate == RATE
                && usize::from(audio.channels) == CHANNELS
                && audio.frames == FRAMES
                && samples
                    .iter()
                    .map(|s| s.to_bits())
                    .eq(packet(n).iter().flatten().map(|s| s.to_bits()))
        });
        self.state.lock().unwrap().0.push(Got {
            n,
            exact,
            timestamp_ns: audio.timestamp_ns,
            arrived_ns,
        });
        self.changed.notify_all();
    }

    /// Waits until the receiver reports Connected (handshake and clock sync
    /// done).
    pub fn wait_connected(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            if matches!(state.1, Some(Status::Connected { .. })) {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "the receiver never connected to the filter: {:?}",
                    state.1
                ));
            }
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
    }

    /// The verdict on what arrived: every packet, sample-exact, in order,
    /// with timestamps spaced as sent. `pushed` is what [`send`] returned.
    ///
    /// Spaced as sent, give or take what the clock estimates may do: the
    /// source in OBS and the receiver here each map the sending clock onto
    /// their own with an estimate that moves up to
    /// [`SETTLING_SLEW_PER_SECOND`] while it settles. Between two packets
    /// each estimate can therefore move that rate times the time from the
    /// first one's push to the second one's return, which a starved
    /// machine stretches: the 3.3 ms step seen on a 3-core CI runner takes
    /// a pair 82 ms apart. A timestamp off by a packet's length (21 ms)
    /// passes only beside a 0.5 s stall.
    pub fn verdict(&self, pushed: &[u64]) -> Result<String, String> {
        let state = self.state.lock().unwrap();
        let got = &state.0;
        let damaged = got.iter().filter(|g| !g.exact).count();
        let order: Vec<u64> = got.iter().filter_map(|g| g.n).collect();
        let in_order = order.windows(2).all(|w| w[1] == w[0] + 1);
        // (step, allowed, packets) per consecutive pair, in ms.
        let mut steps: Vec<(f64, f64, u64, u64)> = Vec::new();
        for pair in got.windows(2) {
            if let (Some(a), Some(b)) = (pair[0].n, pair[1].n) {
                let spacing = offset_ns(b) as f64 - offset_ns(a) as f64;
                let step = pair[1].timestamp_ns as f64 - pair[0].timestamp_ns as f64 - spacing;
                let between = pushed
                    .get(a as usize)
                    .map_or(0.0, |&at| pair[1].arrived_ns.saturating_sub(at) as f64);
                // Both receivers' estimates, plus rounding.
                let allowed = 2.0 * SETTLING_SLEW_PER_SECOND * between + 1_000.0;
                steps.push((step.abs() / 1e6, allowed / 1e6, a, b));
            }
        }
        let largest = steps.iter().copied().max_by(|x, y| x.0.total_cmp(&y.0));
        let over = steps.iter().copied().find(|s| s.0 > s.1);
        let mut summary = format!(
            "{} of {PACKETS} packets back, {damaged} changed, {}, largest timestamp step {}",
            got.len(),
            if in_order { "in order" } else { "OUT OF ORDER" },
            largest.map_or("none".into(), |(step, allowed, ..)| format!(
                "{step:.3} ms ({allowed:.3} ms allowed)"
            )),
        );
        if let Some((step, allowed, a, b)) = over {
            summary += &format!(
                "; packets {a} and {b} TOO FAR APART: {step:.3} ms off, {allowed:.3} ms allowed"
            );
        }
        if got.len() as u64 == PACKETS && damaged == 0 && in_order && over.is_none() {
            Ok(summary)
        } else {
            Err(format!("audio round trip through OBS: {summary}"))
        }
    }
}

/// The drift ramp is strictly positive. Count only silence between two
/// audible levels, excluding the wait for startup and the final drain.
/// A missing mix window can be silent even when later markers play on time.
#[cfg(any(target_os = "macos", test))]
pub fn longest_silence_ns(changes: &[(u64, f32)], settled: u64) -> u64 {
    changes
        .array_windows()
        .filter(|[(_, before), (start, level), (_, after)]| {
            *before > 0.0 && *level == 0.0 && *after > 0.0 && *start >= settled
        })
        .map(|[_, (start, _), (end, _)]| end.saturating_sub(*start))
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Packet `n` as the listener hears it.
    fn hear(listener: &Listener, n: u64, timestamp_ns: u64, arrived_ns: u64) {
        let data: Vec<u8> = packet(n)
            .iter()
            .flatten()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let audio = AudioFrame {
            timestamp_ns,
            sample_rate: RATE,
            channels: CHANNELS as u16,
            frames: FRAMES,
            data: &data,
        };
        listener.heard(&audio, arrived_ns);
    }

    /// Every packet sent on time and back 2 ms later, except that from
    /// packet 50 on nothing comes back for `stall_ms`, and then what was
    /// held comes at once; `skew_ns(n)` is added to packet `n`'s timestamp.
    fn run(stall_ms: u64, skew_ns: impl Fn(u64) -> i64) -> Result<String, String> {
        let listener = Listener::default();
        let base = 1_000_000_000;
        let pushed: Vec<u64> = (0..PACKETS).map(|n| base + offset_ns(n)).collect();
        let resumed = pushed[50] + stall_ms * 1_000_000;
        for n in 0..PACKETS {
            let mut arrived = pushed[n as usize] + 2_000_000;
            if n >= 50 {
                arrived = arrived.max(resumed);
            }
            let timestamp = (5_000_000_000 + offset_ns(n)) as i64 + skew_ns(n);
            hear(&listener, n, timestamp as u64, arrived);
        }
        listener.verdict(&pushed)
    }

    #[test]
    fn drift_detects_silent_windows_even_when_the_ramp_resumes_on_time() {
        let changes = [
            (0, 0.0),
            (1, 0.01),
            (2, 0.0),
            (100, 0.02),
            (101, 0.0),
            (122, 0.03),
            (123, 0.0),
            (125, 0.04),
            (126, 0.0),
        ];
        assert_eq!(longest_silence_ns(&changes, 100), 21);
        assert_eq!(longest_silence_ns(&changes, 123), 2);
        assert_eq!(longest_silence_ns(&changes, 124), 0);
        assert_eq!(longest_silence_ns(&changes[..2], 0), 0);
    }

    #[test]
    fn on_time_and_evenly_spaced_passes() {
        run(0, |_| 0).unwrap();
    }

    #[test]
    fn a_step_the_clock_estimates_can_make_in_a_stall_passes() {
        // Packet 49 pushed 181 ms before 50 came back: the estimates may
        // move 0.04 × 181 ms = 7.3 ms.
        run(160, |n| if n >= 50 { 3_300_000 } else { 0 }).unwrap();
    }

    #[test]
    fn the_same_step_without_a_stall_fails() {
        let e = run(0, |n| if n >= 50 { 3_300_000 } else { 0 }).unwrap_err();
        assert!(e.contains("packets 49 and 50 TOO FAR APART"), "{e}");
    }

    #[test]
    fn a_packet_length_off_fails_even_beside_a_stall() {
        let packet = offset_ns(1) as i64;
        let e = run(160, |n| if n >= 50 { packet } else { 0 }).unwrap_err();
        assert!(e.contains("TOO FAR APART"), "{e}");
    }

    #[test]
    fn a_wrong_rate_fails() {
        // Spaced as at 44.1 kHz: each packet 1.9 ms further on.
        let e = run(0, |n| n as i64 * 1_890_000).unwrap_err();
        assert!(e.contains("TOO FAR APART"), "{e}");
    }

    #[test]
    fn a_missing_or_reordered_packet_fails() {
        let listener = Listener::default();
        let pushed: Vec<u64> = (0..PACKETS).map(offset_ns).collect();
        for n in (0..PACKETS).filter(|&n| n != 7) {
            hear(&listener, n, offset_ns(n), offset_ns(n) + 1_000_000);
        }
        assert!(listener.verdict(&pushed).unwrap_err().contains("93 of 94"));

        let listener = Listener::default();
        for n in [0, 2, 1].into_iter().chain(3..PACKETS) {
            hear(&listener, n, offset_ns(n), offset_ns(n) + 1_000_000);
        }
        assert!(
            listener
                .verdict(&pushed)
                .unwrap_err()
                .contains("OUT OF ORDER")
        );
    }
}

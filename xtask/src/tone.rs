//! Audio for the smoke test's round trip through OBS: a Teleport sender in
//! this process sends known packets to a Teleport RS source, OBS hands them
//! to a Teleport RS (Audio) filter on that source, and a receiver here
//! checks what the filter sends back. That covers the plugin's audio glue
//! on both sides: OBS's output-audio call and its audio filter callback.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use engine::media::FrameRef;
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

/// Pushes [`PACKETS`] packets on `track` (OBS mix index) in real time.
pub fn send(sender: &Sender, track: u8) {
    let start = Instant::now();
    let t0 = engine::clock::now();
    for n in 0..PACKETS {
        let due = start + Duration::from_nanos(offset_ns(n));
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let planes = packet(n);
        let planes: Vec<&[f32]> = planes.iter().map(Vec::as_slice).collect();
        sender.push_audio(track, &planes, FRAMES, RATE, t0 + offset_ns(n));
    }
}

/// One received packet: its index if readable, whether every sample and
/// its shape match, and its timestamp.
struct Got {
    n: Option<u64>,
    exact: bool,
    timestamp_ns: u64,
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
        });
        self.changed.notify_all();
    }

    fn clear(&self) {}

    fn status(&self, status: &Status) {
        self.state.lock().unwrap().1 = Some(status.clone());
        self.changed.notify_all();
    }
}

impl Listener {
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
    /// with timestamps spaced as sent.
    pub fn verdict(&self) -> Result<String, String> {
        let state = self.state.lock().unwrap();
        let got = &state.0;
        let damaged = got.iter().filter(|g| !g.exact).count();
        let order: Vec<u64> = got.iter().filter_map(|g| g.n).collect();
        let in_order = order.windows(2).all(|w| w[1] == w[0] + 1);
        let mut max_step_ms: f64 = 0.0;
        for pair in got.windows(2) {
            if let (Some(a), Some(b)) = (pair[0].n, pair[1].n) {
                let spacing = (offset_ns(b) - offset_ns(a)) as f64;
                let step = pair[1].timestamp_ns as f64 - pair[0].timestamp_ns as f64 - spacing;
                max_step_ms = max_step_ms.max(step.abs() / 1e6);
            }
        }
        let summary = format!(
            "{} of {PACKETS} packets back, {damaged} changed, {}, largest timestamp step {max_step_ms:.3} ms",
            got.len(),
            if in_order { "in order" } else { "OUT OF ORDER" },
        );
        if got.len() as u64 == PACKETS && damaged == 0 && in_order && max_step_ms < 1.0 {
            Ok(summary)
        } else {
            Err(format!("audio round trip through OBS: {summary}"))
        }
    }
}

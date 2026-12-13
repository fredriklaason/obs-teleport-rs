//! The audio every scenario sends: what OBS's mixer produces (48 kHz
//! stereo, 1024 samples a packet, on exact timestamps), pushed from its own
//! thread as OBS's audio thread does. Packet `n` is a continuous 440/660 Hz
//! tone whose first left sample is `n`, so the receiver can name each
//! packet and check it sample for sample.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use engine::{AudioFrame, Sender};

pub const RATE: u32 = 48_000;
pub const FRAMES: u32 = 1024;
const CHANNELS: usize = 2;
const TONES_HZ: [f64; CHANNELS] = [440.0, 660.0];

/// Packet `n`'s start, in nanoseconds after packet 0's. Exact per packet,
/// so 21.33 ms periods do not accumulate rounding.
pub fn offset_ns(n: u64) -> u64 {
    (u128::from(n) * u128::from(FRAMES) * 1_000_000_000 / u128::from(RATE)) as u64
}

/// Packet `n`'s samples, one plane per channel.
fn packet(n: u64) -> [Vec<f32>; CHANNELS] {
    std::array::from_fn(|channel| {
        let first = n * u64::from(FRAMES);
        let mut plane: Vec<f32> = (0..u64::from(FRAMES))
            .map(|i| {
                let t = (first + i) as f64 / f64::from(RATE);
                (0.25 * (std::f64::consts::TAU * TONES_HZ[channel] * t).sin()) as f32
            })
            .collect();
        if channel == 0 {
            plane[0] = n as f32;
        }
        plane
    })
}

/// Pushes packets on track 0 until `stop`, packet `n` at `start` +
/// [`offset_ns`]`(n)` with capture time `t0` + the same. Returns when each
/// was pushed, on the engine clock: macOS wakes a sleeping thread up to
/// 5 ms late, and that delay is the harness's, not the engine's.
pub fn send(sender: &Sender, start: Instant, t0: u64, stop: &AtomicBool) -> Vec<u64> {
    let mut pushed = Vec::new();
    loop {
        let n = pushed.len() as u64;
        let due = start + Duration::from_nanos(offset_ns(n));
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        if stop.load(Ordering::Acquire) {
            return pushed;
        }
        pushed.push(engine::clock::now());
        push(sender, n, t0 + offset_ns(n));
    }
}

/// Pushes packet `n` on track 0 with capture time `timestamp_ns`.
pub fn push(sender: &Sender, n: u64, timestamp_ns: u64) {
    let planes = packet(n);
    let planes: Vec<&[f32]> = planes.iter().map(Vec::as_slice).collect();
    sender.push_audio(0, &planes, FRAMES, RATE, timestamp_ns);
}

/// What a received packet holds.
#[derive(Debug, PartialEq)]
pub enum Received {
    /// Packet `n`, sample for sample.
    Intact(u64),
    /// Packet `n` by its first sample, with other samples or its shape
    /// changed.
    Damaged(u64),
    /// No packet index in it.
    Unreadable,
}

pub fn read(audio: &AudioFrame<'_>) -> Received {
    let samples: Vec<f32> = audio
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    let Some(&first) = samples.first() else {
        return Received::Unreadable;
    };
    if !(first >= 0.0 && first.fract() == 0.0 && first < 16_777_216.0) {
        return Received::Unreadable;
    }
    let n = first as u64;
    let expected = packet(n);
    let intact = audio.data.len() == CHANNELS * FRAMES as usize * 4
        && audio.sample_rate == RATE
        && usize::from(audio.channels) == CHANNELS
        && audio.frames == FRAMES
        && samples
            .as_chunks::<{ FRAMES as usize }>()
            .0
            .iter()
            .zip(&expected)
            .all(|(got, want)| {
                got.iter()
                    .map(|s| s.to_bits())
                    .eq(want.iter().map(|s| s.to_bits()))
            });
    if intact {
        Received::Intact(n)
    } else {
        Received::Damaged(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(data: &[u8]) -> AudioFrame<'_> {
        AudioFrame {
            timestamp_ns: 0,
            sample_rate: RATE,
            channels: CHANNELS as u16,
            frames: FRAMES,
            data,
        }
    }

    fn bytes(planes: &[Vec<f32>]) -> Vec<u8> {
        planes
            .iter()
            .flatten()
            .flat_map(|s| s.to_le_bytes())
            .collect()
    }

    #[test]
    fn a_packet_reads_back_as_itself_and_any_changed_sample_as_damaged() {
        let mut planes = packet(1234);
        assert_eq!(read(&frame(&bytes(&planes))), Received::Intact(1234));
        planes[1][500] += 1e-6;
        assert_eq!(read(&frame(&bytes(&planes))), Received::Damaged(1234));
        assert_eq!(read(&frame(&[])), Received::Unreadable);
    }

    #[test]
    fn short_or_overlong_planes_are_not_sample_exact() {
        let mut data = bytes(&packet(7));
        data.push(0);
        assert_eq!(read(&frame(&data)), Received::Damaged(7));
        data.truncate(FRAMES as usize * 4);
        assert_eq!(read(&frame(&data)), Received::Damaged(7));
    }

    #[test]
    fn packet_starts_do_not_drift() {
        // 48 000 / 1024 packets a second: after 375 packets exactly 8 s.
        assert_eq!(offset_ns(375), 8_000_000_000);
    }
}

//! Leave room for sound on a connection that takes JPEG strips. Once a
//! megabyte of video is in TCP, even the first packet in our queue waits
//! nearly 9 ms behind it on gigabit. Feed the socket a little ahead of
//! the link instead. Each writer has its own clock and rate estimate.

use super::{Item, Kind, Queue};
use std::time::Duration;

const MS: u64 = 1_000_000;

#[derive(Default)]
pub(super) struct Pacer {
    kbps: u64,
    /// When the bytes handed to TCP would finish on a slightly faster link.
    through: u64,
    /// Absolute limit on pacing this frame, even given a bad report.
    until: u64,
    late: u8,
}

impl Pacer {
    pub(super) fn sending(&mut self, now: u64, batch: &[Item], queue: &Queue) {
        for item in batch {
            let Some((index, last)) = item.part else {
                continue;
            };
            if last {
                self.kbps = 0;
                continue;
            }
            if index == 0 {
                self.kbps = u64::from(queue.link_kbps(now).unwrap_or(0));
                self.through = now;
                self.until = now + 16 * MS;
            }
            if self.kbps != 0 {
                // Allow 8% above the estimate so the receiver can measure
                // a faster link. Keep the original schedule after a late
                // wake instead of adding the lateness to every later part.
                self.through += item.bytes.len() as u64 * 8_000_000 * 100 / (self.kbps * 108);
            }
        }
    }

    pub(super) fn delay(&self, now: u64, queue: &Queue) -> Option<Duration> {
        if self.kbps == 0 || self.late >= 2 || now >= self.until {
            return None;
        }
        // Never delay a first part, control or sound, or spend time
        // pacing a frame once the next one is waiting.
        if !queue.items.front()?.continues()
            || (queue.items.len() > queue.continuations
                && queue
                    .items
                    .iter()
                    .rev()
                    .any(|i| i.kind == Kind::Video && !i.continues()))
        {
            return None;
        }
        // At a millisecond ahead, let about half that head start drain.
        // The extra half millisecond groups writes on high-rate links.
        let ahead = self.through.saturating_sub(now);
        if ahead < MS {
            return None;
        }
        let wait = (ahead - MS / 2).min(MS).min(self.until - now);
        Some(Duration::from_nanos(wait))
    }

    pub(super) fn woke(&mut self, elapsed_ns: u64, wait: Duration) {
        // Coarse timers can turn short waits into missed frames. Release
        // this frame immediately and stop pacing the connection if the
        // next timed wait is also late. An isolated stall can recover.
        if elapsed_ns > wait.as_nanos() as u64 + 3 * MS / 2 {
            self.kbps = 0;
            self.late += 1;
        } else {
            self.late = 0;
        }
    }
}

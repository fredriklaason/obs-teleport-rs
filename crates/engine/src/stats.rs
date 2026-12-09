//! Receiver statistics (docs/DESIGN.md §7): latency and its parts per frame, rates
//! over the last second, percentiles over the last minute.

use std::collections::VecDeque;

const SECOND: u64 = 1_000_000_000;
const MINUTE: u64 = 60 * SECOND;

/// A snapshot for the source's properties and the minute log.
#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    /// Capture on the sender to hand-off to OBS on the receiver, over the
    /// last minute.
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
    /// Median of capture to arrival: sender queue, encode and network.
    pub transit_ms: f64,
    /// Median of arrival to hand-off: receive queue, decode and ordering.
    pub receive_ms: f64,
    /// Median JPEG decode time.
    pub decode_ms: f64,
    /// The sender's mean encode time, if it reported one.
    pub encode_ms: Option<f64>,
    /// The sender's queue for this receiver, if it reported one.
    pub sender_queue_ms: Option<u32>,
    /// Fastest clock-sync round trip.
    pub rtt_ms: Option<f64>,
    pub fps_in: f64,
    pub fps_out: f64,
    pub mbit_per_s: f64,
    /// Frames lost on the receiver plus frames the sender dropped for it.
    pub dropped_frames: u64,
}

impl Stats {
    /// One line for the log and the properties status.
    pub fn summary(&self) -> String {
        let mut line = format!(
            "latency {:.1} ms (p95 {:.1}): transit {:.1}, receive {:.1} (decode {:.1})",
            self.latency_p50_ms,
            self.latency_p95_ms,
            self.transit_ms,
            self.receive_ms,
            self.decode_ms
        );
        if let Some(encode) = self.encode_ms {
            line += &format!(", sender encode {encode:.1}");
        }
        if let Some(rtt) = self.rtt_ms {
            line += &format!(", RTT {rtt:.2}");
        }
        line += &format!(
            " · {:.0} fps in, {:.0} out · {:.0} Mbit/s · {} dropped",
            self.fps_in, self.fps_out, self.mbit_per_s, self.dropped_frames
        );
        line
    }
}

struct Presented {
    at: u64,
    latency: u64,
    transit: u64,
    receive: u64,
    decode: u64,
}

/// Totals since the connection started, for the summary at disconnect.
#[derive(Default)]
struct Session {
    started: Option<u64>,
    received: u64,
    bytes: u64,
    shown: u64,
    worst_p95_ms: f64,
}

#[derive(Default)]
pub(crate) struct Recorder {
    presented: VecDeque<Presented>,
    arrivals: VecDeque<(u64, usize)>,
    dropped: u64,
    session: Session,
    pub(crate) sender: Option<proto::SenderStats>,
    pub(crate) rtt_ns: Option<u64>,
}

impl Recorder {
    pub(crate) fn arrived(&mut self, now: u64, bytes: usize) {
        self.session.started.get_or_insert(now);
        self.session.received += 1;
        self.session.bytes += bytes as u64;
        self.arrivals.push_back((now, bytes));
        while self
            .arrivals
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > SECOND)
        {
            self.arrivals.pop_front();
        }
    }

    pub(crate) fn dropped(&mut self) {
        self.dropped += 1;
    }

    /// One frame handed to OBS at `now`. Times are on the local clock;
    /// `capture` is the sender's capture time mapped onto it.
    pub(crate) fn presented(&mut self, now: u64, capture: u64, arrived: u64, decode_ns: u64) {
        self.session.shown += 1;
        self.presented.push_back(Presented {
            at: now,
            latency: now.saturating_sub(capture),
            transit: arrived.saturating_sub(capture),
            receive: now.saturating_sub(arrived),
            decode: decode_ns,
        });
        while self
            .presented
            .front()
            .is_some_and(|p| now.saturating_sub(p.at) > MINUTE)
        {
            self.presented.pop_front();
        }
    }

    /// Starts over for a new connection.
    pub(crate) fn reset(&mut self) {
        *self = Recorder::default();
    }

    /// The minute log's snapshot; its p95 counts toward the session's worst.
    pub(crate) fn minute(&mut self, now: u64) -> Option<Stats> {
        let stats = self.snapshot(now)?;
        self.session.worst_p95_ms = self.session.worst_p95_ms.max(stats.latency_p95_ms);
        Some(stats)
    }

    /// One line for the log when the connection ends, or `None` if no
    /// frame arrived.
    pub(crate) fn session_summary(&self, now: u64) -> Option<String> {
        let session = &self.session;
        let started = session.started?;
        let worst = self.snapshot(now).map_or(session.worst_p95_ms, |s| {
            s.latency_p95_ms.max(session.worst_p95_ms)
        });
        let seconds = now.saturating_sub(started) as f64 / 1e9;
        let dropped = self.dropped + self.sender.map_or(0, |s| s.dropped_frames);
        Some(format!(
            "session {}: {} frames shown of {} received, {dropped} dropped, worst minute p95 {worst:.1} ms, {:.0} Mbit/s average",
            crate::util::duration(now.saturating_sub(started)),
            session.shown,
            session.received,
            session.bytes as f64 * 8.0 / 1e6 / seconds.max(1.0),
        ))
    }

    pub(crate) fn snapshot(&self, now: u64) -> Option<Stats> {
        if self.presented.is_empty() {
            return None;
        }
        let ms = |ns: u64| ns as f64 / 1e6;
        let median = |f: fn(&Presented) -> u64| ms(percentile(self.presented.iter().map(f), 50));
        let recent = |at: u64| now.saturating_sub(at) <= SECOND;
        let bytes: usize = self
            .arrivals
            .iter()
            .filter(|(at, _)| recent(*at))
            .map(|(_, b)| b)
            .sum();
        Some(Stats {
            latency_p50_ms: median(|p| p.latency),
            latency_p95_ms: ms(percentile(self.presented.iter().map(|p| p.latency), 95)),
            transit_ms: median(|p| p.transit),
            receive_ms: median(|p| p.receive),
            decode_ms: median(|p| p.decode),
            encode_ms: self.sender.map(|s| f64::from(s.encode_us) / 1e3),
            sender_queue_ms: self.sender.map(|s| s.queued_ms),
            rtt_ms: self.rtt_ns.map(ms),
            fps_in: self.arrivals.iter().filter(|(at, _)| recent(*at)).count() as f64,
            fps_out: self.presented.iter().filter(|p| recent(p.at)).count() as f64,
            mbit_per_s: bytes as f64 * 8.0 / 1e6,
            dropped_frames: self.dropped + self.sender.map_or(0, |s| s.dropped_frames),
        })
    }
}

fn percentile(values: impl Iterator<Item = u64>, pct: usize) -> u64 {
    let mut values: Vec<u64> = values.collect();
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    values[(values.len() - 1) * pct / 100]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_summary_totals_the_whole_connection() {
        let mut recorder = Recorder::default();
        assert_eq!(recorder.session_summary(0), None);
        // Two minutes at 60 fps of 100 kB frames, 2 ms latency, one lost.
        let frame = SECOND / 60;
        for i in 0..7_200 {
            let now = i * frame;
            recorder.arrived(now, 100_000);
            if i == 10 {
                recorder.dropped();
            } else {
                recorder.presented(now + 2_000_000, now, now + 1_000_000, 500_000);
            }
        }
        assert_eq!(
            recorder.session_summary(2 * MINUTE).as_deref(),
            Some(
                "session 2m00s: 7199 frames shown of 7200 received, 1 dropped, worst minute p95 2.0 ms, 48 Mbit/s average"
            )
        );
    }
}

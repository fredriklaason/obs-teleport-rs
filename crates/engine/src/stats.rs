//! Receiver statistics (docs/DESIGN.md §7): latency and its parts per frame, rates
//! over the last second, percentiles over the last minute.

use std::collections::VecDeque;

use proto::clock::SETTLING_SLEW_PER_SECOND;

use crate::tcpinfo::{TcpInfo, TcpLog};

const SECOND: u64 = 1_000_000_000;
const MINUTE: u64 = 60 * SECOND;

/// A snapshot for the source's properties and the minute log.
#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    /// Capture to the receiver sink, before pacing or OBS, over the
    /// last minute.
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
    /// Median of capture to arrival: sender queue, encode and network.
    pub transit_ms: f64,
    /// Median of arrival to the sink: receive queue, decode and ordering.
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
    /// Decoded frames handed to the sink per second, before pacing.
    pub fps_out: f64,
    pub received_frames: u64,
    pub decoded_frames: u64,
    pub mbit_per_s: f64,
    /// Frames lost on the receiver plus frames the sender dropped for it.
    pub dropped_frames: u64,
    /// Those dropped in the last minute, but for frames that waited while
    /// this receiver connected; and the frames decoded in it.
    pub dropped_last_minute: u64,
    pub decoded_last_minute: u64,
    /// Audio packets received on the selected track, and how many did
    /// not follow on from the one before (see `AUDIO_GAP_NS`).
    pub audio_packets: u64,
    pub audio_gaps: u64,
    /// Persistent OBS audio buffering reported by the sender, in milliseconds,
    /// when elevated (>= 20 ms).
    pub sender_audio_buffering_ms: Option<u32>,
}

/// An audio packet that starts more than this before or after the end of
/// the previous one, by the sender's clock, is a gap: audio was lost or
/// re-timed upstream, and OBS will fill or cut it.
const AUDIO_GAP_NS: u64 = 2_000_000;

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
            " · {:.0} fps in, {:.0} decoded · {:.0} Mbit/s · {} dropped",
            self.fps_in, self.fps_out, self.mbit_per_s, self.dropped_frames
        );
        line += &if self.audio_packets == 0 {
            " · no audio".to_string()
        } else {
            format!(" · audio {} packet gaps", self.audio_gaps)
        };
        if let Some(ms) = self.sender_audio_buffering_ms {
            line += &format!(" · sender audio buffer {ms} ms");
        }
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
    audio_packets: u64,
    audio_gaps: u64,
    longest_audio_gap_ns: u64,
    /// Where the next audio packet should start, by the sender's clock.
    audio_next_ns: Option<u64>,
}

/// How long link-capacity samples count toward the estimate.
const CAPACITY_WINDOW_NS: u64 = 3 * SECOND;

/// A frame whose parts after the first carry fewer bytes than this says
/// little about the link: its spread is mostly timer and scheduling noise.
const MIN_TRAIN_BYTES: usize = 32 * 1024;

/// What the next [`proto::ReceiverReport`] says, gathered between reports.
#[derive(Default)]
struct Period {
    /// Capture to arrival of each frame since the last report: of its first
    /// part when it comes in parts, else of the whole frame.
    transits: Vec<u64>,
    /// Frames dropped for being behind since the last report, but for
    /// those that waited while this receiver connected (see
    /// [`Recorder::dropped_behind`]).
    behind: u32,
    /// When this connection's first period began: its media has been read
    /// since.
    reading_since: Option<u64>,
    /// Lowest median transit of a period in this connection that began
    /// once the clock had settled.
    floor_ns: Option<u64>,
    /// When this period began: the last report.
    began: Option<u64>,
    /// The round trip of this connection's first clock exchange, and from
    /// when transits no longer carry its error (see [`Recorder::exchange`]).
    first_rtt_ns: Option<u64>,
    settled_at: Option<u64>,
    /// The latest clock exchange's round trip, and the fastest.
    rtt_ns: Option<u64>,
    rtt_min_ns: Option<u64>,
    /// Link capacity from frames that arrived in parts: (when, bit/s).
    capacity: VecDeque<(u64, u64)>,
}

/// Transit times kept per report period: minutes of frames at 60 fps.
const MAX_TRANSITS: usize = 10_000;

#[derive(Default)]
pub(crate) struct Recorder {
    presented: VecDeque<Presented>,
    arrivals: VecDeque<(u64, usize)>,
    dropped: u64,
    /// Drops of the last minute: (when noticed, how many).
    drops: VecDeque<(u64, u64)>,
    session: Session,
    period: Period,
    pub(crate) sender: Option<proto::SenderStats>,
    pub(crate) sender_audio: Option<proto::AudioTiming>,
    pub(crate) rtt_ns: Option<u64>,
    /// The OS's TCP counters as of the last minute line.
    tcp: TcpLog,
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

    /// One audio packet of the selected track received at `now`;
    /// `timestamp_ns` is its capture time on the sender's clock.
    pub(crate) fn audio(&mut self, now: u64, timestamp_ns: u64, frames: u32, sample_rate: u32) {
        let session = &mut self.session;
        session.started.get_or_insert(now);
        session.audio_packets += 1;
        if let Some(next) = session.audio_next_ns
            && timestamp_ns.abs_diff(next) > AUDIO_GAP_NS
        {
            session.audio_gaps += 1;
            session.longest_audio_gap_ns = session
                .longest_audio_gap_ns
                .max(timestamp_ns.saturating_sub(next));
        }
        let duration = u64::from(frames) * 1_000_000_000 / u64::from(sample_rate.max(1));
        session.audio_next_ns = Some(timestamp_ns + duration);
    }

    pub(crate) fn dropped(&mut self, now: u64) {
        self.dropped += 1;
        self.note_drops(now, 1);
    }

    /// The sender's latest counters for this connection.
    pub(crate) fn sender_stats(&mut self, now: u64, stats: proto::SenderStats) {
        let before = self.sender.map_or(0, |s| s.dropped_frames);
        self.note_drops(now, stats.dropped_frames.saturating_sub(before));
        self.sender = Some(stats);
    }

    fn note_drops(&mut self, now: u64, count: u64) {
        if count == 0 {
            return;
        }
        self.drops.push_back((now, count));
        while self
            .drops
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > MINUTE)
        {
            self.drops.pop_front();
        }
    }

    /// A frame dropped because this receiver is behind, captured at
    /// `capture` on the local clock (`None` before the sender's clock is
    /// placed).
    ///
    /// One captured before this connection's media was read waited while
    /// the receiver connected. A sender sends video from the handshake on,
    /// and a connection that takes over from a silent one (docs/DESIGN.md
    /// §5) is read only once the old session has ended, tens of
    /// milliseconds later: its first frame can be late already, and is
    /// dropped for the next. That is the change-over and not the link, so
    /// the frame counts as dropped but in no report: a sender that lowers
    /// its quality when frames are dropped would lower it at such a move.
    pub(crate) fn dropped_behind(&mut self, now: u64, capture: Option<u64>) {
        self.dropped += 1;
        let waited = capture
            .zip(self.period.reading_since)
            .is_some_and(|(capture, since)| capture < since);
        if !waited {
            self.period.behind = self.period.behind.saturating_add(1);
            self.note_drops(now, 1);
        }
    }

    /// A frame captured at `capture` (the sender's capture time mapped onto
    /// the local clock) arrived at `arrived`: whole, or its first part.
    pub(crate) fn transit(&mut self, arrived: u64, capture: u64) {
        // Emptied by each report; a sender that takes none would grow it
        // for the whole connection.
        if self.period.transits.len() < MAX_TRANSITS {
            self.period.transits.push(arrived.saturating_sub(capture));
        }
    }

    /// A frame in parts arrived: `bytes` in the parts after its first,
    /// which arrived `spread_ns` after the first. The bottleneck spaces
    /// parts out at the link's rate (packet-train dispersion). A slower
    /// encoder or a paced writer can also limit this reading. The writer
    /// sends a little faster than the estimate so it can rise again.
    pub(crate) fn train(&mut self, now: u64, bytes: usize, spread_ns: u64) {
        if bytes < MIN_TRAIN_BYTES || spread_ns == 0 {
            return;
        }
        let bits_per_s = (bytes as u128 * 8 * u128::from(SECOND) / u128::from(spread_ns)) as u64;
        let capacity = &mut self.period.capacity;
        capacity.push_back((now, bits_per_s));
        while capacity
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > CAPACITY_WINDOW_NS)
        {
            capacity.pop_front();
        }
    }

    /// The round trip of one clock exchange, which arrived at `now`.
    ///
    /// Until the second exchange the first alone places the sender's clock,
    /// wrong by up to half its round trip: a Pong read 10 ms late maps
    /// captures 5 ms late, and transits read that much too short, or 0.
    /// From the second exchange the offset moves to the better estimate at
    /// [`SETTLING_SLEW_PER_SECOND`]. A better one is at most the first
    /// round trip away, so that far on from the second exchange the clock
    /// has settled. A period begun earlier does not set the floor:
    /// the floor never rises, so one such period would understate it for
    /// the whole connection, and every later report would read as queueing.
    ///
    /// Receivers of one sender share an estimate, so beside another
    /// receiver the clock is usually placed already, and this waits longer
    /// than it must.
    pub(crate) fn exchange(&mut self, now: u64, rtt_ns: u64) {
        let period = &mut self.period;
        period.rtt_ns = Some(rtt_ns);
        period.rtt_min_ns = Some(period.rtt_min_ns.map_or(rtt_ns, |min| min.min(rtt_ns)));
        match period.first_rtt_ns {
            None => period.first_rtt_ns = Some(rtt_ns),
            Some(first) if period.settled_at.is_none() => {
                let settling = (first as f64 / SETTLING_SLEW_PER_SECOND) as u64;
                period.settled_at = Some(now.saturating_add(settling));
            }
            Some(_) => {}
        }
    }

    /// The report for the period since the last one, which starts a new
    /// period.
    pub(crate) fn report(&mut self, now: u64) -> proto::ReceiverReport {
        let period = &mut self.period;
        let us = |ns: u64| u32::try_from(ns / 1_000).unwrap_or(u32::MAX);
        let frames = period.transits.len();
        let settled = period
            .began
            .zip(period.settled_at)
            .is_some_and(|(began, settled_at)| began >= settled_at);
        let (p50, p90) = if frames == 0 {
            (0, 0)
        } else {
            let p50 = percentile(period.transits.iter().copied(), 50);
            if settled {
                period.floor_ns = Some(period.floor_ns.map_or(p50, |floor| floor.min(p50)));
            }
            (p50, percentile(period.transits.iter().copied(), 90))
        };
        let capacity = &mut period.capacity;
        while capacity
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > CAPACITY_WINDOW_NS)
        {
            capacity.pop_front();
        }
        let capacity_kbps = if capacity.is_empty() {
            0
        } else {
            u32::try_from(percentile(capacity.iter().map(|(_, bps)| *bps), 80) / 1_000)
                .unwrap_or(u32::MAX)
        };
        let report = proto::ReceiverReport {
            frames: u32::try_from(frames).unwrap_or(u32::MAX),
            transit_p50_us: us(p50),
            transit_p90_us: us(p90),
            // With no floor yet, the period's own median: no queueing.
            transit_floor_us: us(period.floor_ns.unwrap_or(p50)),
            rtt_us: period.rtt_ns.map_or(0, us),
            rtt_min_us: period.rtt_min_ns.map_or(0, us),
            dropped: period.behind,
            capacity_kbps,
        };
        period.transits.clear();
        period.behind = 0;
        period.began = Some(now);
        period.reading_since.get_or_insert(now);
        report
    }

    /// One decoded frame reaching the sink at `now`. Times are on the local clock;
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

    /// The minute log's line, or `None` if no frame was shown; its p95
    /// counts toward the session's worst. `tcp` is a fresh reading of the
    /// connection's socket: the line gives its round trip and anything this
    /// side resent since the last line.
    pub(crate) fn minute(&mut self, now: u64, tcp: Option<TcpInfo>) -> Option<String> {
        let stats = self.snapshot(now)?;
        self.session.worst_p95_ms = self.session.worst_p95_ms.max(stats.latency_p95_ms);
        let mut line = stats.summary();
        if let Some(tcp) = self.tcp.minute(tcp).and_then(|t| t.receiver_text()) {
            line += &format!(" · {tcp}");
        }
        Some(line)
    }

    /// One line for the log when the connection ends, or `None` if no
    /// frame arrived. `tcp` is a last reading of the connection's socket.
    pub(crate) fn session_summary(&self, now: u64, tcp: Option<TcpInfo>) -> Option<String> {
        let session = &self.session;
        let started = session.started?;
        let worst = self.snapshot(now).map_or(session.worst_p95_ms, |s| {
            s.latency_p95_ms.max(session.worst_p95_ms)
        });
        let seconds = now.saturating_sub(started) as f64 / 1e9;
        let dropped = self.dropped + self.sender.map_or(0, |s| s.dropped_frames);
        let audio = if session.audio_packets == 0 {
            "no audio".to_string()
        } else {
            format!(
                "audio {} packets, {} packet gaps (longest {:.0} ms)",
                session.audio_packets,
                session.audio_gaps,
                session.longest_audio_gap_ns as f64 / 1e6
            )
        };
        let tcp = self
            .tcp
            .total(tcp)
            .and_then(|t| t.receiver_text())
            .map_or(String::new(), |tcp| format!(", {tcp}"));
        Some(format!(
            "session {}: {} frames decoded of {} received, {dropped} dropped, worst minute p95 {worst:.1} ms, {:.0} Mbit/s average, {audio}{tcp}",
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
            received_frames: self.session.received,
            decoded_frames: self.session.shown,
            fps_out: self.presented.iter().filter(|p| recent(p.at)).count() as f64,
            mbit_per_s: bytes as f64 * 8.0 / 1e6,
            dropped_frames: self.dropped + self.sender.map_or(0, |s| s.dropped_frames),
            dropped_last_minute: self
                .drops
                .iter()
                .filter(|(at, _)| now.saturating_sub(*at) <= MINUTE)
                // The sender's counter is the peer's word: never overflow.
                .fold(0, |sum: u64, (_, count)| sum.saturating_add(*count)),
            decoded_last_minute: self
                .presented
                .iter()
                .filter(|p| now.saturating_sub(p.at) <= MINUTE)
                .count() as u64,
            audio_packets: self.session.audio_packets,
            audio_gaps: self.session.audio_gaps,
            sender_audio_buffering_ms: self
                .sender_audio
                .filter(|t| t.buffering_us >= 20_000)
                .map(|t| t.buffering_us / 1_000),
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
        assert_eq!(recorder.session_summary(0, None), None);
        // Two minutes at 60 fps of 100 kB frames, 2 ms latency, one lost.
        let frame = SECOND / 60;
        for i in 0..7_200 {
            let now = i * frame;
            recorder.arrived(now, 100_000);
            if i == 10 {
                recorder.dropped(now);
            } else {
                recorder.presented(now + 2_000_000, now, now + 1_000_000, 500_000);
            }
        }
        // The OS's TCP counters could not be read.
        assert_eq!(
            recorder.session_summary(2 * MINUTE, None).as_deref(),
            Some(
                "session 2m00s: 7199 frames decoded of 7200 received, 1 dropped, worst minute p95 2.0 ms, 48 Mbit/s average, no audio"
            )
        );
        let tcp = TcpInfo {
            resent: Some(0),
            resent_bytes: None,
            timeouts: Some(0),
            srtt_us: Some(420),
        };
        assert_eq!(
            recorder.session_summary(2 * MINUTE, Some(tcp)).as_deref(),
            Some(
                "session 2m00s: 7199 frames decoded of 7200 received, 1 dropped, worst minute p95 2.0 ms, 48 Mbit/s average, no audio, TCP srtt 0.42 ms"
            )
        );
    }

    #[test]
    fn the_minute_line_adds_the_round_trip_and_what_the_receiver_resent() {
        let mut recorder = Recorder::default();
        let tcp = |resent, srtt_us| TcpInfo {
            resent: Some(resent),
            resent_bytes: None,
            timeouts: None,
            srtt_us: Some(srtt_us),
        };
        // No frame shown: no line, and the reading is not used up.
        assert_eq!(recorder.minute(SECOND, Some(tcp(1, 400))), None);
        let frame = SECOND / 60;
        for i in 0..60 {
            let now = i * frame;
            recorder.arrived(now, 100_000);
            recorder.presented(now + 2_000_000, now, now + 1_000_000, 500_000);
        }
        let first = recorder.minute(SECOND, Some(tcp(2, 400))).unwrap();
        assert!(
            first.ends_with(" · no audio · TCP srtt 0.40 ms, receiver resent 2"),
            "{first}"
        );
        // Nothing resent since: only the round trip.
        let second = recorder.minute(SECOND, Some(tcp(2, 1_500))).unwrap();
        assert!(
            second.ends_with(" · no audio · TCP srtt 1.50 ms"),
            "{second}"
        );
        // A failed reading leaves TCP out.
        let third = recorder.minute(SECOND, None).unwrap();
        assert!(third.ends_with(" · no audio"), "{third}");
        // Totals since the connection opened.
        let summary = recorder.session_summary(SECOND, Some(tcp(3, 600))).unwrap();
        assert!(
            summary.ends_with(", no audio, TCP srtt 0.60 ms, receiver resent 3"),
            "{summary}"
        );
    }

    #[test]
    fn a_report_covers_its_period_and_keeps_the_floor_and_fastest_round_trip() {
        let mut recorder = Recorder::default();
        let ms = 1_000_000;
        // Two seconds into a connection: its clock settled long ago.
        recorder.exchange(0, 300_000);
        recorder.exchange(SECOND / 2, 450_000);
        recorder.report(2 * SECOND);
        // Ten frames with transit 4..13 ms, one dropped as behind.
        for i in 0..10 {
            recorder.transit(2_100 * ms + (4 + i) * ms, 2_100 * ms);
        }
        recorder.dropped_behind(2_200 * ms, Some(2_150 * ms));
        let report = recorder.report(3 * SECOND);
        assert_eq!(
            report,
            proto::ReceiverReport {
                frames: 10,
                transit_p50_us: 8_000,
                transit_p90_us: 12_000,
                transit_floor_us: 8_000,
                rtt_us: 450,
                rtt_min_us: 300,
                dropped: 1,
                capacity_kbps: 0,
            }
        );
        // The next period starts empty; the floor and minimum stay.
        recorder.transit(3_120 * ms, 3_100 * ms);
        let report = recorder.report(4 * SECOND);
        assert_eq!(
            (
                report.frames,
                report.transit_p50_us,
                report.transit_floor_us,
                report.dropped,
                report.rtt_min_us
            ),
            (1, 20_000, 8_000, 0, 300)
        );
        assert_eq!(recorder.report(5 * SECOND).frames, 0);
    }

    /// (median, floor) of the report at `now`, in microseconds.
    fn transit_and_floor(recorder: &mut Recorder, now: u64) -> (u32, u32) {
        let report = recorder.report(now);
        (report.transit_p50_us, report.transit_floor_us)
    }

    #[test]
    fn the_floor_is_not_taken_from_a_period_begun_before_the_clock_settled() {
        let mut recorder = Recorder::default();
        let ms = 1_000_000;
        // The first Pong was read 6 ms late: the one exchange so far puts
        // captures 3 ms late, and a frame 2 ms on its way reads as 0.
        recorder.exchange(0, 6 * ms);
        recorder.report(0);
        recorder.transit(100 * ms, 101 * ms);
        // With no floor yet a report gives its own median: no queueing.
        assert_eq!(transit_and_floor(&mut recorder, 500 * ms), (0, 0));
        // The second exchange is a good one. The clock moves to it at 20 ms
        // a second, across at most the first round trip: 300 ms from now.
        // This period began before that.
        recorder.exchange(500 * ms, 300_000);
        recorder.transit(600 * ms, 599 * ms);
        assert_eq!(transit_and_floor(&mut recorder, 1_000 * ms), (1_000, 1_000));
        // This one began after it, and is the first to count.
        recorder.transit(1_100 * ms, 1_098 * ms);
        assert_eq!(transit_and_floor(&mut recorder, 1_500 * ms), (2_000, 2_000));
        recorder.transit(1_600 * ms, 1_591 * ms);
        assert_eq!(transit_and_floor(&mut recorder, 2_000 * ms), (9_000, 2_000));
    }

    #[test]
    fn a_slower_first_exchange_takes_the_clock_longer_to_settle() {
        let mut recorder = Recorder::default();
        let ms = 1_000_000;
        // 30 ms around the first exchange: up to 1.5 s for the clock to
        // cross to the second's estimate, which came at 0.5 s.
        recorder.exchange(0, 30 * ms);
        recorder.report(0);
        recorder.exchange(500 * ms, 300_000);
        for period in 1..=4 {
            let now = period * 500 * ms;
            recorder.transit(now - 100 * ms, now - 100 * ms);
            assert_eq!(transit_and_floor(&mut recorder, now), (0, 0), "{period}");
        }
        // The period from 2.0 s is the first to count.
        recorder.transit(2_200 * ms, 2_197 * ms);
        assert_eq!(transit_and_floor(&mut recorder, 2_500 * ms), (3_000, 3_000));
        recorder.transit(2_700 * ms, 2_695 * ms);
        assert_eq!(transit_and_floor(&mut recorder, 3_000 * ms), (5_000, 3_000));
    }

    #[test]
    fn a_frame_that_waited_while_the_receiver_connected_is_dropped_but_not_reported() {
        let mut recorder = Recorder::default();
        let ms = 1_000_000;
        // The connection's media is read from 1 s on.
        recorder.report(SECOND);
        // A frame the sender sent 60 ms before that, dropped for the one
        // after it; then one captured since, dropped as this receiver fell
        // behind.
        recorder.dropped_behind(1_010 * ms, Some(940 * ms));
        assert_eq!(recorder.report(1_500 * ms).dropped, 0);
        recorder.dropped_behind(1_600 * ms, Some(1_520 * ms));
        assert_eq!(recorder.report(2 * SECOND).dropped, 1);
        // With the sender's clock not placed there is no telling which.
        recorder.dropped_behind(2_100 * ms, None);
        assert_eq!(recorder.report(2_500 * ms).dropped, 1);
        // All three were dropped.
        assert_eq!(recorder.dropped, 3);
        // The next connection is read from its own start.
        recorder.reset();
        recorder.report(10 * SECOND);
        recorder.dropped_behind(10_010 * ms, Some(9_950 * ms));
        assert_eq!(recorder.report(10_500 * ms).dropped, 0);
    }

    #[test]
    fn drops_of_the_last_minute_leave_out_older_ones_and_the_change_over() {
        let mut recorder = Recorder::default();
        let recent = |recorder: &Recorder, now| {
            let stats = recorder.snapshot(now).unwrap();
            (stats.dropped_last_minute, stats.dropped_frames)
        };
        let sender = |dropped_frames| proto::SenderStats {
            queued_ms: 0,
            dropped_frames,
            encode_us: 0,
        };
        recorder.report(SECOND);
        // Waited while the receiver connected: in the total only.
        recorder.dropped_behind(SECOND, Some(SECOND / 2));
        recorder.dropped(2 * SECOND);
        recorder.sender_stats(3 * SECOND, sender(4));
        recorder.sender_stats(4 * SECOND, sender(4));
        recorder.sender_stats(40 * SECOND, sender(10));
        recorder.presented(40 * SECOND, 39 * SECOND, 39 * SECOND, 0);
        assert_eq!(recent(&recorder, 41 * SECOND), (11, 12));
        assert_eq!(recent(&recorder, 90 * SECOND), (6, 12));
        assert_eq!(recent(&recorder, 101 * SECOND), (0, 12));
        // A counter that jumps about, as only a faulty sender's would.
        for dropped in [u64::MAX - 100, 0, u64::MAX - 100] {
            recorder.sender_stats(102 * SECOND, sender(dropped));
        }
        assert_eq!(recent(&recorder, 102 * SECOND).0, u64::MAX);
    }

    #[test]
    fn capacity_is_the_80th_percentile_of_recent_frame_trains() {
        let mut recorder = Recorder::default();
        let ms = 1_000_000;
        // 1 MB spread over 8.5 ms is 941 Mbit/s; slower trains (the
        // encoder pacing parts) pull the median down but not the p80.
        for i in 0..10 {
            let spread = if i < 7 { 12 * ms } else { 8_500_000 };
            recorder.train(i * 16 * ms, 1_000_000, spread);
        }
        // Too small to count.
        recorder.train(200 * ms, 1_000, 1_000);
        let kbps = recorder.report(SECOND).capacity_kbps;
        assert_eq!(kbps, 941_176);
        // Samples age out after three seconds.
        assert_eq!(recorder.report(5 * SECOND).capacity_kbps, 0);
    }

    #[test]
    fn audio_that_skips_or_jumps_counts_as_a_gap() {
        let mut recorder = Recorder::default();
        // 48 kHz packets of 1024 samples, 21.33 ms apart, with packet 10
        // missing and packet 20 re-timed 5 ms late.
        let packet = |n: u64| n * 1024 * SECOND / 48_000;
        for n in (0..30).filter(|&n| n != 10) {
            let late = if n == 20 { 5_000_000 } else { 0 };
            recorder.audio(packet(n), packet(n) + late, 1024, 48_000);
        }
        let summary = recorder.session_summary(SECOND, None).unwrap();
        assert!(
            summary.ends_with("audio 29 packets, 3 packet gaps (longest 21 ms)"),
            "{summary}"
        );
    }
}

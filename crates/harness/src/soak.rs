//! `cargo harness --soak <duration>`: one scenario streamed for hours, a
//! row per minute appended to `soak.csv` as it goes (flushed, so a killed
//! run keeps what it measured), and pass/fail checks on the whole run.
//! Nothing per frame is kept for the run: each minute's latencies are
//! summarised and dropped.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::Discovery;
use serde::Serialize;

use crate::live::{self, Live, Window, mib};
use crate::scenario::{Check, Percentiles, Scenario};

/// The worst minute's latency p95 may be at most this many times the
/// median minute p95 of the first five minutes ...
pub const P95_GROWTH_FACTOR: f64 = 1.5;
/// ... or this many milliseconds above it, whichever is more, so a 5 ms
/// baseline is not failed by a 3 ms wobble.
pub const P95_GROWTH_FLOOR_MS: f64 = 5.0;
/// Minutes that set the latency baseline.
pub const BASELINE_MINUTES: usize = 5;
/// Memory is judged from this minute on: caches and pools fill first.
pub const RSS_SETTLE_MINUTES: f64 = 10.0;
/// Slope of resident memory after settling, least squares over a sample
/// every 10 s. A frame buffer leaked per minute would be ~180 MiB/h.
pub const RSS_SLOPE_LIMIT_MIB_PER_HOUR: f64 = 8.0;
/// At least this much trend is needed to judge memory.
pub const RSS_MIN_TREND_MINUTES: f64 = 10.0;
/// The receiver's estimate of the sender's clock, against the truth (one
/// process, one clock), may be off by at most this much.
pub const CLOCK_OFFSET_LIMIT_MS: f64 = 2.0;
/// A minute's mean video offset minus its mean audio offset.
pub const AV_DRIFT_LIMIT_MS: f64 = 1.0;
/// Consecutive audio packets' mapped timestamps step at most this much
/// beyond their spacing (the scenario check's bound).
pub const AUDIO_STEP_LIMIT_MS: f64 = 1.0;

const PROBE_INTERVAL: Duration = Duration::from_secs(1);
const RSS_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
const ROW_INTERVAL: Duration = Duration::from_secs(60);

/// One minute.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Row {
    pub minute: u64,
    pub end_s: f64,
    pub latency_ms: Percentiles,
    pub pushed: u64,
    pub shown: u64,
    pub lost: u64,
    pub reordered: u64,
    pub repeated: u64,
    pub unreadable: u64,
    pub shown_disconnected: u64,
    pub sender_dropped: u64,
    pub mbit_per_s: Option<f64>,
    pub rss_mib: Option<f64>,
    pub sender_queue_peak_ms: Option<u32>,
    pub receive_ms: Option<f64>,
    pub clock_offset_ms: Option<f64>,
    pub clock_offset_max_abs_ms: f64,
    pub audio_packets: u64,
    pub audio_gaps: u64,
    pub engine_audio_gaps: Option<u64>,
    pub audio_damaged: u64,
    pub audio_reordered: u64,
    pub audio_max_step_ms: f64,
    pub av_drift_ms: Option<f64>,
}

const CSV_HEADER: &str = "minute,end_s,latency_p50_ms,latency_p95_ms,latency_p99_ms,latency_max_ms,\
pushed,shown,lost,reordered,repeated,unreadable,shown_disconnected,sender_dropped,mbit_per_s,rss_mib,\
sender_queue_peak_ms,receive_ms,clock_offset_ms,clock_offset_max_abs_ms,audio_packets,audio_gaps,\
engine_audio_gaps,audio_damaged,audio_reordered,audio_max_step_ms,av_drift_ms";

impl Row {
    fn csv(&self) -> String {
        let o = |v: Option<f64>| v.map_or(String::new(), |v| format!("{v:.3}"));
        let l = &self.latency_ms;
        format!(
            "{},{:.1},{:.3},{:.3},{:.3},{:.3},{},{},{},{},{},{},{},{},{},{},{},{},{},{:.3},{},{},{},{},{},{:.3},{}",
            self.minute,
            self.end_s,
            l.p50,
            l.p95,
            l.p99,
            l.max,
            self.pushed,
            self.shown,
            self.lost,
            self.reordered,
            self.repeated,
            self.unreadable,
            self.shown_disconnected,
            self.sender_dropped,
            o(self.mbit_per_s),
            o(self.rss_mib),
            self.sender_queue_peak_ms
                .map_or(String::new(), |v| v.to_string()),
            o(self.receive_ms),
            o(self.clock_offset_ms),
            self.clock_offset_max_abs_ms,
            self.audio_packets,
            self.audio_gaps,
            self.engine_audio_gaps
                .map_or(String::new(), |v| v.to_string()),
            self.audio_damaged,
            self.audio_reordered,
            self.audio_max_step_ms,
            o(self.av_drift_ms),
        )
    }
}

#[derive(Debug, Serialize)]
pub struct SoakReport {
    pub mode: &'static str,
    pub scenario: Scenario,
    pub commit: Option<String>,
    pub link_mbps: Option<f64>,
    pub busy_cores: usize,
    pub seconds: f64,
    pub totals: Totals,
    /// Resident memory slope after settling, MiB per hour.
    pub rss_slope_mib_per_hour: Option<f64>,
    pub rows: Vec<Row>,
    pub checks: Vec<Check>,
    pub error: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Totals {
    pub pushed: u64,
    pub shown: u64,
    pub lost: u64,
    pub reordered: u64,
    pub repeated: u64,
    pub unreadable: u64,
    pub shown_disconnected: u64,
    pub sender_dropped: u64,
    pub connections: u64,
    pub worst_minute_p95_ms: f64,
    pub baseline_p95_ms: Option<f64>,
    pub latency_max_ms: f64,
    pub clock_offset_max_abs_ms: f64,
    pub av_drift_max_abs_ms: f64,
    pub audio_packets: u64,
    pub audio_gaps: u64,
    pub audio_damaged: u64,
    pub audio_unreadable: u64,
    pub audio_reordered: u64,
    pub audio_max_step_ms: f64,
    pub rss_first_mib: Option<f64>,
    pub rss_last_mib: Option<f64>,
    pub rss_max_mib: Option<f64>,
}

/// Collects one minute's 1 Hz probes.
#[derive(Default)]
struct Probes {
    mbit: Vec<f64>,
    receive_ms: Vec<f64>,
    queue_peak: Option<u32>,
    engine_audio_gaps: Option<u64>,
}

pub fn run(
    scenario: &Scenario,
    duration: Duration,
    discovery: &Arc<Discovery>,
    link_mbps: Option<f64>,
    out: &Path,
    commit: Option<String>,
    busy_cores: usize,
) -> SoakReport {
    let mut report = SoakReport {
        mode: "soak",
        scenario: scenario.clone(),
        commit,
        link_mbps,
        busy_cores,
        seconds: duration.as_secs_f64(),
        totals: Totals::default(),
        rss_slope_mib_per_hour: None,
        rows: Vec::new(),
        checks: Vec::new(),
        error: None,
    };
    let mut rss_samples = Vec::new();
    if let Err(e) = stream(
        scenario,
        duration,
        discovery,
        link_mbps,
        out,
        &mut report,
        &mut rss_samples,
    ) {
        report.error = Some(e);
    }
    report.rss_slope_mib_per_hour = rss_slope(&rss_samples);
    report.totals.baseline_p95_ms = baseline_p95(&report.rows);
    report.checks = checks(scenario, &report);
    report
}

fn stream(
    scenario: &Scenario,
    duration: Duration,
    discovery: &Arc<Discovery>,
    link_mbps: Option<f64>,
    out: &Path,
    report: &mut SoakReport,
    rss_samples: &mut Vec<(f64, f64)>,
) -> Result<(), String> {
    let csv_path = out.join("soak.csv");
    let mut csv =
        std::fs::File::create(&csv_path).map_err(|e| format!("{}: {e}", csv_path.display()))?;
    writeln!(csv, "{CSV_HEADER}").map_err(|e| e.to_string())?;

    let mut live = Live::start(scenario, discovery, link_mbps, false)?;
    live.wait_connected(Duration::from_secs(10))?;
    // What the handshake wait saw is not part of the first minute.
    live.sink.take_window();
    let begin = Instant::now();
    let end = begin + duration;
    let mut next_probe = begin + PROBE_INTERVAL;
    let mut next_rss = begin;
    let mut next_row = begin + ROW_INTERVAL;
    let mut probes = Probes::default();
    let mut sender_dropped_before = 0;
    let mut minute = 0;
    loop {
        let next = next_probe.min(next_rss).min(next_row).min(end);
        live.tick(next);
        let now = Instant::now();
        if now >= next_probe {
            next_probe += PROBE_INTERVAL;
            let p = live.probe();
            probes.mbit.extend(p.mbit_per_s);
            probes.receive_ms.extend(p.receive_ms);
            probes.queue_peak = probes.queue_peak.max(p.sender_queue_ms);
            probes.engine_audio_gaps = p.engine_audio_gaps.or(probes.engine_audio_gaps);
        }
        if now >= next_rss {
            next_rss += RSS_SAMPLE_INTERVAL;
            if let Some(rss) = live::rss_bytes() {
                rss_samples.push((begin.elapsed().as_secs_f64() / 60.0, mib(rss)));
            }
        }
        let last = now >= end;
        if now >= next_row || last {
            next_row += ROW_INTERVAL;
            minute += 1;
            let p = live.probe();
            let window = live.sink.take_window();
            let row = row(
                minute,
                begin.elapsed().as_secs_f64(),
                window,
                std::mem::take(&mut probes),
                p.sender_dropped - sender_dropped_before.min(p.sender_dropped),
                p.rss.map(mib),
            );
            sender_dropped_before = p.sender_dropped;
            writeln!(csv, "{}", row.csv()).map_err(|e| e.to_string())?;
            csv.flush().map_err(|e| e.to_string())?;
            eprintln!(
                "harness: soak minute {minute}: p95 {:.1} ms, {} shown, {} lost, rss {}",
                row.latency_ms.p95,
                row.shown,
                row.lost,
                row.rss_mib.map_or("?".into(), |m| format!("{m:.0} MiB")),
            );
            add(&mut report.totals, &row);
            report.rows.push(row);
        }
        if last {
            break;
        }
    }
    report.totals.connections = live.sink.connections();
    Ok(())
}

fn row(
    minute: u64,
    end_s: f64,
    w: Window,
    probes: Probes,
    sender_dropped: u64,
    rss_mib: Option<f64>,
) -> Row {
    let mean = |v: &[f64]| (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64);
    let audio = w.audio_offset.mean();
    let video = w.video_offset.mean();
    Row {
        minute,
        end_s,
        latency_ms: Percentiles::of(w.latency_ms),
        pushed: w.pushed,
        shown: w.shown,
        lost: w.lost,
        reordered: w.reordered,
        repeated: w.repeated,
        unreadable: w.unreadable,
        shown_disconnected: w.shown_disconnected,
        sender_dropped,
        mbit_per_s: mean(&probes.mbit),
        rss_mib,
        sender_queue_peak_ms: probes.queue_peak,
        receive_ms: mean(&probes.receive_ms),
        clock_offset_ms: audio,
        clock_offset_max_abs_ms: w.audio_offset.max_abs.max(w.video_offset.max_abs),
        audio_packets: w.audio_packets,
        audio_gaps: w.audio_gaps,
        engine_audio_gaps: probes.engine_audio_gaps,
        audio_damaged: w.audio_damaged + w.audio_unreadable,
        audio_reordered: w.audio_reordered,
        audio_max_step_ms: w.audio_max_step_ms,
        av_drift_ms: video.zip(audio).map(|(v, a)| v - a),
    }
}

fn add(t: &mut Totals, r: &Row) {
    t.pushed += r.pushed;
    t.shown += r.shown;
    t.lost += r.lost;
    t.reordered += r.reordered;
    t.repeated += r.repeated;
    t.unreadable += r.unreadable;
    t.shown_disconnected += r.shown_disconnected;
    t.sender_dropped += r.sender_dropped;
    t.worst_minute_p95_ms = t.worst_minute_p95_ms.max(r.latency_ms.p95);
    t.latency_max_ms = t.latency_max_ms.max(r.latency_ms.max);
    t.clock_offset_max_abs_ms = t.clock_offset_max_abs_ms.max(r.clock_offset_max_abs_ms);
    t.av_drift_max_abs_ms = t
        .av_drift_max_abs_ms
        .max(r.av_drift_ms.map_or(0.0, f64::abs));
    t.audio_packets += r.audio_packets;
    t.audio_gaps += r.audio_gaps;
    t.audio_damaged += r.audio_damaged;
    t.audio_reordered += r.audio_reordered;
    t.audio_max_step_ms = t.audio_max_step_ms.max(r.audio_max_step_ms);
    if t.rss_first_mib.is_none() {
        t.rss_first_mib = r.rss_mib;
    }
    t.rss_last_mib = r.rss_mib.or(t.rss_last_mib);
    t.rss_max_mib = t.rss_max_mib.into_iter().chain(r.rss_mib).reduce(f64::max);
}

/// Median minute p95 of the first [`BASELINE_MINUTES`], when the run is
/// longer than those.
fn baseline_p95(rows: &[Row]) -> Option<f64> {
    if rows.len() <= BASELINE_MINUTES {
        return None;
    }
    let mut first: Vec<f64> = rows
        .iter()
        .take(BASELINE_MINUTES)
        .map(|r| r.latency_ms.p95)
        .collect();
    first.sort_by(f64::total_cmp);
    Some(first[first.len() / 2])
}

/// Least-squares slope of (minute, MiB) after [`RSS_SETTLE_MINUTES`], in
/// MiB per hour; `None` with less than [`RSS_MIN_TREND_MINUTES`] of trend.
pub fn rss_slope(samples: &[(f64, f64)]) -> Option<f64> {
    let settled: Vec<_> = samples
        .iter()
        .filter(|(m, _)| *m >= RSS_SETTLE_MINUTES)
        .collect();
    let (first, last) = (settled.first()?, settled.last()?);
    if last.0 - first.0 < RSS_MIN_TREND_MINUTES {
        return None;
    }
    let n = settled.len() as f64;
    let mx = settled.iter().map(|s| s.0).sum::<f64>() / n;
    let my = settled.iter().map(|s| s.1).sum::<f64>() / n;
    let sxy: f64 = settled.iter().map(|s| (s.0 - mx) * (s.1 - my)).sum();
    let sxx: f64 = settled.iter().map(|s| (s.0 - mx).powi(2)).sum();
    (sxx > 0.0).then(|| sxy / sxx * 60.0)
}

fn checks(scenario: &Scenario, r: &SoakReport) -> Vec<Check> {
    let t = &r.totals;
    let mut checks = Vec::new();
    let mut check = |name: &str, ok: bool, detail: String| {
        checks.push(Check {
            name: name.into(),
            ok,
            detail,
        });
    };
    if let Some(e) = &r.error {
        check("runs", false, e.clone());
    }
    let frames_ok = (t.lost == 0 || scenario.expects_drops())
        && t.reordered == 0
        && t.repeated == 0
        && t.unreadable == 0
        && t.shown_disconnected == 0;
    check(
        if scenario.expects_drops() {
            "frames in order, once"
        } else {
            "no frame lost, reordered or repeated"
        },
        frames_ok && t.shown > 0,
        format!(
            "{} pushed, {} shown, {} lost, {} reordered, {} repeated, {} unreadable, {} connection(s)",
            t.pushed, t.shown, t.lost, t.reordered, t.repeated, t.unreadable, t.connections
        ),
    );
    if let Some(base) = t.baseline_p95_ms {
        let bound = (base * P95_GROWTH_FACTOR).max(base + P95_GROWTH_FLOOR_MS);
        let (worst_minute, worst) = r
            .rows
            .iter()
            .map(|row| (row.minute, row.latency_ms.p95))
            .fold((0, 0.0), |a, b| if b.1 > a.1 { b } else { a });
        check(
            "worst minute's latency p95 stays near the first minutes'",
            worst <= bound,
            format!(
                "worst p95 {worst:.1} ms (minute {worst_minute}); first {BASELINE_MINUTES} minutes' median p95 {base:.1} ms, bound {bound:.1} ms"
            ),
        );
    } else {
        check(
            "worst minute's latency p95 stays near the first minutes'",
            true,
            format!("not judged: needs more than {BASELINE_MINUTES} minutes"),
        );
    }
    match r.rss_slope_mib_per_hour {
        Some(slope) => check(
            "memory does not grow after settling",
            slope <= RSS_SLOPE_LIMIT_MIB_PER_HOUR,
            format!(
                "{slope:+.2} MiB/h after minute {RSS_SETTLE_MINUTES:.0} (limit {RSS_SLOPE_LIMIT_MIB_PER_HOUR} MiB/h); {} → {} MiB, peak {}",
                opt(t.rss_first_mib),
                opt(t.rss_last_mib),
                opt(t.rss_max_mib)
            ),
        ),
        None => check(
            "memory does not grow after settling",
            true,
            format!(
                "not judged: needs {:.0} minutes; {} → {} MiB",
                RSS_SETTLE_MINUTES + RSS_MIN_TREND_MINUTES,
                opt(t.rss_first_mib),
                opt(t.rss_last_mib)
            ),
        ),
    }
    check(
        "clock offset estimate stays bounded",
        t.clock_offset_max_abs_ms <= CLOCK_OFFSET_LIMIT_MS,
        format!(
            "largest error {:.3} ms (limit {CLOCK_OFFSET_LIMIT_MS} ms)",
            t.clock_offset_max_abs_ms
        ),
    );
    check(
        "audio complete, in order and sample-exact",
        t.audio_packets > 0 && t.audio_gaps == 0 && t.audio_damaged == 0 && t.audio_reordered == 0,
        format!(
            "{} packets, {} missing, {} damaged or unreadable, {} reordered",
            t.audio_packets, t.audio_gaps, t.audio_damaged, t.audio_reordered
        ),
    );
    check(
        "audio timestamps and audio-to-video drift bounded",
        t.audio_max_step_ms < AUDIO_STEP_LIMIT_MS && t.av_drift_max_abs_ms <= AV_DRIFT_LIMIT_MS,
        format!(
            "largest step {:.3} ms (limit {AUDIO_STEP_LIMIT_MS}), largest minute drift {:.3} ms (limit {AV_DRIFT_LIMIT_MS})",
            t.audio_max_step_ms, t.av_drift_max_abs_ms
        ),
    );
    checks
}

fn opt(v: Option<f64>) -> String {
    v.map_or("?".into(), |v| format!("{v:.0}"))
}

pub fn summary_markdown(r: &SoakReport) -> String {
    let t = &r.totals;
    let mut s = format!(
        "## Soak: {} for {}\n\n{} · commit {} · {} busy core(s) · link {}\n\n",
        r.scenario.name,
        crate::report::human_duration(r.seconds),
        std::env::consts::OS,
        r.commit.as_deref().unwrap_or("?"),
        r.busy_cores,
        r.link_mbps
            .map_or("localhost".into(), |m| format!("{m} Mbit/s")),
    );
    s += &crate::report::checks_markdown(&r.checks);
    s += &format!(
        "\n| Total | |\n|---|---|\n| Frames pushed / shown | {} / {} |\n| Lost / reordered / repeated | {} / {} / {} |\n| Latency: worst minute p95, max | {:.1} ms, {:.1} ms |\n| First {BASELINE_MINUTES} minutes' median p95 | {} |\n| Resident memory first / last / peak | {} / {} / {} MiB |\n| Memory slope after minute {RSS_SETTLE_MINUTES:.0} | {} |\n| Clock offset error, largest | {:.3} ms |\n| Audio packets / missing / damaged | {} / {} / {} |\n| Audio-to-video drift, largest minute | {:.3} ms |\n",
        t.pushed,
        t.shown,
        t.lost,
        t.reordered,
        t.repeated,
        t.worst_minute_p95_ms,
        t.latency_max_ms,
        t.baseline_p95_ms
            .map_or("–".into(), |v| format!("{v:.1} ms")),
        opt(t.rss_first_mib),
        opt(t.rss_last_mib),
        opt(t.rss_max_mib),
        r.rss_slope_mib_per_hour
            .map_or("not judged".into(), |v| format!("{v:+.2} MiB/h")),
        t.clock_offset_max_abs_ms,
        t.audio_packets,
        t.audio_gaps,
        t.audio_damaged,
        t.av_drift_max_abs_ms,
    );
    s += "\nEvery minute is in `soak.csv`.\n";
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_slope_ignores_the_settling_minutes_and_noise() {
        // Ten minutes climbing 100 MiB, then flat with ±3 MiB of noise.
        let samples: Vec<(f64, f64)> = (0..240)
            .map(|i| {
                let minute = f64::from(i) / 6.0;
                let mib = if minute < RSS_SETTLE_MINUTES {
                    100.0 + minute * 10.0
                } else {
                    200.0 + if i % 2 == 0 { 3.0 } else { -3.0 }
                };
                (minute, mib)
            })
            .collect();
        let slope = rss_slope(&samples).expect("30 settled minutes");
        assert!(slope.abs() < 1.0, "{slope}");
        // A leak of 1 MiB a minute reads as 60 MiB/h.
        let leaking: Vec<(f64, f64)> = (0..240)
            .map(|i| (f64::from(i) / 6.0, 200.0 + f64::from(i) / 6.0))
            .collect();
        let slope = rss_slope(&leaking).expect("30 settled minutes");
        assert!((slope - 60.0).abs() < 0.01, "{slope}");
        // Too short to judge.
        assert_eq!(rss_slope(&samples[..100]), None);
    }
}

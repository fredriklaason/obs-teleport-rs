//! `--rate`: does lowering JPEG quality on a busy network beat dropping
//! frames (docs/plans/rate-control.md, phase 2)?
//!
//! One scenario (default `game-1440p60`) streams twice through the link
//! (`--link`, default 940 Mbit/s): once at fixed quality, once with
//! `adaptive_quality`. Each run gives the link its full rate for 15 s,
//! half of it for 30 s (less than the stream needs at quality 90), then
//! the full rate again for 40 s, and records every second: frames shown
//! and dropped, latency, the quality in use and the receiver's link
//! estimate.
//!
//! Pass: without the governor the step drops frames (else it tests
//! nothing); with it, no frame is dropped in the step's last 25 s, and
//! quality is back at the ceiling within 30 s of the link recovering.

use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::Discovery;
use serde::Serialize;

use crate::live::Live;
use crate::scenario::{Check, Percentiles, Scenario};

/// The link's rate unless `--link` says otherwise.
pub const RATE_LINK_MBPS: f64 = 940.0;
/// Share of the link's rate during the step.
const STEP_SHARE: f64 = 0.5;
/// (phase, seconds, share of the link's rate).
const PHASES: [(&str, u64, f64); 3] = [
    ("before", 15, 1.0),
    ("step", 30, STEP_SHARE),
    ("after", 40, 1.0),
];
/// The governor may drop frames while it reacts, this long into the step.
const REACT: u64 = 5;
/// Quality must be back at the ceiling this long after the link recovers.
const RECOVER_WITHIN_S: f64 = 30.0;

#[derive(Serialize)]
pub struct RateReport {
    pub mode: &'static str,
    pub commit: Option<String>,
    pub scenario: &'static str,
    pub link_mbps: f64,
    pub step_share: f64,
    pub runs: Vec<RateRun>,
    pub checks: Vec<Check>,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct RateRun {
    pub adaptive: bool,
    pub phases: Vec<Phase>,
    /// Seconds after the link recovered until quality was back at the
    /// ceiling; `None` if it never was.
    pub recovered_after_s: Option<f64>,
    pub seconds: Vec<Second>,
}

#[derive(Serialize)]
pub struct Phase {
    pub name: &'static str,
    pub shown: u64,
    /// Video dropped by the sender or the receiver.
    pub dropped: u64,
    pub seconds_with_drops: u64,
    pub latency_ms: Percentiles,
    pub quality_min: u8,
    pub quality_mean: f64,
}

#[derive(Serialize)]
pub struct Second {
    pub t: u64,
    pub phase: &'static str,
    pub shown: u64,
    pub dropped: u64,
    pub latency_p95_ms: f64,
    pub quality: u8,
    pub link_estimate_mbps: Option<f64>,
}

pub fn run(
    scenario: &Scenario,
    discovery: &Arc<Discovery>,
    link_mbps: Option<f64>,
    commit: Option<String>,
) -> RateReport {
    let link_mbps = link_mbps.unwrap_or(RATE_LINK_MBPS);
    let mut report = RateReport {
        mode: "rate",
        commit,
        scenario: scenario.name,
        link_mbps,
        step_share: STEP_SHARE,
        runs: Vec::new(),
        checks: Vec::new(),
        error: None,
    };
    for adaptive in [false, true] {
        eprintln!(
            "harness: rate {} with quality {}…",
            scenario.name,
            if adaptive { "adapting" } else { "fixed" }
        );
        match run_one(scenario, discovery, link_mbps, adaptive) {
            Ok(run) => report.runs.push(run),
            Err(e) => {
                report.error = Some(e);
                return report;
            }
        }
    }
    report.checks = checks(&report, scenario.quality);
    report
}

fn run_one(
    scenario: &Scenario,
    discovery: &Arc<Discovery>,
    link_mbps: f64,
    adaptive: bool,
) -> Result<RateRun, String> {
    let mut live = Live::start(scenario, discovery, Some(link_mbps), true, adaptive)?;
    let link = live.faults.clone().expect("rate runs over a link");
    live.wait_connected(Duration::from_secs(10))?;
    // Frames before this were part of connecting.
    live.tick(Instant::now() + Duration::from_secs(2));
    live.sink.take_window();
    let mut dropped_before = live.probe().receiver_dropped.unwrap_or(0);

    let mut seconds = Vec::new();
    let mut phases = Vec::new();
    let mut next = Instant::now();
    let mut t = 0;
    for (name, length, share) in PHASES {
        link.set_rate_share(share);
        let mut latency = Vec::new();
        let first = seconds.len();
        for _ in 0..length {
            next += Duration::from_secs(1);
            live.tick(next);
            let window = live.sink.take_window();
            let dropped_now = live.probe().receiver_dropped.unwrap_or(dropped_before);
            let dropped = dropped_now.saturating_sub(dropped_before);
            dropped_before = dropped_now;
            t += 1;
            seconds.push(Second {
                t,
                phase: name,
                shown: window.shown,
                dropped,
                latency_p95_ms: Percentiles::of(window.latency_ms.clone()).p95,
                quality: live.quality().unwrap_or(0),
                link_estimate_mbps: live.link_estimate_mbps(),
            });
            latency.extend(window.latency_ms);
        }
        let these = &seconds[first..];
        phases.push(Phase {
            name,
            shown: these.iter().map(|s| s.shown).sum(),
            dropped: these.iter().map(|s| s.dropped).sum(),
            seconds_with_drops: these.iter().filter(|s| s.dropped > 0).count() as u64,
            latency_ms: Percentiles::of(latency),
            quality_min: these.iter().map(|s| s.quality).min().unwrap_or(0),
            quality_mean: these.iter().map(|s| f64::from(s.quality)).sum::<f64>()
                / these.len().max(1) as f64,
        });
    }
    let ceiling = scenario.quality;
    let recovered_after_s = seconds
        .iter()
        .filter(|s| s.phase == "after")
        .enumerate()
        .find(|(_, s)| s.quality >= ceiling)
        .map(|(i, _)| i as f64 + 1.0);
    Ok(RateRun {
        adaptive,
        phases,
        recovered_after_s,
        seconds,
    })
}

fn checks(report: &RateReport, ceiling: u8) -> Vec<Check> {
    let mut checks = Vec::new();
    let [fixed, adaptive] = &report.runs[..] else {
        return checks;
    };
    let step = |run: &RateRun| {
        run.phases
            .iter()
            .find(|p| p.name == "step")
            .map_or(0, |p| p.dropped)
    };
    let fixed_drops = step(fixed);
    checks.push(Check {
        name: "the step overloads the link at fixed quality".into(),
        ok: fixed_drops > 0,
        detail: format!("{fixed_drops} frames dropped in the step at quality {ceiling}"),
    });
    let late: u64 = adaptive
        .seconds
        .iter()
        .filter(|s| s.phase == "step")
        .skip(REACT as usize)
        .map(|s| s.dropped)
        .sum();
    checks.push(Check {
        name: format!("adapting quality drops nothing after the step's first {REACT} s"),
        ok: late == 0,
        detail: format!(
            "{late} dropped after {REACT} s, {} in the whole step (fixed: {fixed_drops})",
            step(adaptive)
        ),
    });
    checks.push(Check {
        name: format!(
            "quality is back at {ceiling} within {RECOVER_WITHIN_S:.0} s of the link recovering"
        ),
        ok: adaptive
            .recovered_after_s
            .is_some_and(|s| s <= RECOVER_WITHIN_S),
        detail: adaptive
            .recovered_after_s
            .map_or("never".into(), |s| format!("after {s:.0} s")),
    });
    checks
}

pub fn summary_markdown(report: &RateReport) -> String {
    let mut out = format!(
        "## Adaptive JPEG quality: {} over a {:.0} Mbit/s link, {:.0} % of it for 30 s\n\n",
        report.scenario,
        report.link_mbps,
        report.step_share * 100.0
    );
    if let Some(e) = &report.error {
        out += &format!("Error: {e}\n");
        return out;
    }
    out += "| Quality | Phase | Shown | Dropped | Seconds with drops | Latency p50 / p95 ms | Quality min / mean |\n|---|---|---|---|---|---|---|\n";
    for run in &report.runs {
        for p in &run.phases {
            out += &format!(
                "| {} | {} | {} | {} | {} | {:.1} / {:.1} | {} / {:.1} |\n",
                if run.adaptive { "adapting" } else { "fixed" },
                p.name,
                p.shown,
                p.dropped,
                p.seconds_with_drops,
                p.latency_ms.p50,
                p.latency_ms.p95,
                p.quality_min,
                p.quality_mean,
            );
        }
    }
    out += "\n";
    for check in &report.checks {
        out += &format!(
            "- {} {}: {}\n",
            if check.ok { "pass" } else { "FAIL" },
            check.name,
            check.detail
        );
    }
    out
}

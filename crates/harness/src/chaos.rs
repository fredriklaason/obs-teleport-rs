//! `cargo harness --chaos <duration> [--seed N]`: a stream that keeps
//! running while faults fire every few seconds, each followed by a
//! recovery check, with invariants that must hold throughout.
//!
//! Faults come from a seeded generator, so a seed replays the same
//! sequence of faults and parameters (their timing follows the clock).
//! Every run sets the sender's clock 100 ppm fast or slow for its whole
//! length, by rewriting the sender's timestamps in the link: one process
//! has one clock, and the engine needs no hook for it.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::Discovery;
use engine::media::PixelFormat;
use serde::Serialize;

use crate::live::{self, Live, Picture, Window, mib};
use crate::scenario::{Check, Percentiles, Scenario};

/// After a fault ends, fresh audio and video must arrive within this long ...
pub const RECOVERY_LIMIT: Duration = Duration::from_secs(3);
/// ... plus one keyframe interval for H.264/HEVC (the plugin's default),
/// which may have to wait for the next keyframe.
pub const KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);
/// After the path in use goes silent while another works, a frame pushed
/// after that is shown within this long: the receiver tries the other path
/// once the stream has been quiet for 500 ms. The sender gives a new
/// connection its cached group of pictures, so H.264/HEVC waits for no
/// keyframe. (In OBS the picture waits 1 s more, for the new connection's
/// delay.)
pub const FAILOVER_LIMIT: Duration = Duration::from_secs(1);
/// After the last fault and a quiet spell, memory in use may be at most
/// this much above where it was after warming up: the heap in use where
/// the allocator tells ([`live::heap_bytes`]), resident memory elsewhere.
pub const MEMORY_RETURN_LIMIT_MIB: f64 = 48.0;
/// The sender's clock error for the whole run, either way.
pub const DRIFT_PPM: f64 = 100.0;
const WARM_UP: Duration = Duration::from_secs(10);
/// How long of the warm-up each of [`largest_pictures`] is shown.
const FILL: Duration = Duration::from_secs(1);
const QUIET_END: Duration = Duration::from_secs(10);
/// Seconds between one fault's recovery and the next fault.
const GAP_S: (f64, f64) = (2.0, 6.0);
/// How long past the limit to keep waiting, to report how late it was.
const OVERTIME: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fault {
    /// The link closes both sides in the middle of a video message.
    LinkCut,
    /// No sender byte passes for 200 ms to 2 s.
    LinkStall,
    /// The link carries 30 % of its rate for 2 to 5 s.
    LinkSlow,
    ReceiverRestart,
    SenderRestart,
    /// The picture changes size.
    Resolution,
    /// The picture changes pixel format, to or from BGRA with alpha (JPEG
    /// only: the FFmpeg encoder takes NV12).
    PixelFormat,
    /// Video timestamps jump back 10 to 30 s, or forward to the clock
    /// again: a source that restarted.
    TimestampRestart,
    /// Video timestamps wobble by up to ±2 ms for 3 s.
    TimestampJitter,
    /// The path the receiver is on goes silent both ways for 2 to 6 s, as a
    /// pulled cable does, while another path to the sender works.
    PathDies,
    /// OBS buffers sound on the sender while video continues normally.
    AudioBuffer,
    Combined,
}

const ALL: [Fault; 11] = [
    Fault::LinkCut,
    Fault::LinkStall,
    Fault::LinkSlow,
    Fault::ReceiverRestart,
    Fault::SenderRestart,
    Fault::Resolution,
    Fault::PixelFormat,
    Fault::TimestampRestart,
    Fault::TimestampJitter,
    Fault::PathDies,
    Fault::AudioBuffer,
];

/// SplitMix64: small, seedable and the same on every platform.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `lo..hi`.
    pub fn range(&mut self, (lo, hi): (f64, f64)) -> f64 {
        lo + (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64 * (hi - lo)
    }

    pub fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[(self.next_u64() % from.len() as u64) as usize]
    }
}

/// One fault and how the stream came back.
#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub n: u64,
    /// Seconds since the stream started.
    pub at_s: f64,
    pub fault: Fault,
    pub detail: String,
    pub recovery_ms: Option<f64>,
    /// Invariants broken between this fault and the next.
    pub violations: Vec<String>,
    pub ok: bool,
}

#[derive(Debug, Serialize)]
pub struct FaultSummary {
    pub fault: Fault,
    pub fired: u64,
    pub recovery_ms: Percentiles,
    pub failed: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct Totals {
    pub wrong_picture: u64,
    pub pushed: u64,
    pub shown: u64,
    pub lost: u64,
    pub reordered: u64,
    pub repeated: u64,
    pub unreadable: u64,
    pub shown_disconnected: u64,
    pub cleared: u64,
    pub connections: u64,
    pub audio_packets: u64,
    pub audio_gaps: u64,
    pub audio_damaged: u64,
    pub audio_unreadable: u64,
    pub audio_reordered: u64,
    pub clock_offset_max_abs_ms: f64,
}

#[derive(Debug, Serialize)]
pub struct ScenarioChaos {
    pub scenario: Scenario,
    pub profile: Option<String>,
    pub seconds: f64,
    pub drift_ppm: f64,
    pub recovery_limit_ms: f64,
    pub totals: Totals,
    pub quiet_audio_gap_ms: f64,
    pub quiet_video_gap_ms: f64,
    pub quiet_audio_missing: u64,
    pub quiet_max_age_ms: f64,
    pub quiet_windows: u64,
    pub restore_ms: Option<f64>,
    pub faults: Vec<FaultSummary>,
    pub failures: Vec<Event>,
    pub heap_after_warm_up_mib: Option<f64>,
    pub heap_end_mib: Option<f64>,
    pub rss_after_warm_up_mib: Option<f64>,
    pub rss_end_mib: Option<f64>,
    pub checks: Vec<Check>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ChaosReport {
    pub mode: &'static str,
    pub seed: u64,
    pub commit: Option<String>,
    pub link_mbps: f64,
    pub busy_cores: usize,
    pub scenarios: Vec<ScenarioChaos>,
}

impl ChaosReport {
    pub fn failed_checks(&self) -> usize {
        self.scenarios
            .iter()
            .flat_map(|s| &s.checks)
            .filter(|c| !c.ok)
            .count()
    }
}

fn add(t: &mut Totals, w: &Window) {
    t.pushed += w.pushed;
    t.wrong_picture += w.wrong_picture;
    t.shown += w.shown;
    t.lost += w.lost;
    t.reordered += w.reordered;
    t.repeated += w.repeated;
    t.unreadable += w.unreadable;
    t.shown_disconnected += w.shown_disconnected;
    t.cleared += w.cleared;
    t.audio_packets += w.audio_packets;
    t.audio_gaps += w.audio_gaps;
    t.audio_damaged += w.audio_damaged;
    t.audio_unreadable += w.audio_unreadable;
    t.audio_reordered += w.audio_reordered;
    t.clock_offset_max_abs_ms = t
        .clock_offset_max_abs_ms
        .max(w.audio_offset.max_abs)
        .max(w.video_offset.max_abs);
}

/// Invariants a window broke.
fn violations(w: &Window, expected_clears: u64) -> Vec<String> {
    let mut v = Vec::new();
    if w.reordered > 0 {
        v.push(format!("{} frame(s) shown out of order", w.reordered));
    }
    if w.repeated > 0 {
        v.push(format!("{} frame(s) shown twice", w.repeated));
    }
    if w.shown_disconnected > 0 {
        v.push(format!(
            "{} frame(s) shown after a disconnect, before the reconnect",
            w.shown_disconnected
        ));
    }
    if w.cleared != expected_clears {
        v.push(format!(
            "picture blanked {} time(s), expected {expected_clears}",
            w.cleared
        ));
    }
    if w.wrong_picture > 0 {
        v.push(format!(
            "{} frames with stale dimensions, range or alpha",
            w.wrong_picture
        ));
    }
    if w.unreadable > 0 {
        v.push(format!(
            "{} frame(s) with an unreadable stamp",
            w.unreadable
        ));
    }
    if w.audio_damaged + w.audio_unreadable > 0 {
        v.push(format!(
            "{} audio packet(s) not sample-exact",
            w.audio_damaged + w.audio_unreadable
        ));
    }
    if w.audio_reordered > 0 {
        v.push(format!(
            "{} audio packet(s) out of order or repeated",
            w.audio_reordered
        ));
    }
    v
}

/// A run's result before anything is measured.
fn run_result(scenario: &Scenario, duration: Duration, limit: Duration) -> ScenarioChaos {
    ScenarioChaos {
        scenario: scenario.clone(),
        profile: None,
        seconds: duration.as_secs_f64(),
        drift_ppm: 0.0,
        recovery_limit_ms: limit.as_secs_f64() * 1e3,
        totals: Totals::default(),
        quiet_audio_gap_ms: 0.,
        quiet_video_gap_ms: 0.,
        quiet_audio_missing: 0,
        quiet_max_age_ms: 0.,
        quiet_windows: 0,
        restore_ms: None,
        faults: Vec::new(),
        failures: Vec::new(),
        heap_after_warm_up_mib: None,
        heap_end_mib: None,
        rss_after_warm_up_mib: None,
        rss_end_mib: None,
        checks: Vec::new(),
        error: None,
    }
}

pub fn run(
    scenario: &Scenario,
    duration: Duration,
    seed: u64,
    discovery: &Arc<Discovery>,
    link_mbps: Option<f64>,
    out: &Path,
    profile: Option<&str>,
) -> ScenarioChaos {
    let limit = RECOVERY_LIMIT
        + if scenario.encoder.is_some() {
            KEYFRAME_INTERVAL
        } else {
            Duration::ZERO
        };
    let mut result = run_result(scenario, duration, limit);
    result.profile = profile.map(String::from);
    let mut events = Vec::new();
    if let Err(e) = stream(
        scenario,
        duration,
        seed,
        limit,
        discovery,
        link_mbps,
        out,
        &mut result,
        &mut events,
        profile,
    ) {
        result.error = Some(e);
    }
    for fault in ALL.into_iter().chain([Fault::Combined]) {
        let of: Vec<&Event> = events.iter().filter(|e| e.fault == fault).collect();
        if of.is_empty() {
            continue;
        }
        result.faults.push(FaultSummary {
            fault,
            fired: of.len() as u64,
            recovery_ms: Percentiles::of(of.iter().filter_map(|e| e.recovery_ms).collect()),
            failed: of.iter().filter(|e| !e.ok).count() as u64,
        });
    }
    result.failures = events.into_iter().filter(|e| !e.ok).collect();
    result.checks = checks(&result, seed);
    result
}

/// The faults a scenario can take.
fn faults_for(scenario: &Scenario) -> Vec<Fault> {
    ALL.into_iter()
        .filter(|f| *f != Fault::PixelFormat || scenario.encoder.is_none())
        .collect()
}

/// The sizes [`Fault::Resolution`] changes the picture between.
fn sizes(scenario: &Scenario) -> [(u32, u32); 3] {
    [(scenario.width, scenario.height), (1280, 720), (960, 540)]
}

/// The pixel formats [`Fault::PixelFormat`] changes it between.
const FORMATS: [PixelFormat; 3] = [PixelFormat::Nv12, PixelFormat::I420, PixelFormat::Bgra];

/// The largest picture the faults can switch to in each pixel format, but
/// for the scenario's own picture. The engine's frame pools and codec
/// buffers grow to the largest picture they have held and stay that size
/// (BGRA is 8/3 of NV12), so the warm-up shows these before memory is
/// measured: what the run adds after that, it should give back.
fn largest_pictures(scenario: &Scenario) -> Vec<Picture> {
    let (width, height) = sizes(scenario)
        .into_iter()
        .max_by_key(|(width, height)| width * height)
        .expect("there are sizes");
    let formats: &[PixelFormat] = if faults_for(scenario).contains(&Fault::PixelFormat) {
        &FORMATS
    } else {
        &[scenario.format]
    };
    let own = Picture {
        format: scenario.format,
        width: scenario.width,
        height: scenario.height,
    };
    formats
        .iter()
        .map(|&format| Picture {
            format,
            width,
            height,
        })
        .filter(|picture| *picture != own)
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn stream(
    scenario: &Scenario,
    duration: Duration,
    seed: u64,
    limit: Duration,
    discovery: &Arc<Discovery>,
    link_mbps: Option<f64>,
    out: &Path,
    result: &mut ScenarioChaos,
    events: &mut Vec<Event>,
    profile: Option<&str>,
) -> Result<(), String> {
    let log_path = out.join(format!("chaos-{}.jsonl", scenario.name));
    let mut log =
        std::fs::File::create(&log_path).map_err(|e| format!("{}: {e}", log_path.display()))?;
    let mut rng = Rng::new(seed);
    // A named, single-link experiment should not be affected by an
    // unrelated mDNS route appearing on the host midway through the run.
    let paths = matches!(
        profile,
        None | Some(
            "overlap"
                | "overnight-stream"
                | "router-restart"
                | "path-flapping"
                | "failover-under-load"
        )
    );
    let mut live = Live::start(
        scenario,
        discovery,
        Some(link_mbps.unwrap_or(live::CHAOS_LINK_MBPS)),
        paths,
        false,
    )?;
    let link = live.faults.clone().expect("chaos runs over a link");
    result.drift_ppm = if rng.next_u64() & 1 == 0 {
        DRIFT_PPM
    } else {
        -DRIFT_PPM
    };
    link.set_drift_ppm(result.drift_ppm);
    live.wait_connected(Duration::from_secs(10))?;
    let warm = Instant::now() + WARM_UP;
    let own = live.picture;
    for picture in largest_pictures(scenario) {
        live.set_picture(picture)?;
        live.tick(Instant::now() + FILL);
    }
    live.set_picture(own)?;
    live.forget_other_patterns();
    live.tick(warm);
    add(&mut result.totals, &live.sink.take_window());
    result.heap_after_warm_up_mib = live::heap_bytes().map(mib);
    result.rss_after_warm_up_mib = live::rss_bytes().map(mib);

    let begin = Instant::now();
    let end = begin + duration.saturating_sub(WARM_UP + QUIET_END);
    let mut available = faults_for(scenario);
    if live.paths().len() < 2 {
        available.retain(|f| *f != Fault::PathDies);
    }
    let sizes = sizes(scenario);
    let mut n = 0;
    while Instant::now() < end {
        if profile.is_none() {
            live.tick(Instant::now() + Duration::from_secs_f64(rng.range(GAP_S)));
        }
        if Instant::now() >= end {
            break;
        }
        n += 1;
        let fault = if profile.is_some() {
            Fault::Combined
        } else {
            rng.pick(&available)
        };
        let at_s = live.elapsed().as_secs_f64();
        // How long recovery took, and its limit, for a fault that measures
        // it while it lasts.
        let mut during = None;
        let mut buffered_ok = true;
        let detail = match fault {
            Fault::Combined if profile == Some("idle-to-motion") => {
                live.still = true;
                // The image stays still but the frame stamp keeps moving.
                // Keep checking delivery throughout a long idle period.
                while Instant::now() + QUIET_END < end {
                    steady(&mut live, result);
                }
                live.tick(end);
                live.still = false;
                live.tick(Instant::now() + Duration::from_secs(2));
                "idle-to-motion".into()
            }
            Fault::Combined => crate::profiles::burst(&mut live, profile.unwrap(), &mut rng)?,

            Fault::LinkCut => {
                link.cut();
                "mid-message".to_string()
            }
            Fault::LinkStall => {
                let d = Duration::from_secs_f64(rng.range((0.2, 2.0)));
                link.stall(d);
                live.tick(Instant::now() + d);
                format!("{} ms", d.as_millis())
            }
            Fault::LinkSlow => {
                let d = Duration::from_secs_f64(rng.range((2.0, 5.0)));
                link.set_rate_share(0.3);
                live.tick(Instant::now() + d);
                link.set_rate_share(1.0);
                format!("30 % for {:.1} s", d.as_secs_f64())
            }
            Fault::ReceiverRestart => {
                live.restart_receiver()?;
                String::new()
            }
            Fault::SenderRestart => {
                live.restart_sender()?;
                String::new()
            }
            Fault::Resolution => {
                let current = (live.picture.width, live.picture.height);
                let others: Vec<_> = sizes.iter().copied().filter(|s| *s != current).collect();
                let (width, height) = rng.pick(&others);
                live.set_picture(Picture {
                    width,
                    height,
                    ..live.picture
                })?;
                format!("{}×{} → {width}×{height}", current.0, current.1)
            }
            Fault::PixelFormat => {
                let current = live.picture.format;
                let others: Vec<_> = FORMATS.iter().copied().filter(|f| *f != current).collect();
                let format = rng.pick(&others);
                live.set_picture(Picture {
                    format,
                    ..live.picture
                })?;
                format!("{current:?} → {format:?}")
            }
            Fault::TimestampRestart => {
                // The engine's clock starts at 1 s, so early in a run a
                // jump stops short of zero: OBS never sends timestamps
                // that saturate there.
                let headroom = live.now_ns() as f64 / 1e9 - 1.0;
                let jump = rng.range((10.0, 30.0)).min(headroom);
                if live.video_offset_ns == 0 {
                    live.video_offset_ns = -(jump * 1e9) as i64;
                    format!("back {jump:.1} s")
                } else {
                    let back = -live.video_offset_ns as f64 / 1e9;
                    live.video_offset_ns = 0;
                    format!("forward {back:.1} s, to the clock")
                }
            }
            Fault::TimestampJitter => {
                live.jitter_ns = 2_000_000;
                live.tick(Instant::now() + Duration::from_secs(3));
                live.jitter_ns = 0;
                "±2 ms for 3 s".to_string()
            }
            Fault::AudioBuffer => {
                let blocks = rng.pick(&[2, 4, 6, 10]);
                live.audio_delay = Duration::from_nanos(crate::audio::offset_ns(blocks));
                let ms = live.audio_delay.as_millis();
                // Check the final second before flushing too. Otherwise
                // the flush alone could count as successful recovery.
                live.tick(Instant::now() + Duration::from_secs(2));
                live.sink.watch(live.now_ns());
                live.tick(Instant::now() + Duration::from_secs(1));
                buffered_ok = live.sink.watched().is_some();
                live.audio_delay = Duration::ZERO;
                format!("{ms} ms for 3 s, then flush")
            }
            Fault::PathDies => {
                let d = Duration::from_secs_f64(rng.range((2.0, 6.0)));
                let (detail, recovery_ms) = path_dies(&mut live, d);
                during = Some((recovery_ms, FAILOVER_LIMIT));
                detail
            }
        };
        let (recovery_ms, limit) = match during {
            Some(during) => during,
            // Recovery requires fresh video and continuous audio.
            None => (fresh_media(&mut live, limit), limit),
        };
        let window = live.sink.take_window();
        add(&mut result.totals, &window);
        let mut violations = violations(&window, u64::from(detail == "sleep-wake"));
        if !buffered_ok {
            violations.push("no fresh audio/video pair while the sender buffered audio".into());
        }
        match recovery_ms {
            None => violations.push(format!(
                "no fresh audio/video pair within {} s",
                (limit + OVERTIME).as_secs()
            )),
            Some(ms) if ms > limit.as_secs_f64() * 1e3 => violations.push(format!(
                "recovered in {ms:.0} ms, over the {} ms limit",
                limit.as_millis()
            )),
            Some(_) => {}
        }
        let event = Event {
            n,
            at_s,
            fault,
            detail,
            recovery_ms,
            ok: violations.is_empty(),
            violations,
        };
        if !event.ok {
            eprintln!(
                "harness: chaos {} fault {n} at {at_s:.1} s ({fault:?} {}) FAILED: {} (seed {seed})",
                scenario.name,
                event.detail,
                event.violations.join("; ")
            );
        }
        serde_json::to_writer(&mut log, &event).map_err(|e| e.to_string())?;
        writeln!(log)
            .and_then(|_| log.flush())
            .map_err(|e| e.to_string())?;
        events.push(event);
        if let Some(name) = profile {
            if !matches!(name, "overlap" | "overnight-stream") {
                break;
            }
            let windows = if name == "overnight-stream" { 7 } else { 1 };
            for _ in 0..windows {
                if Instant::now() + QUIET_END >= end {
                    break;
                }
                steady(&mut live, result);
            }
            if Instant::now() + QUIET_END >= end {
                break;
            }
        }
    }

    // Back to the scenario's own picture and clock, then a quiet spell, so
    // memory is measured where it was measured after warming up.
    let restoring = live.picture != own || live.video_offset_ns != 0;
    live.set_picture(own)?;
    live.video_offset_ns = 0;
    live.forget_other_patterns();
    if restoring {
        // Returning from e.g. a high-bandwidth alpha scene to NV12 is
        // itself a format change. Time its recovery just like the others.
        result.restore_ms = Some(
            fresh_media(&mut live, limit)
                .ok_or("no fresh audio and video after restoring the original format and clock")?,
        );
    }
    steady(&mut live, result);
    result.seconds = live.elapsed().as_secs_f64();
    result.totals.connections = live.sink.connections();
    result.heap_end_mib = live::heap_bytes().map(mib);
    result.rss_end_mib = live::rss_bytes().map(mib);
    Ok(())
}

fn fresh_media(live: &mut Live, limit: Duration) -> Option<f64> {
    let from = Instant::now();
    // Packets captured after the fault can still sit hundreds of
    // milliseconds behind a draining TCP backlog.
    live.sink.watch_with_age(live.now_ns(), 150_000_000);
    let give_up = from + limit + OVERTIME;
    while live.sink.watched().is_none() && Instant::now() < give_up {
        live.tick(Instant::now() + Duration::from_millis(10));
    }
    live.sink
        .watched()
        .map(|at| at.saturating_duration_since(from).as_secs_f64() * 1e3)
}

fn steady(live: &mut Live, r: &mut ScenarioChaos) {
    add(&mut r.totals, &live.sink.take_window());
    let connections = live.sink.connections();
    let route = live.sink.connected_to().map(|a| a.port());
    let start = Instant::now();
    live.tick(start + QUIET_END);
    let window = live.sink.take_window();
    let end = Instant::now();
    r.quiet_windows += 1;
    let audio = window.audio_arrivals.worst(start, end).as_secs_f64() * 1000.;
    let video = window.video_arrivals.worst(start, end).as_secs_f64() * 1000.;
    let age = window
        .latency_ms
        .iter()
        .copied()
        .fold(window.max_audio_age_ms, f64::max);
    r.quiet_audio_gap_ms = r.quiet_audio_gap_ms.max(audio);
    r.quiet_video_gap_ms = r.quiet_video_gap_ms.max(video);
    r.quiet_audio_missing += window.audio_gaps;
    r.quiet_max_age_ms = r.quiet_max_age_ms.max(age);
    if audio.max(video).max(age) > 250. || window.audio_gaps != 0 {
        eprintln!(
            "harness: quiet window {} ending at {:.2}s, gaps audio {audio:.1} ms, video {video:.1} ms, age {age:.1} ms, {} missing, connection {connections} -> {}, relay {route:?} -> {:?}",
            r.quiet_windows,
            live.elapsed().as_secs_f64(),
            window.audio_gaps,
            live.sink.connections(),
            live.sink.connected_to().map(|a| a.port())
        );
    }
    add(&mut r.totals, &window);
}

/// Silences the path the receiver is on for `d`, measuring how soon a
/// frame pushed after that is shown (over the other path) and when the
/// sender lets the old connection go. Returns the detail and the recovery.
fn path_dies(live: &mut Live, d: Duration) -> (String, Option<f64>) {
    let killed = Instant::now();
    let Some(port) = live.silence_path_in_use() else {
        return ("the receiver was not connected".into(), None);
    };
    live.sink.watch(live.now_ns());
    let give_up = killed + FAILOVER_LIMIT + OVERTIME;
    while live.sink.watched().is_none() && Instant::now() < give_up {
        live.tick(Instant::now() + Duration::from_millis(10));
    }
    let recovery_ms = live
        .sink
        .watched()
        .map(|at| at.saturating_duration_since(killed).as_secs_f64() * 1e3);
    // The sender serves the new connection beside the old one, which ends
    // on its write timeout.
    let mut old_gone = None;
    while Instant::now() < killed + d {
        if old_gone.is_none() && recovery_ms.is_some() && live.sender_receivers() <= 1 {
            old_gone = Some(killed.elapsed());
        }
        live.tick(Instant::now() + Duration::from_millis(10));
    }
    live.revive_paths();
    let old = old_gone.map_or("after the path came back".into(), |at| {
        format!("{:.1} s in", at.as_secs_f64())
    });
    (
        format!(
            "path at port {port} silent {} ms; the sender's old connection ended {old}",
            d.as_millis()
        ),
        recovery_ms,
    )
}

fn checks(r: &ScenarioChaos, seed: u64) -> Vec<Check> {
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
        check("runs", false, format!("{e} (seed {seed})"));
    }
    let fired: u64 = r.faults.iter().map(|f| f.fired).sum();
    let late: u64 = r
        .failures
        .iter()
        .filter(|e| {
            e.violations
                .iter()
                .any(|v| v.contains("fresh") || v.contains("limit"))
        })
        .count() as u64;
    check(
        "the stream recovers from every fault in time",
        fired > 0 && r.failures.is_empty(),
        format!(
            "{fired} faults, {} failed, {late} not recovered within {:.0} ms",
            r.failures.len(),
            r.recovery_limit_ms
        ),
    );
    check(
        "frames shown in order within a connection, once, never while disconnected",
        t.reordered == 0 && t.repeated == 0 && t.shown_disconnected == 0 && t.unreadable == 0,
        format!(
            "{} reordered, {} repeated, {} while disconnected, {} unreadable; {} connections",
            t.reordered, t.repeated, t.shown_disconnected, t.unreadable, t.connections
        ),
    );
    check(
        "frames match the captured dimensions, range and alpha",
        t.wrong_picture == 0,
        format!("{} mismatches", t.wrong_picture),
    );
    let expected = u64::from(r.profile.as_deref() == Some("sleep-wake"));
    check(
        "the picture clears once per outage longer than the hold",
        t.cleared == expected,
        format!(
            "{} blank(s), expected {expected} with a {} s hold",
            t.cleared,
            crate::live::RECEIVER_HOLD.as_secs()
        ),
    );
    check(
        "audio that arrives is sample-exact and in order",
        t.audio_packets > 0
            && t.audio_damaged == 0
            && t.audio_unreadable == 0
            && t.audio_reordered == 0,
        format!(
            "{} packets, {} damaged, {} unreadable, {} reordered or repeated ({} missing across faults)",
            t.audio_packets, t.audio_damaged, t.audio_unreadable, t.audio_reordered, t.audio_gaps
        ),
    );
    if let Some(ms) = r.restore_ms {
        check(
            "original format and clock recover in time",
            ms <= r.recovery_limit_ms,
            format!("{ms:.0} ms, limit {:.0} ms", r.recovery_limit_ms),
        );
    }
    check(
        "sustained recovery for ten seconds",
        r.quiet_windows > 0
            && r.quiet_audio_gap_ms <= 250.
            && r.quiet_video_gap_ms <= 250.
            && r.quiet_audio_missing == 0
            && r.quiet_max_age_ms <= 250.,
        format!(
            "{} windows, worst audio gap {:.1} ms, video gap {:.1} ms, media age {:.1} ms, {} missing audio packets",
            r.quiet_windows,
            r.quiet_audio_gap_ms,
            r.quiet_video_gap_ms,
            r.quiet_max_age_ms,
            r.quiet_audio_missing
        ),
    );
    // Resident memory is judged only where the heap in use is not known:
    // it does not fall when memory is freed, so it counts a fault's
    // backlog long after the fault.
    let resident = r.rss_after_warm_up_mib.zip(r.rss_end_mib);
    let (measured, also) = match r.heap_after_warm_up_mib.zip(r.heap_end_mib) {
        Some(heap) => (
            Some(("heap in use", heap)),
            resident.map_or(String::new(), |(base, end)| {
                format!("; resident {base:.0} MiB, then {end:.0} MiB")
            }),
        ),
        None => (resident.map(|r| ("resident", r)), String::new()),
    };
    match measured {
        Some((what, (base, end))) => check(
            "memory returns to its baseline",
            end <= base + MEMORY_RETURN_LIMIT_MIB,
            format!(
                "{what} {base:.0} MiB after warm-up, {end:.0} MiB at the end (limit +{MEMORY_RETURN_LIMIT_MIB} MiB){also}"
            ),
        ),
        None => check(
            "memory returns to its baseline",
            true,
            "not measured on this system".into(),
        ),
    }
    checks
}

pub fn summary_markdown(r: &ChaosReport) -> String {
    let mut s = format!(
        "## Chaos: seed {}\n\n{} · commit {} · {} busy core(s) · link {} Mbit/s\n",
        r.seed,
        std::env::consts::OS,
        r.commit.as_deref().unwrap_or("?"),
        r.busy_cores,
        r.link_mbps
    );
    for c in &r.scenarios {
        let t = &c.totals;
        s += &format!(
            "\n### {} for {}\n\n{} · sender clock {:+} ppm. Recovery limit {:.0} ms.\n\n",
            c.scenario.name,
            crate::report::human_duration(c.seconds),
            c.scenario.encoder_setting(),
            c.drift_ppm,
            c.recovery_limit_ms
        );
        if let Some(name) = &c.profile {
            s += &format!("Profile `{name}`\n\n");
        }
        s += &crate::report::checks_markdown(&c.checks);
        s += "\n| Fault | Fired | Recovery p50 ms | Recovery max ms | Failed |\n|---|---|---|---|---|\n";
        for f in &c.faults {
            s += &format!(
                "| {:?} | {} | {:.0} | {:.0} | {} |\n",
                f.fault, f.fired, f.recovery_ms.p50, f.recovery_ms.max, f.failed
            );
        }
        s += &format!(
            "\nFrames {} pushed, {} shown, {} lost around faults; audio {} packets, {} missing around faults; {} connections; clock offset error up to {:.2} ms.\n",
            t.pushed,
            t.shown,
            t.lost,
            t.audio_packets,
            t.audio_gaps,
            t.connections,
            t.clock_offset_max_abs_ms
        );
        for e in c.failures.iter().take(20) {
            s += &format!(
                "- FAILED fault {} at {:.1} s, {:?} {}: {} (seed {})\n",
                e.n,
                e.at_s,
                e.fault,
                e.detail,
                e.violations.join("; "),
                r.seed
            );
        }
        if c.failures.len() > 20 {
            s += &format!("- … {} more in report.json\n", c.failures.len() - 20);
        }
    }
    s += "\nEvery fault is in `chaos-<scenario>.jsonl`.\n";
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seed_replays_the_same_faults() {
        let draw = |seed| {
            let mut rng = Rng::new(seed);
            (0..50).map(|_| rng.pick(&ALL)).collect::<Vec<_>>()
        };
        assert_eq!(draw(7), draw(7));
        assert_ne!(draw(7), draw(8));
        let all_fire = draw(7);
        assert!(ALL.iter().all(|f| all_fire.contains(f)));
    }

    #[test]
    fn a_fresh_pair_does_not_cover_a_silent_tail() {
        let start = Instant::now();
        let mut arrivals = live::Arrivals::default();
        arrivals.record(start + Duration::from_millis(10));
        arrivals.record(start + Duration::from_millis(60));
        let mut r = run_result(&game(), QUIET_END, RECOVERY_LIMIT);
        r.quiet_windows = 1;
        r.quiet_audio_gap_ms = arrivals.worst(start, start + QUIET_END).as_secs_f64() * 1000.;
        assert!(
            checks(&r, 7)
                .iter()
                .any(|c| c.name.starts_with("sustained") && !c.ok)
        );
    }

    fn game() -> Scenario {
        let all = crate::scenario::all();
        let game = all.iter().find(|s| s.name == "game-1080p60");
        game.expect("the default chaos scenario").clone()
    }

    #[test]
    fn the_warm_up_shows_each_format_the_faults_switch_to_at_the_largest_size() {
        let picture = |format, width, height| Picture {
            format,
            width,
            height,
        };
        assert_eq!(
            largest_pictures(&game()),
            [
                picture(PixelFormat::I420, 1920, 1080),
                picture(PixelFormat::Bgra, 1920, 1080)
            ]
        );
        // An encoder keeps its format, and 1080p is the largest size.
        let encoded = Scenario {
            encoder: Some(crate::scenario::Encoder {
                name: "h264_videotoolbox",
                mbps: 100,
                options: &[],
            }),
            ..game()
        };
        assert_eq!(largest_pictures(&encoded), []);
        // The faults take a smaller picture up to 1280×720.
        let small = Scenario {
            width: 640,
            height: 360,
            ..encoded
        };
        assert_eq!(
            largest_pictures(&small),
            [picture(PixelFormat::Nv12, 1280, 720)]
        );
    }

    /// The memory check of a run that measured these, in MiB after warm-up
    /// and at the end.
    fn memory_check(heap: Option<(f64, f64)>, resident: Option<(f64, f64)>) -> Check {
        let mut result = run_result(&game(), Duration::from_secs(60), RECOVERY_LIMIT);
        result.heap_after_warm_up_mib = heap.map(|h| h.0);
        result.heap_end_mib = heap.map(|h| h.1);
        result.rss_after_warm_up_mib = resident.map(|r| r.0);
        result.rss_end_mib = resident.map(|r| r.1);
        let checks = checks(&result, 7);
        let memory = checks.iter().find(|c| c.name.starts_with("memory"));
        memory.expect("a memory check").clone()
    }

    #[test]
    fn memory_is_judged_by_the_heap_in_use_where_it_is_known() {
        // Seed 7 as measured: memory freed after a fault stays resident.
        let freed = memory_check(Some((52.0, 53.0)), Some((58.0, 180.0)));
        assert!(freed.ok, "{}", freed.detail);
        assert!(freed.detail.contains("resident 58 MiB, then 180 MiB"));
        let leaked = memory_check(Some((52.0, 101.0)), Some((58.0, 60.0)));
        assert!(!leaked.ok, "{}", leaked.detail);
        // Without the heap in use, resident memory is all there is.
        assert!(!memory_check(None, Some((58.0, 180.0))).ok);
        assert!(memory_check(None, Some((58.0, 101.0))).ok);
        assert!(memory_check(None, None).ok);
    }
}

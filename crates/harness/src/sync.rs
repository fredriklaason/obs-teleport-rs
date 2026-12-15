//! `--sync <duration>`: does an audio-only connection keep time with the
//! video connection beside it?
//!
//! One sender streams the game scene at 1440p60 with audio on track 1. Two
//! receivers connect to it through the `--link` relay (default 940 Mbit/s,
//! gigabit Ethernet): a video receiver playing track 1, and an audio-only
//! receiver playing track 1 too. Each maps the sender's timestamps to its
//! own clock with its own estimate (`proto::clock::ClockEstimator`), so the
//! same packet can be stamped differently by the two. The video
//! connection's pongs queue behind video on the link and the audio-only
//! one's do not, which is the asymmetry that could skew one estimate. The
//! difference is what an OBS mixer fader of the audio-only source would be
//! off from the video source's picture.
//!
//! Pass: every packet after the first 8 s (the estimators' window) is
//! stamped within 1 ms (48 samples) by both, and within 1 ms of the truth:
//! sender and receivers share this process's clock, so a packet's right
//! local stamp is its capture time.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine::media::{FrameRef, PixelFormat};
use engine::proto::{Codec, ColorInfo, Transfer};
use engine::{
    AudioFrame, AudioWanted, Discovery, FrameSink, Receiver, ReceiverConfig, Sender, SenderConfig,
    Status, Target,
};

use crate::audio;
use crate::pattern::{Pattern, Scene};
use crate::scenario::Check;

/// The link both connections cross unless `--link` says otherwise.
pub const SYNC_LINK_MBPS: f64 = 940.0;
/// Packets before this are left out: each estimator fills its window first.
const SETTLE: Duration = Duration::from_secs(8);
/// What one millisecond of offset would be at 48 kHz.
const LIMIT_US: f64 = 1_000.0;

#[derive(serde::Serialize)]
pub struct SyncReport {
    pub mode: &'static str,
    pub commit: Option<String>,
    pub seconds: f64,
    pub link_mbps: f64,
    /// Packets both receivers stamped after [`SETTLE`].
    pub compared: usize,
    /// Video receiver's stamp minus the audio-only receiver's, in µs.
    pub offset_us_p50: f64,
    pub offset_us_p95: f64,
    pub offset_us_max_abs: f64,
    /// The largest |offset| in each 10 s after [`SETTLE`], to see drift.
    pub offset_us_max_abs_per_10s: Vec<f64>,
    /// Each receiver's largest |stamp − capture time| after [`SETTLE`], µs.
    pub video_error_us_max: f64,
    pub audio_error_us_max: f64,
    pub video_frames_shown: u64,
    pub checks: Vec<Check>,
    pub error: Option<String>,
}

/// Records the local stamp of each audio packet by its index.
#[derive(Default)]
struct Stamps {
    packets: Mutex<HashMap<u64, u64>>,
    frames: Mutex<u64>,
    connected: AtomicBool,
}

impl FrameSink for Stamps {
    fn video(&self, _: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {
        *self.frames.lock().unwrap() += 1;
    }
    fn audio(&self, frame: &AudioFrame<'_>) {
        if let audio::Received::Intact(n) = audio::read(frame) {
            self.packets.lock().unwrap().insert(n, frame.timestamp_ns);
        }
    }
    fn clear(&self) {}
    fn status(&self, status: &Status) {
        self.connected.store(
            matches!(status, Status::Connected { .. }),
            Ordering::Release,
        );
    }
}

fn receiver(
    discovery: &Arc<Discovery>,
    port: u16,
    sink: Arc<Stamps>,
    video: bool,
) -> Result<Receiver, String> {
    Receiver::start(
        ReceiverConfig {
            id: format!("harness-sync-{video}"),
            name: if video { "sync video" } else { "sync audio" }.into(),
            target: Target::Manual(format!("127.0.0.1:{port}")),
            bind: None,
            pairing: None,
            video,
            audio: if video {
                AudioWanted::Track(0)
            } else {
                AudioWanted::Only(0)
            },
            hold: crate::live::RECEIVER_HOLD,
        },
        sink,
        discovery.clone(),
    )
    .map_err(|e| format!("receiver: {e}"))
}

pub fn run(
    duration: Duration,
    discovery: &Arc<Discovery>,
    link_mbps: Option<f64>,
    commit: Option<String>,
) -> SyncReport {
    let link_mbps = link_mbps.unwrap_or(SYNC_LINK_MBPS);
    let mut report = SyncReport {
        mode: "sync",
        commit,
        seconds: duration.as_secs_f64(),
        link_mbps,
        compared: 0,
        offset_us_p50: 0.0,
        offset_us_p95: 0.0,
        offset_us_max_abs: 0.0,
        offset_us_max_abs_per_10s: Vec::new(),
        video_error_us_max: 0.0,
        audio_error_us_max: 0.0,
        video_frames_shown: 0,
        checks: Vec::new(),
        error: None,
    };
    if let Err(e) = measure(duration, discovery, link_mbps, &mut report) {
        report.error = Some(e);
    }
    report
}

fn measure(
    duration: Duration,
    discovery: &Arc<Discovery>,
    link_mbps: f64,
    report: &mut SyncReport,
) -> Result<(), String> {
    let sender = Sender::start(
        SenderConfig {
            id: "harness-sync".into(),
            name: "harness sync".into(),
            port: 0,
            bind: None,
            pairing: None,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 1,
            tile_tolerance: Default::default(),
        },
        discovery,
        |_| {},
    )
    .map_err(|e| format!("sender: {e}"))?;
    let link = crate::link::Link::start(([127, 0, 0, 1], sender.port()).into(), link_mbps)
        .map_err(|e| format!("link: {e}"))?;
    let (video, audio_only) = (Arc::new(Stamps::default()), Arc::new(Stamps::default()));
    let _video_receiver = receiver(discovery, link.port(), video.clone(), true)?;
    let _audio_receiver = receiver(discovery, link.port(), audio_only.clone(), false)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(video.connected.load(Ordering::Acquire) && audio_only.connected.load(Ordering::Acquire))
    {
        if Instant::now() > deadline {
            return Err("the receivers never connected".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let listed: Vec<bool> = sender.receivers().iter().map(|r| r.video).collect();
    if listed.iter().filter(|&&v| v).count() != 1 || listed.len() != 2 {
        return Err(format!(
            "the sender lists receivers taking video as {listed:?}"
        ));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    let t0 = engine::clock::now();
    let sender = Arc::new(sender);
    let audio_thread = {
        let (sender, stop) = (sender.clone(), stop.clone());
        std::thread::spawn(move || audio::send(&sender, start, t0, &stop))
    };
    let mut pattern = Pattern::new(Scene::Game, PixelFormat::Nv12, 2560, 1440);
    let color = crate::scenario::color();
    let interval = Duration::from_nanos(16_666_667);
    let mut index = 0u64;
    while start.elapsed() < duration {
        std::thread::sleep(
            (start + interval * index as u32).saturating_duration_since(Instant::now()),
        );
        let frame = pattern.frame(index);
        sender.push_video(&frame, engine::clock::now(), &color);
        index += 1;
    }
    stop.store(true, Ordering::Release);
    let _ = audio_thread.join();
    std::thread::sleep(Duration::from_millis(500));

    report.video_frames_shown = *video.frames.lock().unwrap();
    let a = video.packets.lock().unwrap();
    let b = audio_only.packets.lock().unwrap();
    let first = SETTLE.as_nanos() as u64;
    let error = |stamps: &HashMap<u64, u64>| {
        stamps
            .iter()
            .filter(|(n, _)| audio::offset_ns(**n) >= first)
            .map(|(n, t)| {
                (*t as i64 - (t0 + audio::offset_ns(*n)) as i64).unsigned_abs() as f64 / 1e3
            })
            .fold(0.0, f64::max)
    };
    report.video_error_us_max = error(&a);
    report.audio_error_us_max = error(&b);
    let mut offsets: Vec<(u64, f64)> = a
        .iter()
        .filter(|(n, _)| audio::offset_ns(**n) >= first)
        .filter_map(|(n, ta)| {
            b.get(n)
                .map(|tb| (*n, (*ta as i64 - *tb as i64) as f64 / 1e3))
        })
        .collect();
    offsets.sort_by_key(|(n, _)| *n);
    report.compared = offsets.len();
    if offsets.is_empty() {
        return Err("no audio packet reached both receivers after the first 8 s".into());
    }
    let mut sorted: Vec<f64> = offsets.iter().map(|(_, o)| *o).collect();
    sorted.sort_by(f64::total_cmp);
    let pct = |p: f64| sorted[((sorted.len() - 1) as f64 * p).round() as usize];
    report.offset_us_p50 = pct(0.5);
    report.offset_us_p95 = pct(0.95);
    report.offset_us_max_abs = sorted.iter().fold(0.0, |m: f64, o| m.max(o.abs()));
    let mut per_10s: Vec<f64> = Vec::new();
    for (n, offset) in &offsets {
        let bucket = ((audio::offset_ns(*n) - first) / 10_000_000_000) as usize;
        if per_10s.len() <= bucket {
            per_10s.resize(bucket + 1, 0.0);
        }
        per_10s[bucket] = per_10s[bucket].max(offset.abs());
    }
    report.offset_us_max_abs_per_10s = per_10s;

    let sent = (duration.saturating_sub(SETTLE).as_nanos() / audio::offset_ns(1) as u128) as usize;
    report.checks = vec![
        Check {
            name: "both receivers stamp the same packet within 1 ms".into(),
            ok: report.offset_us_max_abs < LIMIT_US,
            detail: format!(
                "largest difference {:.0} µs over {} packets",
                report.offset_us_max_abs, report.compared
            ),
        },
        Check {
            name: "both receivers got nearly every packet".into(),
            ok: report.compared * 100 >= sent * 99,
            detail: format!("{} of about {sent}", report.compared),
        },
        Check {
            name: "both stamp audio within 1 ms of its capture time".into(),
            ok: report.video_error_us_max.max(report.audio_error_us_max) < LIMIT_US,
            detail: format!(
                "video receiver {:.0} µs, audio-only receiver {:.0} µs",
                report.video_error_us_max, report.audio_error_us_max
            ),
        },
        Check {
            name: "the video receiver shows video".into(),
            ok: report.video_frames_shown > 0,
            detail: format!("{} frames", report.video_frames_shown),
        },
    ];
    Ok(())
}

pub fn summary_markdown(report: &SyncReport) -> String {
    let mut out = format!(
        "## Audio-only sync ({:.0} s over a {:.0} Mbit/s link)\n\n",
        report.seconds, report.link_mbps
    );
    if let Some(e) = &report.error {
        out += &format!("Error: {e}\n");
        return out;
    }
    out += &format!(
        "Video receiver's stamp minus the audio-only receiver's, same packet, after the first 8 s: p50 {:.0} µs, p95 {:.0} µs, largest {:.0} µs over {} packets. Largest per 10 s: {}.\n\n",
        report.offset_us_p50,
        report.offset_us_p95,
        report.offset_us_max_abs,
        report.compared,
        report
            .offset_us_max_abs_per_10s
            .iter()
            .map(|o| format!("{o:.0}"))
            .collect::<Vec<_>>()
            .join(", "),
    );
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

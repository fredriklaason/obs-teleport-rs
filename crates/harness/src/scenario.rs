//! One scenario: a sender and a receiver on localhost, the test card pushed
//! at a fixed rate, and what arrived measured against what was sent.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use engine::media::encode::{EncodeConfig, Packet, VideoEncoder};
use engine::media::video::VideoCodec;
use engine::media::{FrameRef, OwnedFrame, PixelFormat};
use engine::proto::{Codec, ColorInfo, Transfer, VideoInfo};
use engine::{
    AudioFrame, Discovery, FrameSink, PairingCode, Receiver, ReceiverConfig, Sender, SenderConfig,
    Status, Target,
};
use serde::Serialize;

use crate::audio::{self, Received};
use crate::pattern::{self, Pattern, Rgba, Scene};

#[derive(Clone, Debug, Serialize)]
pub struct Scenario {
    pub name: &'static str,
    pub description: &'static str,
    pub scene: Scene,
    #[serde(serialize_with = "format_name")]
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub quality: u8,
    pub paired: bool,
    /// The receiving side takes this long per frame, like a machine that
    /// cannot decode or show the stream at full rate.
    pub slow_sink_ms: Option<u64>,
    /// A failure the project knows about: still reported as FAIL, but it
    /// does not fail `--check`. Remove it with the fix.
    pub known_issue: Option<&'static str>,
    /// Send H.264/HEVC from this encoder instead of JPEG.
    pub encoder: Option<Encoder>,
}

/// An FFmpeg encoder standing in for OBS's, with the plugin's settings:
/// constant bitrate, a keyframe every 2 s (the default Keyframe Interval),
/// no B-frames.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Encoder {
    /// FFmpeg's name, like `h264_videotoolbox`.
    pub name: &'static str,
    pub mbps: u32,
    /// Encoder-private options.
    pub options: &'static [(&'static str, &'static str)],
}

impl Encoder {
    pub fn codec(&self) -> (Codec, VideoCodec) {
        if self.name.starts_with("hevc") {
            (Codec::Hevc, VideoCodec::Hevc)
        } else {
            (Codec::H264, VideoCodec::H264)
        }
    }
}

fn format_name<S: serde::Serializer>(format: &PixelFormat, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&format!("{format:?}"))
}

impl Scenario {
    /// Only JPEG uses the quality slider. Hardware encoders have a bitrate.
    pub fn encoder_setting(&self) -> String {
        match &self.encoder {
            Some(e) => format!("{} Mbit/s configured", e.mbps),
            None => format!("JPEG quality {}", self.quality),
        }
    }

    pub fn expects_drops(&self) -> bool {
        self.slow_sink_ms.is_some()
    }

    /// Lowest colour PSNR that passes. The game scene's per-pixel grain
    /// costs PSNR without visible loss, so it passes lower.
    fn min_psnr_db(&self) -> f64 {
        match self.scene {
            Scene::Card => 35.0,
            Scene::Game => 34.0,
        }
    }
}

/// Every scenario, in report order.
pub fn all() -> Vec<Scenario> {
    let mut all = vec![
        Scenario {
            name: "jpeg-1080p60",
            description: "OBS's default output format, NV12 1080p60 in Open mode.",
            scene: Scene::Card,
            format: PixelFormat::Nv12,
            width: 1920,
            height: 1080,
            fps: 60,
            quality: 90,
            paired: false,
            slow_sink_ms: None,
            known_issue: None,
            encoder: None,
        },
        Scenario {
            name: "game-1080p60",
            description: "A fast pan over a game-like scene, NV12 1080p60 in Open mode.",
            scene: Scene::Game,
            format: PixelFormat::Nv12,
            width: 1920,
            height: 1080,
            fps: 60,
            quality: 90,
            paired: false,
            slow_sink_ms: None,
            known_issue: None,
            encoder: None,
        },
        Scenario {
            name: "jpeg-1440p60",
            description: "OBS's default output format at 1440p, NV12 2560×1440 at 60 fps in Open mode.",
            scene: Scene::Card,
            format: PixelFormat::Nv12,
            width: 2560,
            height: 1440,
            fps: 60,
            quality: 90,
            paired: false,
            slow_sink_ms: None,
            known_issue: None,
            encoder: None,
        },
        Scenario {
            name: "game-1440p60",
            description: "A fast pan over the game-like scene, NV12 2560×1440 at 60 fps in Open mode.",
            scene: Scene::Game,
            format: PixelFormat::Nv12,
            width: 2560,
            height: 1440,
            fps: 60,
            quality: 90,
            paired: false,
            slow_sink_ms: None,
            known_issue: None,
            encoder: None,
        },
        Scenario {
            name: "game-4k60",
            description: "The game-like scene in I420 3840×2160 at 60 fps.",
            scene: Scene::Game,
            format: PixelFormat::I420,
            width: 3840,
            height: 2160,
            fps: 60,
            quality: 90,
            paired: false,
            slow_sink_ms: None,
            known_issue: None,
            encoder: None,
        },
        Scenario {
            name: "jpeg-1080p60-paired",
            description: "The same, encrypted with a pairing code: the cost of Noise.",
            scene: Scene::Card,
            format: PixelFormat::Nv12,
            width: 1920,
            height: 1080,
            fps: 60,
            quality: 90,
            paired: true,
            slow_sink_ms: None,
            known_issue: None,
            encoder: None,
        },
        Scenario {
            name: "jpeg-4k30",
            description: "I420 3840×2160 at 30 fps: encode and decode throughput.",
            scene: Scene::Card,
            format: PixelFormat::I420,
            width: 3840,
            height: 2160,
            fps: 30,
            quality: 90,
            paired: false,
            slow_sink_ms: None,
            known_issue: None,
            encoder: None,
        },
        Scenario {
            name: "jpeg-4k60",
            description: "I420 3840×2160 at 60 fps: the most a single frame can cost.",
            scene: Scene::Card,
            format: PixelFormat::I420,
            width: 3840,
            height: 2160,
            fps: 60,
            quality: 90,
            paired: false,
            slow_sink_ms: None,
            known_issue: None,
            encoder: None,
        },
        Scenario {
            name: "jpeg-overlay-alpha",
            description: "BGRA 720p60 with a transparency ramp: the alpha path for overlays.",
            scene: Scene::Card,
            format: PixelFormat::Bgra,
            width: 1280,
            height: 720,
            fps: 60,
            quality: 90,
            paired: false,
            slow_sink_ms: None,
            known_issue: None,
            encoder: None,
        },
        Scenario {
            name: "slow-receiver",
            description: "720p60 to a receiver that can show only 25 fps: it must drop frames, not queue them.",
            scene: Scene::Card,
            format: PixelFormat::I420,
            width: 1280,
            height: 720,
            fps: 60,
            quality: 90,
            paired: false,
            slow_sink_ms: Some(40),
            known_issue: None,
            encoder: None,
        },
    ];
    if cfg!(target_os = "macos") {
        all.extend(videotoolbox());
    }
    all.extend(nvenc());
    all
}

/// Extra FFmpeg encoder options from `TELEPORT_HARNESS_ENCODER_OPTIONS`,
/// like `preset=p1,delay=0`, applied after a scenario's own: for trying
/// settings on a machine without rebuilding.
fn extra_encoder_options() -> Vec<(String, String)> {
    std::env::var("TELEPORT_HARNESS_ENCODER_OPTIONS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

/// NVIDIA's encoders through FFmpeg at 1440p, with the plugin's NVENC
/// settings in OBS (preset p2, ultra-low-latency tune, no lookahead, no
/// multipass, no B-frames) plus FFmpeg's zero-latency flags. Listed only
/// where they open: an NVIDIA GPU, and an FFmpeg with NVENC (OBS's on
/// Windows).
fn nvenc() -> Vec<Scenario> {
    const LOW_LATENCY: &[(&str, &str)] = &[
        ("preset", "p2"),
        ("tune", "ull"),
        ("zerolatency", "1"),
        ("delay", "0"),
        ("rc", "cbr"),
        ("rc-lookahead", "0"),
        ("multipass", "disabled"),
        // OBS's NVENC gives CBR a rate buffer of one second of bitrate
        // (plugins/obs-nvenc/nvenc.c, vbvBufferSize = bitrate). The harness
        // default of one frame caps each keyframe at a normal frame's size,
        // which made keyframes soft (30 dB) where the plugin's are not.
        ("bufsize", "100M"),
    ];
    [
        ("h264-nvenc-game-1440p60", "h264_nvenc", VideoCodec::H264, "H.264"),
        ("hevc-nvenc-game-1440p60", "hevc_nvenc", VideoCodec::Hevc, "HEVC"),
    ]
    .into_iter()
    .filter(|(_, encoder, codec, _)| engine::media::encode::usable(encoder, *codec))
    .map(|(name, encoder, _, label)| Scenario {
        name,
        description: match label {
            "H.264" => "NVENC H.264 at 100 Mbps CBR, ultra-low-latency tune, on the game scene at 2560×1440.",
            _ => "NVENC HEVC at 100 Mbps CBR, ultra-low-latency tune, on the game scene at 2560×1440.",
        },
        scene: Scene::Game,
        format: PixelFormat::Nv12,
        width: 2560,
        height: 1440,
        fps: 60,
        quality: 90,
        paired: false,
        slow_sink_ms: None,
        known_issue: None,
        encoder: Some(Encoder {
            name: encoder,
            mbps: 100,
            options: LOW_LATENCY,
        }),
    })
    .collect()
}

/// H.264 and HEVC from Apple's hardware encoder through FFmpeg, at the
/// plugin's default 100 Mbps. OBS's VideoToolbox encoder uses the same
/// hardware; FFmpeg's wrapper differs in buffering, so encode delay here is
/// an estimate of OBS's.
fn videotoolbox() -> Vec<Scenario> {
    // FFmpeg's `constant_bit_rate` fails to open on an M-series Mac with
    // OBS's FFmpeg 7; the bitrate is capped at the target instead.
    const REALTIME: &[(&str, &str)] = &[("realtime", "1")];
    let scenario = |name, description, scene, encoder| Scenario {
        name,
        description,
        scene,
        format: PixelFormat::Nv12,
        width: 1920,
        height: 1080,
        fps: 60,
        quality: 90,
        paired: false,
        slow_sink_ms: None,
        known_issue: None,
        encoder: Some(Encoder {
            name: encoder,
            mbps: 100,
            options: REALTIME,
        }),
    };
    vec![
        scenario(
            "h264-1080p60",
            "VideoToolbox H.264 capped at 100 Mbps, NV12 1080p60, the card scene.",
            Scene::Card,
            "h264_videotoolbox",
        ),
        scenario(
            "h264-game-1080p60",
            "VideoToolbox H.264 capped at 100 Mbps on the game scene's fast pan.",
            Scene::Game,
            "h264_videotoolbox",
        ),
        scenario(
            "hevc-game-1080p60",
            "VideoToolbox HEVC capped at 100 Mbps on the game scene's fast pan.",
            Scene::Game,
            "hevc_videotoolbox",
        ),
        Scenario {
            name: "hevc-game-1440p60",
            description: "VideoToolbox HEVC capped at 100 Mbps on the game scene at 2560×1440.",
            width: 2560,
            height: 1440,
            ..scenario("", "", Scene::Game, "hevc_videotoolbox")
        },
        Scenario {
            name: "h264-game-1440p60",
            description: "VideoToolbox H.264 capped at 100 Mbps on the game scene at 2560×1440.",
            width: 2560,
            height: 1440,
            ..scenario("", "", Scene::Game, "h264_videotoolbox")
        },
    ]
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Percentiles {
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
    pub mean: f64,
}

impl Percentiles {
    pub fn of(mut values: Vec<f64>) -> Self {
        if values.is_empty() {
            return Percentiles::default();
        }
        values.sort_by(f64::total_cmp);
        let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
        Percentiles {
            p50: at(0.5),
            p95: at(0.95),
            p99: at(0.99),
            max: values[values.len() - 1],
            mean: values.iter().sum::<f64>() / values.len() as f64,
        }
    }
}

/// The engine's own receiver statistics at the end of the run.
#[derive(Clone, Debug, Default, Serialize)]
pub struct EngineStats {
    pub transit_ms: f64,
    pub receive_ms: f64,
    pub decode_ms: f64,
    pub encode_ms: Option<f64>,
    pub mbit_per_s: f64,
    pub rtt_ms: Option<f64>,
    pub dropped_frames: u64,
    /// The link capacity the receiver's last report estimated, if any.
    pub link_estimate_mbps: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// A source frame and what arrived for it.
pub struct Sample {
    pub index: u32,
    pub source: Rgba,
    pub received: Rgba,
}

#[derive(Debug, Default, Serialize)]
pub struct Outcome {
    pub seconds: f64,
    pub sent: u64,
    pub received: u64,
    /// Frames whose stamp could not be read (damaged in transit).
    pub unreadable: u64,
    /// Frames that arrived after a later one.
    pub out_of_order: u64,
    /// Frames that arrived twice.
    pub repeated: u64,
    /// Frames sent after the first shown one but never shown: losses while
    /// streaming.
    pub missing: u64,
    /// Frames before the first shown one. A receiver that starts late (a
    /// hardware decoder's first decode builds its session) skips to the
    /// live picture; that costs start-up time, not smoothness.
    pub skipped_at_start: u64,
    /// First frame pushed to first frame shown.
    pub first_frame_ms: Option<f64>,
    pub sender_dropped: u64,
    pub fps_received: f64,
    /// Push to hand-off to the sink, same process clock.
    pub latency_ms: Percentiles,
    /// Time `push_video` blocks the caller (OBS's video thread).
    pub push_ms: Percentiles,
    pub engine: Option<EngineStats>,
    /// CPU time of the whole process over the run, in % of one core.
    pub cpu_percent: Option<f64>,
    pub encrypted: Option<bool>,
    /// PSNR of each sample's colour, and of its alpha when it has any.
    pub psnr_db: Vec<f64>,
    pub alpha_psnr_db: Vec<f64>,
    /// (seconds since the first push, latency ms), at most 1000 points.
    pub latency_series: Vec<[f64; 2]>,
    pub audio: AudioOutcome,
    pub checks: Vec<Check>,
    pub error: Option<String>,
}

/// The audio track, sent alongside the video (see `audio`).
#[derive(Debug, Default, Serialize)]
pub struct AudioOutcome {
    pub sent: u64,
    pub received: u64,
    /// Packets sent but never handed to the sink.
    pub missing: u64,
    pub out_of_order: u64,
    pub repeated: u64,
    /// Packets with any sample, the rate or the shape changed.
    pub damaged: u64,
    pub unreadable: u64,
    /// Push to hand-off to the sink, same process clock.
    pub latency_ms: Percentiles,
    /// Largest step between consecutive packets' timestamps, after mapping
    /// to the receiver's clock, beyond the packets' own spacing. OBS hears
    /// a step as a gap or overlap.
    pub max_timestamp_step_ms: f64,
}

struct AudioArrival {
    received: Received,
    /// Capture time mapped to the receiver's clock, and hand-off time.
    timestamp_ns: u64,
    at_ns: u64,
}

struct Arrival {
    index: Option<u32>,
    at: Instant,
    latency_ms: f64,
}

#[derive(Default)]
struct SinkState {
    arrivals: Vec<Arrival>,
    audio: Vec<AudioArrival>,
    /// Indices to keep a copy of; the first frame at or after each.
    wanted: Vec<u32>,
    /// Copied as they arrive and converted after the run, so sampling does
    /// not stall the receiver.
    samples: Vec<(u32, OwnedFrame)>,
    /// `--clip`: consecutive frames kept from `clip_from` on, up to
    /// `clip_len`, copied the same way.
    clip_from: u32,
    clip_len: usize,
    clip: Vec<OwnedFrame>,
    status: Option<Status>,
}

struct Sink {
    state: Mutex<SinkState>,
    changed: Condvar,
    slow: Option<Duration>,
}

impl FrameSink for Sink {
    fn video(&self, frame: &FrameRef<'_>, timestamp_ns: u64, _: &ColorInfo, _: Transfer) {
        let now = engine::clock::now();
        let at = Instant::now();
        let index = pattern::read_stamp(frame);
        {
            let mut state = self.state.lock().unwrap();
            state.arrivals.push(Arrival {
                index,
                at,
                latency_ms: now.saturating_sub(timestamp_ns) as f64 / 1e6,
            });
            if let Some(index) = index
                && state.wanted.first().is_some_and(|&w| index >= w)
            {
                state.wanted.remove(0);
                let mut copy = OwnedFrame::new();
                copy.copy_from(frame);
                state.samples.push((index, copy));
            }
            if let Some(index) = index
                && index >= state.clip_from
                && state.clip.len() < state.clip_len
            {
                let mut copy = OwnedFrame::new();
                copy.copy_from(frame);
                state.clip.push(copy);
            }
        }
        if let Some(slow) = self.slow {
            std::thread::sleep(slow);
        }
    }

    fn audio(&self, frame: &AudioFrame<'_>) {
        let at_ns = engine::clock::now();
        let received = audio::read(frame);
        self.state.lock().unwrap().audio.push(AudioArrival {
            received,
            timestamp_ns: frame.timestamp_ns,
            at_ns,
        });
    }

    fn clear(&self) {}

    fn status(&self, status: &Status) {
        self.state.lock().unwrap().status = Some(status.clone());
        self.changed.notify_all();
    }
}

/// Frames whose PSNR is measured: a quarter and three quarters in, and
/// between them the keyframe nearest the middle (keyframes come every 2 s,
/// as the plugin sends them), because a low-latency hardware encoder at a
/// constant bitrate can starve its keyframes and show a soft frame there.
fn sample_indices(total: u64, fps: u32) -> Vec<u32> {
    let gop = 2 * u64::from(fps).max(1);
    let keyframe = (total / 2 / gop).max(1) * gop;
    let mut wanted = vec![total / 4, keyframe.min(total - 1), total * 3 / 4];
    wanted.sort_unstable();
    wanted.dedup();
    wanted.into_iter().map(|i| i as u32).collect()
}

pub fn color() -> ColorInfo {
    // BT.709 limited, as OBS sends it; the receiver only passes it on.
    ColorInfo {
        matrix: [
            1.1644, 0.0, 1.7927, -0.9729, 1.1644, -0.2132, -0.5329, 0.3015, 1.1644, 2.1124, 0.0,
            -1.1334, 0.0, 0.0, 0.0, 1.0,
        ],
        range_min: [0.0627, 0.0627, 0.0627],
        range_max: [0.9216, 0.9412, 0.9412],
        full_range: false,
    }
}

/// CPU seconds this process has used.
fn cpu_seconds() -> Option<f64> {
    #[cfg(unix)]
    {
        // SAFETY: getrusage fills the struct we pass.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
            return None;
        }
        let t = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
        Some(t(usage.ru_utime) + t(usage.ru_stime))
    }
    #[cfg(not(unix))]
    None
}

/// Runs `scenario`; returns its outcome, the sampled frames and the first
/// `clip` frames received from a quarter of the way in, as they arrived.
pub fn run(
    scenario: &Scenario,
    seconds: f64,
    discovery: &Arc<Discovery>,
    link_mbps: Option<f64>,
    clip: usize,
) -> (Outcome, Vec<Sample>, Vec<Rgba>) {
    let mut outcome = Outcome {
        seconds,
        ..Outcome::default()
    };
    match run_inner(scenario, seconds, discovery, link_mbps, clip, &mut outcome) {
        Ok((samples, clip)) => {
            outcome.checks = checks(scenario, &outcome);
            (outcome, samples, clip)
        }
        Err(e) => {
            outcome.checks = vec![Check {
                name: "runs".into(),
                ok: false,
                detail: e.clone(),
            }];
            outcome.error = Some(e);
            (outcome, Vec::new(), Vec::new())
        }
    }
}

fn run_inner(
    scenario: &Scenario,
    seconds: f64,
    discovery: &Arc<Discovery>,
    link_mbps: Option<f64>,
    clip: usize,
    outcome: &mut Outcome,
) -> Result<(Vec<Sample>, Vec<Rgba>), String> {
    let mut pattern = Pattern::new(
        scenario.scene,
        scenario.format,
        scenario.width,
        scenario.height,
    );
    let total = (seconds * f64::from(scenario.fps)).round().max(1.0) as u64;
    let pairing = if scenario.paired {
        Some(PairingCode::generate().map_err(|e| e.to_string())?)
    } else {
        None
    };
    let sender = Sender::start(
        SenderConfig {
            id: format!("harness-{}", scenario.name),
            name: format!("harness {}", scenario.name),
            port: 0,
            bind: None,
            pairing,
            codec: scenario.encoder.map_or(Codec::Jpeg, |e| e.codec().0),
            quality: scenario.quality,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 1,
            tile_tolerance: Default::default(),
        },
        discovery,
        |_| {},
    )
    .map_err(|e| format!("sender: {e}"))?;
    // Declared before the receiver, so it is dropped after it.
    let link = link_mbps
        .map(|mbps| crate::link::Link::start(([127, 0, 0, 1], sender.port()).into(), mbps))
        .transpose()
        .map_err(|e| format!("link: {e}"))?;
    let port = link.as_ref().map_or(sender.port(), crate::link::Link::port);
    let sink = Arc::new(Sink {
        state: Mutex::new(SinkState {
            wanted: sample_indices(total, scenario.fps),
            clip_from: (total / 4) as u32,
            clip_len: clip,
            ..SinkState::default()
        }),
        changed: Condvar::new(),
        slow: scenario.slow_sink_ms.map(Duration::from_millis),
    });
    let receiver = Receiver::start(
        ReceiverConfig {
            id: "harness-receiver".into(),
            name: "harness receiver".into(),
            target: Target::Manual(format!("127.0.0.1:{port}")),
            bind: None,
            pairing,
            video: true,
            audio: engine::AudioWanted::Track(0),
            hold: crate::live::RECEIVER_HOLD,
        },
        sink.clone(),
        discovery.clone(),
    )
    .map_err(|e| format!("receiver: {e}"))?;

    // Connected means the handshake and clock sync are done.
    {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut state = sink.state.lock().unwrap();
        loop {
            if let Some(Status::Connected { encrypted, .. }) = &state.status {
                outcome.encrypted = Some(*encrypted);
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("never connected: {:?}", state.status));
            }
            state = sink.changed.wait_timeout(state, left).unwrap().0;
        }
    }
    while sender.receiver_count() == 0 {
        std::thread::sleep(Duration::from_millis(5));
    }

    let mut encoder = scenario
        .encoder
        .map(|e| {
            VideoEncoder::new(&EncodeConfig {
                codec: e.codec().1,
                encoder: e.name.into(),
                width: scenario.width,
                height: scenario.height,
                fps: scenario.fps,
                bitrate_bps: i64::from(e.mbps) * 1_000_000,
                options: e
                    .options
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .chain(extra_encoder_options())
                    .collect(),
            })
        })
        .transpose()?;
    let video_info = encoder.as_ref().map(|e| VideoInfo {
        width: scenario.width,
        height: scenario.height,
        color: color(),
        transfer: Transfer::Sdr,
        extradata: e.extradata().to_vec(),
    });
    // Capture time of each frame, for the packets the encoder returns later.
    let mut captured = vec![0u64; total as usize];
    let push_packets = |packets: Vec<Packet>, captured: &[u64]| {
        for packet in packets {
            let at = captured.get(packet.pts as usize).copied().unwrap_or(0);
            sender.push_packet(
                video_info.as_ref().expect("encoder"),
                &packet.data,
                packet.keyframe,
                at,
            );
        }
    };

    let interval = Duration::from_secs_f64(1.0 / f64::from(scenario.fps));
    let cpu_start = cpu_seconds();
    let start = Instant::now();
    let t0 = engine::clock::now();
    let mut push_ms = Vec::with_capacity(total as usize);
    let audio_stop = AtomicBool::new(false);
    let audio_pushed = std::thread::scope(|scope| {
        let audio = scope.spawn(|| audio::send(&sender, start, t0, &audio_stop));
        for index in 0..total {
            let due = start + interval * index as u32;
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let frame = pattern.frame(index);
            let pushed = Instant::now();
            let now = engine::clock::now();
            match encoder.as_mut() {
                // Encoding runs on OBS's encoder thread, not its video thread;
                // here it is the push time.
                Some(encoder) => {
                    captured[index as usize] = now;
                    match encoder.encode(&frame, index as i64) {
                        Ok(packets) => push_packets(packets, &captured),
                        Err(e) => eprintln!("harness: encode failed: {e}"),
                    }
                }
                None => sender.push_video(&frame, now, &color()),
            }
            push_ms.push(pushed.elapsed().as_secs_f64() * 1e3);
        }
        if let Some(encoder) = encoder.as_mut() {
            match encoder.finish() {
                Ok(packets) => push_packets(packets, &captured),
                Err(e) => eprintln!("harness: encoder drain failed: {e}"),
            }
        }
        audio_stop.store(true, Ordering::Release);
        audio.join().expect("audio thread")
    });
    let elapsed = start.elapsed().as_secs_f64();
    // The bitrate covers the last second of arrivals, so read it while the
    // stream is still running; after the wait below it would count only
    // half a second of frames.
    let mbit_per_s = receiver.stats().map(|s| s.mbit_per_s);
    // Let the last frames arrive.
    std::thread::sleep(Duration::from_millis(500));
    let cpu = cpu_start
        .zip(cpu_seconds())
        .map(|(a, b)| 100.0 * (b - a) / (elapsed + 0.5));

    outcome.sender_dropped = sender.dropped_frames();
    let link_estimate_mbps = sender
        .receivers()
        .first()
        .and_then(|r| r.report)
        .map(|r| f64::from(r.capacity_kbps) / 1e3)
        .filter(|&mbps| mbps > 0.0);
    outcome.engine = receiver.stats().map(|s| EngineStats {
        transit_ms: s.transit_ms,
        receive_ms: s.receive_ms,
        decode_ms: s.decode_ms,
        encode_ms: s.encode_ms,
        mbit_per_s: mbit_per_s.unwrap_or(s.mbit_per_s),
        rtt_ms: s.rtt_ms,
        dropped_frames: s.dropped_frames,
        link_estimate_mbps,
    });
    drop(receiver);
    drop(sender);

    let state = std::mem::take(&mut *sink.state.lock().unwrap());
    outcome.sent = total;
    outcome.received = state.arrivals.len() as u64;
    outcome.cpu_percent = cpu;
    outcome.push_ms = Percentiles::of(push_ms);
    outcome.latency_ms = Percentiles::of(state.arrivals.iter().map(|a| a.latency_ms).collect());

    let mut seen = vec![false; total as usize];
    let mut highest: Option<u32> = None;
    for arrival in &state.arrivals {
        let Some(index) = arrival.index else {
            outcome.unreadable += 1;
            continue;
        };
        match seen.get_mut(index as usize) {
            Some(true) => outcome.repeated += 1,
            Some(slot) => *slot = true,
            None => outcome.unreadable += 1,
        }
        if highest.is_some_and(|h| index < h) {
            outcome.out_of_order += 1;
        }
        highest = highest.max(Some(index));
    }
    let first_shown = seen.iter().position(|s| *s).unwrap_or(seen.len());
    outcome.skipped_at_start = first_shown as u64;
    outcome.missing = seen[first_shown..].iter().filter(|s| !**s).count() as u64;
    outcome.first_frame_ms = state
        .arrivals
        .first()
        .map(|a| a.at.duration_since(start).as_secs_f64() * 1e3);
    if let (Some(first), Some(last)) = (state.arrivals.first(), state.arrivals.last()) {
        let span = last.at.duration_since(first.at).as_secs_f64();
        if span > 0.0 {
            outcome.fps_received = (state.arrivals.len() - 1) as f64 / span;
        }
        let step = state.arrivals.len().div_ceil(1000).max(1);
        outcome.latency_series = state
            .arrivals
            .iter()
            .step_by(step)
            .map(|a| [a.at.duration_since(start).as_secs_f64(), a.latency_ms])
            .collect();
    }

    measure_audio(&state.audio, &audio_pushed, &mut outcome.audio);

    let samples: Vec<Sample> = state
        .samples
        .into_iter()
        .filter_map(|(index, copy)| {
            Some(Sample {
                index,
                source: pattern.rgba(u64::from(index)),
                received: pattern::to_rgba(&copy.as_frame_ref()?)?,
            })
        })
        .collect();
    for sample in &samples {
        let (colour, alpha) = psnr(&sample.source, &sample.received);
        outcome.psnr_db.push(colour);
        if sample.source.has_alpha() {
            outcome.alpha_psnr_db.push(alpha);
        }
    }
    let clip = state
        .clip
        .iter()
        .filter_map(|copy| pattern::to_rgba(&copy.as_frame_ref()?))
        .collect();
    Ok((samples, clip))
}

/// `pushed[n]` is when packet `n` was pushed.
fn measure_audio(arrivals: &[AudioArrival], pushed: &[u64], o: &mut AudioOutcome) {
    o.sent = pushed.len() as u64;
    o.received = arrivals.len() as u64;
    let mut seen = vec![false; o.sent as usize];
    let mut highest: Option<u64> = None;
    let mut previous: Option<(u64, u64)> = None;
    let mut latency = Vec::with_capacity(arrivals.len());
    for arrival in arrivals {
        let n = match arrival.received {
            Received::Intact(n) => n,
            Received::Damaged(n) => {
                o.damaged += 1;
                n
            }
            Received::Unreadable => {
                o.unreadable += 1;
                continue;
            }
        };
        match seen.get_mut(n as usize) {
            Some(true) => o.repeated += 1,
            Some(slot) => *slot = true,
            None => {
                o.unreadable += 1;
                continue;
            }
        }
        latency.push(arrival.at_ns.saturating_sub(pushed[n as usize]) as f64 / 1e6);
        if highest.is_some_and(|h| n < h) {
            o.out_of_order += 1;
        }
        highest = highest.max(Some(n));
        // How far this packet's mapped timestamp moved against the
        // previous one, beyond the spacing their capture times had.
        if let Some((pn, pts)) = previous
            && n > pn
        {
            let spacing = (audio::offset_ns(n) - audio::offset_ns(pn)) as f64;
            let step = arrival.timestamp_ns as f64 - pts as f64 - spacing;
            o.max_timestamp_step_ms = o.max_timestamp_step_ms.max(step.abs() / 1e6);
        }
        previous = Some((n, arrival.timestamp_ns));
    }
    o.missing = seen.iter().filter(|s| !**s).count() as u64;
    o.latency_ms = Percentiles::of(latency);
}

/// PSNR of RGB and of alpha, in dB (99 for identical).
pub fn psnr(a: &Rgba, b: &Rgba) -> (f64, f64) {
    if (a.width, a.height) != (b.width, b.height) {
        return (0.0, 0.0);
    }
    let (mut colour, mut alpha) = (0.0f64, 0.0f64);
    for (pa, pb) in a
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.data.as_chunks::<4>().0)
    {
        for c in 0..3 {
            colour += (f64::from(pa[c]) - f64::from(pb[c])).powi(2);
        }
        alpha += (f64::from(pa[3]) - f64::from(pb[3])).powi(2);
    }
    let n = a.data.len() as f64 / 4.0;
    let db = |mse: f64| {
        if mse == 0.0 {
            99.0
        } else {
            (10.0 * (255.0f64 * 255.0 / mse).log10()).min(99.0)
        }
    };
    (db(colour / (3.0 * n)), db(alpha / n))
}

/// Correctness and stability rules every run must meet. Speed is compared
/// against a baseline instead, because it depends on the machine.
fn checks(scenario: &Scenario, o: &Outcome) -> Vec<Check> {
    let mut checks = Vec::new();
    let mut check = |name: &str, ok: bool, detail: String| {
        checks.push(Check {
            name: name.into(),
            ok,
            detail,
        });
    };
    check(
        "encryption matches the mode",
        o.encrypted == Some(scenario.paired),
        format!(
            "{} mode, link {}",
            if scenario.paired { "paired" } else { "open" },
            match o.encrypted {
                Some(true) => "encrypted",
                Some(false) => "unencrypted",
                None => "never connected",
            }
        ),
    );
    let delivered = 1.0 - (o.missing + o.skipped_at_start) as f64 / o.sent.max(1) as f64;
    check(
        "first picture within 500 ms",
        o.first_frame_ms.is_some_and(|ms| ms < 500.0),
        match o.first_frame_ms {
            Some(ms) => format!(
                "{ms:.0} ms; {} frame(s) skipped to reach the live picture",
                o.skipped_at_start
            ),
            None => "nothing shown".into(),
        },
    );
    if scenario.expects_drops() {
        check(
            "keeps delivering while overloaded",
            o.received >= o.sent / 20,
            format!("{} of {} frames shown", o.received, o.sent),
        );
        check(
            "drops instead of queueing: latency p95 under 250 ms",
            o.latency_ms.p95 < 250.0,
            format!("p95 {:.1} ms", o.latency_ms.p95),
        );
    } else {
        check(
            "delivers ≥ 95% of frames",
            delivered >= 0.95,
            format!(
                "{:.1}% ({} missing while streaming, {} skipped at start, {} dropped by the sender)",
                delivered * 100.0,
                o.missing,
                o.skipped_at_start,
                o.sender_dropped
            ),
        );
        check(
            "latency p95 under 250 ms",
            o.latency_ms.p95 < 250.0,
            format!("p95 {:.1} ms", o.latency_ms.p95),
        );
    }
    check(
        "frames arrive in order, once",
        o.out_of_order == 0 && o.repeated == 0,
        format!("{} out of order, {} repeated", o.out_of_order, o.repeated),
    );
    let a = &o.audio;
    check(
        "audio arrives complete, in order and sample-exact",
        a.sent > 0
            && a.missing == 0
            && a.out_of_order == 0
            && a.repeated == 0
            && a.damaged == 0
            && a.unreadable == 0,
        format!(
            "{} of {} packets; {} missing, {} out of order, {} repeated, {} damaged, {} unreadable",
            a.received, a.sent, a.missing, a.out_of_order, a.repeated, a.damaged, a.unreadable
        ),
    );
    check(
        "audio timestamps step under 1 ms",
        a.max_timestamp_step_ms < 1.0,
        format!("largest step {:.3} ms", a.max_timestamp_step_ms),
    );
    check(
        "audio latency p95 under 50 ms",
        a.latency_ms.p95 < 50.0,
        format!(
            "p50 {:.1} / p95 {:.1} ms",
            a.latency_ms.p50, a.latency_ms.p95
        ),
    );
    check(
        "every frame's stamp is readable",
        o.unreadable == 0,
        format!("{} unreadable", o.unreadable),
    );
    let min = |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min);
    check(
        &format!("colour PSNR ≥ {} dB", scenario.min_psnr_db()),
        !o.psnr_db.is_empty() && min(&o.psnr_db) >= scenario.min_psnr_db(),
        format!(
            "{:?} dB",
            o.psnr_db
                .iter()
                .map(|d| (d * 10.0).round() / 10.0)
                .collect::<Vec<_>>()
        ),
    );
    if scenario.format.has_alpha() {
        check(
            "alpha PSNR ≥ 35 dB",
            !o.alpha_psnr_db.is_empty() && min(&o.alpha_psnr_db) >= 35.0,
            format!(
                "{:?} dB",
                o.alpha_psnr_db
                    .iter()
                    .map(|d| (d * 10.0).round() / 10.0)
                    .collect::<Vec<_>>()
            ),
        );
    }
    checks
}

/// Mean structural similarity on the original 8-bit luma planes, before
/// RGB conversion. Use 8×8 windows with a four-pixel stride and population
/// moments. Scaling the constants by 64² lets us use integer sums.
#[cfg(test)]
fn luma_ssim(a: engine::media::Plane<'_>, b: engine::media::Plane<'_>, w: usize, h: usize) -> f64 {
    const C1: f64 = (0.01 * 255.0 * 64.0) * (0.01 * 255.0 * 64.0);
    const C2: f64 = (0.03 * 255.0 * 64.0) * (0.03 * 255.0 * 64.0);
    assert!(w >= 8 && h >= 8);
    let mut total = 0.0;
    let mut count = 0;
    for y in (0..=h - 8).step_by(4) {
        for x in (0..=w - 8).step_by(4) {
            let (mut u, mut v, mut uu, mut vv, mut uv) = (0, 0, 0, 0, 0);
            for row in y..y + 8 {
                let i = row * a.linesize + x;
                let j = row * b.linesize + x;
                for (&a, &b) in a.data[i..i + 8].iter().zip(&b.data[j..j + 8]) {
                    let (a, b) = (i32::from(a), i32::from(b));
                    u += a;
                    v += b;
                    uu += a * a;
                    vv += b * b;
                    uv += a * b;
                }
            }
            let light = (f64::from(2 * u * v) + C1) / (f64::from(u * u + v * v) + C1);
            let structure = (f64::from(2 * (64 * uv - u * v)) + C2)
                / (f64::from(64 * (uu + vv) - u * u - v * v) + C2);
            total += light * structure;
            count += 1;
        }
    }
    total / f64::from(count)
}

#[test]
fn luma_ssim_ignores_padding_and_detects_lost_detail() {
    use engine::media::Plane;
    let mut data = [255; 16 * 12];
    for row in data.chunks_mut(16) {
        row[..12].fill(0);
    }
    let dark = Plane {
        data: &[0; 144],
        linesize: 12,
    };
    let bright = Plane {
        data: &[255; 144],
        linesize: 12,
    };
    let padded = Plane {
        data: &data,
        linesize: 16,
    };
    assert_eq!(luma_ssim(dark, padded, 12, 12), 1.0);
    assert!((luma_ssim(bright, padded, 12, 12) - 1.0 / 10001.0).abs() < 1e-12);
    data[11 * 16 + 11] = 255;
    let dot = Plane {
        data: &data,
        linesize: 16,
    };
    let score = luma_ssim(dark, dot, 12, 12);
    assert!((0.75..1.0).contains(&score));
    assert_eq!(score, luma_ssim(dot, dark, 12, 12));
}

/// Reproduce the JPEG measurements in docs/PERFORMANCE.md without a
/// network, live bitrate window or scheduler jitter. Use a release build.
#[test]
#[ignore = "encodes 72 seconds of game footage at 1080p, 1440p and 4K"]
fn game_jpeg_bandwidth_and_detail() {
    use engine::media::jpeg;

    const SECONDS: u64 = 8;
    let mut encoder = jpeg::Encoder::new().unwrap();
    let mut decoder = jpeg::Decoder::new().unwrap();
    let mut jpeg = Vec::new();
    let mut decoded = OwnedFrame::new();
    let game = all()
        .into_iter()
        .filter(|s| s.encoder.is_none() && s.scene == Scene::Game);
    for s in game {
        let frames = SECONDS * u64::from(s.fps);
        let samples = sample_indices(frames, s.fps);
        for quality in [90, 95, 100] {
            let mut pattern = Pattern::new(s.scene, s.format, s.width, s.height);
            let mut bytes = 0u64;
            let mut minimum = 99.0_f64;
            let mut ssim = 1.0_f64;
            for i in 0..frames {
                let source = pattern.frame(i);
                encoder
                    .encode_parts(&source, quality, &mut jpeg, &mut |_| {})
                    .unwrap();
                bytes += jpeg.len() as u64;
                if samples.contains(&(i as u32)) {
                    decoder.decode(&jpeg, &mut decoded).unwrap();
                    let frame = decoded.as_frame_ref().unwrap();
                    assert_eq!(pattern::read_stamp(&frame), Some(i as u32));
                    ssim = ssim.min(luma_ssim(
                        source.planes()[0],
                        frame.planes()[0],
                        s.width as usize,
                        s.height as usize,
                    ));
                    let received = pattern::to_rgba(&frame).unwrap();
                    minimum = minimum.min(psnr(&pattern.rgba(i), &received).0);
                }
            }
            let rate = bytes as f64 * 8.0 / SECONDS as f64 / 1e6;
            println!(
                "{} Q{quality} {bytes} bytes, {rate:.2} Mbit/s, {minimum:.2} dB, Y SSIM {ssim:.6}",
                s.name
            );
            assert!(minimum >= s.min_psnr_db());
            if quality == 90 {
                assert!(
                    rate < 940.0,
                    "{} exceeds gigabit at the default quality",
                    s.name
                );
            }
        }
    }
}

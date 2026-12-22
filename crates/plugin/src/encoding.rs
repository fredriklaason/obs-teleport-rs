//! The program sender's codec choice and the OBS encoder table (docs/DESIGN.md §6).
//! JPEG frames come from a raw output; H.264 and HEVC from an OBS encoder
//! started here (outputs live in `program.rs`).

use std::ffi::CStr;

use engine::proto::{Codec, Transfer, VideoInfo};
use obs::{
    Data, DataRef, EncoderHandle, Level, OutputRef, Properties, PropertiesView, Trc, VideoRef,
};

use crate::bridge;

pub const CODEC: &CStr = c"codec";
const ENCODER: &CStr = c"encoder";
const ADAPTIVE_BITRATE: &CStr = c"adaptive-bitrate";
const BITRATE: &CStr = c"bitrate";
const KEYFRAME_INTERVAL: &CStr = c"keyframe-interval";
const JPEG: &str = "jpeg";
const HEVC: &str = "hevc";
const H264: &str = "h264";
/// Encoder setting value for "pick the best available".
const AUTOMATIC: &str = "";

const DEFAULT_BITRATE_MBPS: i64 = 100;

/// Seconds between keyframes. 2 s measured best at 1440p over gigabit
/// (docs/PERFORMANCE.md): each keyframe is 25-35 ms on the wire, so fewer of
/// them lower p95, and 2 s at 100 Mbps (25 MB) still fits the sender's
/// catch-up cache (MAX_GOP_BYTES, 32 MB); 4 s does not above about 65 Mbps.
const KEYFRAME_INTERVALS: &[(i64, &str)] = &[
    (1, "1 s: fastest recovery"),
    (2, "2 s (recommended)"),
    (4, "4 s: sharpest, slow catch-up above 65 Mbps"),
];
const DEFAULT_KEYFRAME_SECONDS: i64 = 2;

/// Encoder ids to try for "Automatic", hardware first. Ids are OBS 32's
/// (see `encoder_settings`).
const PREFERRED: &[(Codec, &[&str])] = &[
    (
        Codec::Hevc,
        &[
            "com.apple.videotoolbox.videoencoder.ave.hevc",
            // Intel Macs.
            "com.apple.videotoolbox.videoencoder.hevc.vcp",
            "obs_nvenc_hevc_tex",
            "jim_hevc_nvenc",
            "h265_texture_amf",
            "obs_qsv11_hevc",
            "obs_vaapi_hevc",
            "ffmpeg_hevc_vaapi",
        ],
    ),
    (
        Codec::H264,
        &[
            "com.apple.videotoolbox.videoencoder.ave.avc",
            "com.apple.videotoolbox.videoencoder.h264.gva",
            "obs_nvenc_h264_tex",
            "jim_nvenc",
            "h264_texture_amf",
            "obs_qsv11_v2",
            "ffmpeg_vaapi_tex",
            "ffmpeg_vaapi",
            "obs_x264",
        ],
    ),
];

/// The program sender's codec and its one knob: JPEG quality, or bitrate.
pub fn properties<S: 'static>(props: &mut Properties<S>) {
    props
        .add_list(CODEC, "Codec")
        .item("JPEG — low delay on Ethernet", JPEG)
        .item("HEVC — best for Wi-Fi", HEVC)
        .item("H.264 — wider compatibility", H264)
        .long_description(
            "Use JPEG on gigabit Ethernet or faster. For Wi-Fi, try HEVC. Choose H.264 if either PC lacks HEVC support.",
        )
        .on_modified(|_, props, settings| {
            let codec = codec(settings);
            show_codec_settings(props, settings);
            if let Some(list) = props.get(ENCODER) {
                list.clear_items();
                list.add_item("Automatic (hardware if available)", AUTOMATIC);
                for encoder in obs::video_encoder_types() {
                    if codec_of(&encoder.codec) == Some(codec) {
                        list.add_item(&encoder.name, &encoder.id);
                    }
                }
            }
            true
        });
    crate::sender::program_jpeg_properties(props);
    props
        .add_int(BITRATE, "Bitrate (Mbps)", 4, 1_000, 1)
        .long_description(
            "Target bitrate, or the highest with Lower bitrate to avoid drops (under Show Advanced). 100 Mbps suits Ethernet; on Wi-Fi, start at 8–16 Mbps (HEVC) and raise it if playback stays smooth.",
        );
}

/// The program sender's encoder settings under Show Advanced.
pub fn advanced_properties<S: 'static>(props: &mut Properties<S>) {
    props
        .add_list(ENCODER, "Encoder")
        .long_description(
            "Leave on Automatic to pick a hardware encoder (NVENC, VideoToolbox, AMF, QSV or VA-API) with automatic fallback if it fails. Choosing x264 encodes on the CPU.",
        );
    props
        .add_bool(ADAPTIVE_BITRATE, "Lower bitrate to avoid drops")
        .long_description(
            "Starts at up to 16 Mbps and climbs toward your setting while clear, stepping down as low as 4 Mbps on congestion. One slow video receiver lowers the rate for all receivers. Requires an encoder that supports live bitrate changes; toggling this restarts the stream.",
        );
    let mut list = props.add_list(KEYFRAME_INTERVAL, "Keyframe Interval");
    for (seconds, label) in KEYFRAME_INTERVALS {
        list = list.item(label, &seconds.to_string());
    }
    list.long_description(
        "Leave at 2 seconds for most streams. A shorter interval helps receivers catch up after a drop. A longer one can improve picture quality but slows recovery.",
    );
}

/// Shows the settings that apply: JPEG quality or bitrate, then under Show
/// Advanced: encoder, adaptive bitrate and keyframe interval for HEVC and
/// H.264; adaptive quality, skipping flicker and Faster Frame Capture for
/// JPEG. Their groups hide them all while nothing is sent.
pub fn show_codec_settings(props: &mut PropertiesView<'_>, settings: DataRef<'_>) {
    let encoded = codec(settings) != Codec::Jpeg;
    for (name, visible) in [
        (crate::sender::QUALITY, !encoded),
        (crate::sender::ADAPTIVE_QUALITY, !encoded),
        (crate::sender::SKIP_NOISE, !encoded),
        (ENCODER, encoded),
        (BITRATE, encoded),
        (ADAPTIVE_BITRATE, encoded),
        (KEYFRAME_INTERVAL, encoded),
        (crate::program::FAST_CAPTURE, !encoded),
        (
            crate::program::FAST_CAPTURE_AFTER,
            !encoded && settings.bool(crate::program::FAST_CAPTURE),
        ),
        (
            crate::program::FAST_CAPTURE_FULL_CHROMA,
            !encoded && settings.bool(crate::program::FAST_CAPTURE),
        ),
    ] {
        if let Some(property) = props.get(name) {
            property.set_visible(visible);
        }
    }
    crate::sender::show_quality_warning(props, settings);
}

/// The keyframe interval in seconds, one of [`KEYFRAME_INTERVALS`].
fn keyframe_seconds(settings: DataRef<'_>) -> i64 {
    let chosen = settings.string(KEYFRAME_INTERVAL).parse().ok();
    KEYFRAME_INTERVALS
        .iter()
        .map(|(seconds, _)| *seconds)
        .find(|s| Some(*s) == chosen)
        .unwrap_or(DEFAULT_KEYFRAME_SECONDS)
}

pub fn defaults(settings: DataRef<'_>) {
    settings.set_default_string(CODEC, JPEG);
    settings.set_default_string(ENCODER, AUTOMATIC);
    settings.set_default_int(BITRATE, DEFAULT_BITRATE_MBPS);
    settings.set_default_bool(ADAPTIVE_BITRATE, false);
    settings.set_default_string(KEYFRAME_INTERVAL, &DEFAULT_KEYFRAME_SECONDS.to_string());
}

pub fn codec(settings: DataRef<'_>) -> Codec {
    match settings.string(CODEC).as_str() {
        HEVC => Codec::Hevc,
        H264 => Codec::H264,
        _ => Codec::Jpeg,
    }
}

fn codec_of(obs_codec: &str) -> Option<Codec> {
    match obs_codec {
        "hevc" => Some(Codec::Hevc),
        "h264" => Some(Codec::H264),
        _ => None,
    }
}

/// What the encoded output encodes with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Encoding {
    codec: Codec,
    /// Empty for automatic.
    encoder: String,
    bitrate_kbps: i64,
    adaptive: bool,
    keyframe_seconds: i64,
}

/// The encoding these settings ask for; `None` for JPEG.
pub fn encoding(settings: DataRef<'_>) -> Option<Encoding> {
    let codec = codec(settings);
    (codec != Codec::Jpeg).then(|| Encoding {
        codec,
        encoder: settings.string(ENCODER),
        adaptive: settings.bool(ADAPTIVE_BITRATE),
        bitrate_kbps: settings.int(BITRATE).clamp(1, 1_000) * 1_000,
        keyframe_seconds: keyframe_seconds(settings),
    })
}

/// Encoders to try in preference order: the user's explicit choice (if
/// available and compatible), then [`PREFERRED`] hardware-first encoders,
/// then any other compatible encoder OBS registered.
fn encoder_candidates(encoding: &Encoding, available: &[obs::EncoderType]) -> Vec<String> {
    let fits = |id: &str| {
        available
            .iter()
            .any(|e| e.id == id && codec_of(&e.codec) == Some(encoding.codec))
    };
    let mut order = Vec::new();
    let mut push_unique = |id: &str| {
        if !order.iter().any(|existing: &String| existing == id) {
            order.push(id.to_owned());
        }
    };
    if encoding.encoder != AUTOMATIC {
        if fits(&encoding.encoder) {
            push_unique(&encoding.encoder);
        } else {
            obs::log!(
                Level::Warning,
                "encoder '{}' is unavailable; picking one automatically",
                encoding.encoder
            );
        }
    }
    if let Some((_, preferred)) = PREFERRED.iter().find(|(c, _)| *c == encoding.codec) {
        for id in *preferred {
            if fits(id) {
                push_unique(id);
            }
        }
    }
    for encoder in available {
        if codec_of(&encoder.codec) == Some(encoding.codec) {
            push_unique(&encoder.id);
        }
    }
    order
}

/// Low-latency settings for encoder `id`: constant bitrate (kbps), a
/// keyframe every `keyframe_seconds`, no B-frames, parameter sets repeated on keyframes
/// so a receiver can start at any keyframe. Keys are from OBS 32.0.4's
/// encoder plugins (obs-x264, mac-videotoolbox, obs-nvenc, texture-amf,
/// obs-qsv11); unknown keys are ignored.
fn encoder_settings(id: &str, codec: Codec, bitrate_kbps: i64, keyframe_seconds: i64) -> Data {
    let settings = Data::new();
    let s = settings.view();
    s.set_string(c"rate_control", "CBR");
    s.set_int(c"bitrate", bitrate_kbps);
    s.set_int(c"keyint_sec", keyframe_seconds);
    s.set_int(c"bf", 0);
    s.set_bool(c"repeat_headers", true);
    if id.starts_with("com.apple.videotoolbox") {
        // Annex B with parameter sets on every keyframe; CBR needs Apple
        // Silicon on macOS 13+, else OBS falls back to ABR.
        s.set_bool(c"bframes", false);
    } else if id.contains("nvenc") {
        s.set_string(c"preset", "p3");
        s.set_string(c"tune", "ull");
        s.set_string(c"multipass", "disabled");
        s.set_bool(c"lookahead", false);
        s.set_bool(c"psycho_aq", true);
    } else if id.contains("amf") {
        s.set_string(c"preset", "speed");
        let header = if codec == Codec::Hevc {
            " header_insertion_mode=idr"
        } else {
            ""
        };
        s.set_string(c"ffmpeg_opts", &format!("usage=ultralowlatency{header}"));
    } else if id.starts_with("obs_qsv11") {
        s.set_int(c"bframes", 0);
        s.set_string(c"latency", "ultra-low");
        s.set_string(c"target_usage", "TU7");
    } else if id == "obs_x264" {
        s.set_string(c"preset", "veryfast");
        s.set_string(c"tune", "zerolatency");
    }
    settings
}

pub struct Stream {
    pub info: VideoInfo,
    pub rate: Option<engine::sender::Bitrate>,
}

/// Creates the encoder for `encoding` on `video`, attaches it to the stopped
/// encoded `output` and initializes it. Falls back to the next compatible
/// encoder if a preferred hardware encoder fails to create or start (e.g.
/// session limits, driver issues, or unsupported format). Returns the stream
/// description, or `None` (logged) if no encoder could start.
pub fn start_encoder(output: OutputRef, encoding: &Encoding, video: VideoRef) -> Option<Stream> {
    let available = obs::video_encoder_types();
    let candidates = encoder_candidates(encoding, &available);
    if candidates.is_empty() {
        obs::log!(
            Level::Error,
            "no {:?} encoder is available; choose another codec",
            encoding.codec
        );
        return None;
    }
    let info = video.info()?;
    for (index, id) in candidates.iter().enumerate() {
        let has_fallback = index + 1 < candidates.len();
        // QSV's setting is a 16-bit field, including for live updates.
        let ceiling = if id.starts_with("obs_qsv11") {
            encoding.bitrate_kbps.min(i64::from(u16::MAX))
        } else {
            encoding.bitrate_kbps
        };
        let rate = if !encoding.adaptive {
            None
        } else if EncoderHandle::supports_bitrate_update(id) {
            Some(engine::sender::Bitrate::new(ceiling as u32))
        } else {
            obs::log!(
                Level::Warning,
                "encoder '{id}' cannot change bitrate while active, using fixed bitrate"
            );
            None
        };
        let initial = rate.as_ref().map_or(ceiling, |r| i64::from(r.kbps()));
        let settings = encoder_settings(id, encoding.codec, initial, encoding.keyframe_seconds);
        let Some(encoder) = EncoderHandle::video(id, c"Teleport RS", &settings, video) else {
            if has_fallback {
                obs::log!(
                    Level::Warning,
                    "could not create encoder '{id}'; trying next available encoder"
                );
            } else {
                obs::log!(Level::Error, "could not create encoder '{id}'");
            }
            continue;
        };
        output.set_video_encoder(&encoder);
        drop(encoder);
        if !output.can_begin_data_capture() || !output.initialize_encoders() {
            if has_fallback {
                obs::log!(
                    Level::Warning,
                    "encoder '{id}' failed to start; trying next available encoder"
                );
            } else {
                obs::log!(Level::Error, "encoder '{id}' failed to start");
            }
            continue;
        }
        obs::log!(
            Level::Info,
            "encoding {:?} with '{id}' at {} kbps, a keyframe every {} s",
            encoding.codec,
            initial,
            encoding.keyframe_seconds
        );
        return Some(Stream {
            rate,
            info: VideoInfo {
                width: info.width,
                height: info.height,
                color: bridge::color_info(&info.color),
                transfer: match video.trc() {
                    Trc::Pq => Transfer::Pq,
                    Trc::Hlg => Transfer::Hlg,
                    Trc::Default => Transfer::Sdr,
                },
                extradata: output.video_extra_data().unwrap_or_default(),
            },
        });
    }
    None
}

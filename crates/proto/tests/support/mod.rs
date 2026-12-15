//! Shared sample messages and raw-frame helpers. Raw frames use only the
//! public framing contract (`type: u16, flags: u16, len: u32`, little-endian);
//! a message type id is learned by encoding a message, never hard-coded.

#![allow(dead_code)]

use proto::announce::Auth;
use proto::{
    Audio, AudioTiming, Bye, ByeReason, Codec, ColorInfo, Hello, Message, PROTOCOL_VERSION, Ping,
    Pong, ReceiverReport, SenderStats, StreamInfo, Subscribe, Transfer, Video, VideoInfo,
    VideoPart, encode,
};

/// One representative message per type, named after its fixture file.
pub fn golden_messages() -> Vec<(&'static str, Message)> {
    vec![
        ("hello", hello()),
        ("hello_receiver", receiver_hello()),
        ("stream_info", stream_info()),
        ("video", video(b"\xff\xd8 jpeg bytes \xff\xd9".to_vec())),
        ("video_alpha", video_alpha()),
        ("video_part", video_part()),
        ("video_part_tiles", video_part_tiles()),
        ("tile_resync", Message::TileResync),
        ("audio", audio()),
        (
            "bye",
            Message::Bye(Bye {
                reason: ByeReason::Shutdown,
            }),
        ),
        ("ping", Message::Ping(Ping { t1: 1_000_000_007 })),
        ("keyframe_request", Message::KeyframeRequest),
        (
            "subscribe",
            Message::Subscribe(Subscribe {
                video: false,
                tracks: 0b1010,
            }),
        ),
        (
            "pong",
            Message::Pong(Pong {
                t1: 1_000_000_007,
                t2: 5_000_000_011,
                t3: 5_000_000_013,
            }),
        ),
        (
            "sender_stats",
            Message::SenderStats(SenderStats {
                queued_ms: 42,
                dropped_frames: 7,
                encode_us: 3_100,
            }),
        ),
        (
            "receiver_report",
            Message::ReceiverReport(ReceiverReport {
                frames: 30,
                transit_p50_us: 4_200,
                transit_p90_us: 6_900,
                transit_floor_us: 3_800,
                rtt_us: 410,
                rtt_min_us: 230,
                dropped: 1,
                capacity_kbps: 2_350_000,
            }),
        ),
        (
            "audio_timing",
            Message::AudioTiming(AudioTiming {
                hold_us: 127_333,
                buffering_us: 106_000,
            }),
        ),
    ]
}

pub fn hello() -> Message {
    Message::Hello(Hello {
        protocol: PROTOCOL_VERSION,
        plugin_version: "0.1.0".into(),
        id: "3f6c2a9e-sender".into(),
        name: "Studio PC".into(),
        codecs: vec![Codec::Jpeg, Codec::Subscribe],
        auth: Auth::Paired,
    })
}

/// A receiver's Hello that takes JPEG frames in parts.
pub fn receiver_hello() -> Message {
    Message::Hello(Hello {
        protocol: PROTOCOL_VERSION,
        plugin_version: "1.2.0".into(),
        id: "9b1d-receiver".into(),
        name: "Stream PC".into(),
        codecs: vec![Codec::Hevc, Codec::H264, Codec::Jpeg, Codec::JpegStrips],
        auth: Auth::Open,
    })
}

pub fn video_part() -> Message {
    Message::VideoPart(VideoPart {
        timestamp_ns: 1_234_567_890_789,
        index: 3,
        last: true,
        tiles: false,
        data: b"\xff\xd2 strip 3 \xff\xd9".to_vec(),
    })
}

pub fn video_part_tiles() -> Message {
    Message::VideoPart(VideoPart {
        timestamp_ns: 1_234_567_890_789,
        index: 2,
        last: false,
        tiles: true,
        data: b"\x00\x05\x00\x14\x00\x00 run".to_vec(),
    })
}

pub fn stream_info() -> Message {
    let mut matrix = [0.0; 16];
    for (i, value) in matrix.iter_mut().enumerate() {
        *value = i as f32 * 0.25 - 1.5;
    }
    Message::StreamInfo(StreamInfo {
        codec: Codec::Hevc,
        video: Some(VideoInfo {
            width: 1920,
            height: 1080,
            color: ColorInfo {
                matrix,
                range_min: [0.0625, 0.0625, 0.0625],
                range_max: [0.92, 0.94, 0.94],
                full_range: false,
            },
            transfer: Transfer::Pq,
            extradata: b"\0\0\0\x01\x40\x01 vps \0\0\0\x01\x42\x01 sps".to_vec(),
        }),
        audio_tracks: 0b101,
    })
}

pub fn video(data: Vec<u8>) -> Message {
    Message::Video(Video {
        timestamp_ns: 1_234_567_890_123,
        keyframe: true,
        catch_up: false,
        data,
        alpha: Vec::new(),
    })
}

pub fn video_alpha() -> Message {
    Message::Video(Video {
        timestamp_ns: 1_234_567_890_456,
        keyframe: true,
        catch_up: false,
        data: b"\xff\xd8 colour \xff\xd9".to_vec(),
        alpha: b"\xff\xd8 alpha \xff\xd9".to_vec(),
    })
}

pub fn audio() -> Message {
    let samples = [0.5f32, -0.5, 0.25, -0.25, 1.0, -1.0];
    Message::Audio(Audio {
        timestamp_ns: 9_876_543_210,
        track: 2,
        sample_rate: 48_000,
        channels: 2,
        frames: 3,
        data: samples.iter().flat_map(|s| s.to_le_bytes()).collect(),
    })
}

pub fn encoded(message: &Message) -> Vec<u8> {
    let mut out = Vec::new();
    encode(message, &mut out).expect("sample message encodes");
    out
}

pub fn message_type(message: &Message) -> u16 {
    let bytes = encoded(message);
    u16::from_le_bytes([bytes[0], bytes[1]])
}

/// A header followed by `body`; `len` need not match `body.len()`.
pub fn frame(message_type: u16, len: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&message_type.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
    out
}

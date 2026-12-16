//! Reading and writing message streams through the public API.

mod support;

use std::io;

use proto::{
    Audio, Bye, ByeReason, Codec, EncodeError, Hello, Message, ReadError, StreamInfo, Video,
    encode, limits, read_message, write_message,
};

#[test]
fn every_message_type_round_trips_in_order_and_ends_with_clean_eof() {
    let mut messages: Vec<Message> = support::golden_messages()
        .into_iter()
        .map(|(_, m)| m)
        .collect();
    messages.extend([
        Message::Hello(Hello {
            protocol: 7,
            plugin_version: String::new(),
            id: "ünïcode-id".into(),
            name: "Name with spaces".into(),
            codecs: vec![Codec::Unknown(200), Codec::Jpeg],
            auth: proto::announce::Auth::Open,
        }),
        Message::StreamInfo(StreamInfo {
            codec: Codec::Unknown(99),
            video: None,
            audio_tracks: 0,
        }),
        Message::Video(Video {
            timestamp_ns: u64::MAX,
            keyframe: false,
            catch_up: false,
            data: Vec::new(),
            alpha: Vec::new(),
        }),
        Message::Audio(Audio {
            timestamp_ns: 0,
            track: 2,
            sample_rate: 44_100,
            channels: 0,
            frames: 0,
            data: Vec::new(),
        }),
        Message::Bye(Bye {
            reason: ByeReason::Other(999),
        }),
    ]);

    let mut stream = Vec::new();
    for message in &messages {
        write_message(&mut stream, message).unwrap();
    }

    let mut reader = stream.as_slice();
    for message in &messages {
        assert_eq!(read_message(&mut reader).unwrap().as_ref(), Some(message));
    }
    assert!(read_message(&mut reader).unwrap().is_none());
}

#[test]
fn unknown_message_type_between_known_ones_is_skipped() {
    let mut stream = support::encoded(&support::hello());
    stream.extend(support::frame(0x7abc, 5, b"later"));
    stream.extend(support::encoded(&support::audio()));

    let mut reader = stream.as_slice();
    assert_eq!(read_message(&mut reader).unwrap(), Some(support::hello()));
    assert_eq!(read_message(&mut reader).unwrap(), Some(support::audio()));
    assert!(read_message(&mut reader).unwrap().is_none());
}

#[test]
fn empty_stream_is_clean_eof() {
    assert!(read_message(&mut io::empty()).unwrap().is_none());
}

#[test]
fn stream_ending_inside_a_header_is_truncated() {
    let bytes = support::encoded(&support::hello());
    let result = read_message(&mut &bytes[..5]);
    assert!(matches!(result, Err(ReadError::Truncated)), "{result:?}");
}

#[test]
fn stream_ending_inside_a_payload_is_truncated() {
    let bytes = support::encoded(&support::video(vec![7; 100]));
    let result = read_message(&mut &bytes[..bytes.len() - 1]);
    assert!(matches!(result, Err(ReadError::Truncated)), "{result:?}");
}

#[test]
fn stream_ending_inside_a_skipped_unknown_message_is_truncated() {
    let bytes = support::frame(0x7abc, 10, b"short");
    let result = read_message(&mut bytes.as_slice());
    assert!(matches!(result, Err(ReadError::Truncated)), "{result:?}");
}

#[test]
fn audio_whose_data_disagrees_with_channels_times_frames_is_malformed() {
    // Drop the last sample and shrink the header's length to match, so the
    // frame is well formed but the audio shape claims one sample more.
    let mut bytes = support::encoded(&support::audio());
    bytes.truncate(bytes.len() - 4);
    let len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) - 4;
    bytes[4..8].copy_from_slice(&len.to_le_bytes());

    let result = read_message(&mut bytes.as_slice());
    assert!(
        matches!(result, Err(ReadError::Malformed { .. })),
        "{result:?}"
    );
}

#[test]
fn audio_whose_data_disagrees_with_its_shape_is_not_encoded() {
    let audio = Message::Audio(Audio {
        timestamp_ns: 0,
        track: 2,
        sample_rate: 48_000,
        channels: 2,
        frames: 3,
        data: vec![0; 20],
    });
    let mut out = vec![1, 2, 3];
    assert!(matches!(
        encode(&audio, &mut out),
        Err(EncodeError::Invalid(_))
    ));
    assert_eq!(
        out,
        [1, 2, 3],
        "a failed encode leaves the buffer untouched"
    );
}

#[test]
fn video_over_the_limit_is_not_encoded() {
    let video = support::video(vec![0; limits::VIDEO as usize]);
    let mut out = Vec::new();
    assert!(matches!(
        encode(&video, &mut out),
        Err(EncodeError::TooLarge { .. })
    ));
    assert!(out.is_empty());
}

#[test]
fn string_over_the_limit_is_not_encoded() {
    let hello = Message::Hello(Hello {
        protocol: 2,
        plugin_version: String::new(),
        id: String::new(),
        name: "x".repeat(limits::STRING + 1),
        codecs: Vec::new(),
        auth: proto::announce::Auth::Open,
    });
    assert!(matches!(
        encode(&hello, &mut Vec::new()),
        Err(EncodeError::Invalid(_))
    ));
}

#[test]
fn write_message_reports_an_unencodable_message_as_invalid_input() {
    let video = support::video(vec![0; limits::VIDEO as usize]);
    let mut sink = Vec::new();
    let err = write_message(&mut sink, &video).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(sink.is_empty());
}

#[test]
fn a_sender_reads_only_a_hello_first_and_never_a_media_sized_payload() {
    // A Video header announcing 60 MiB, within the video limit.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&3u16.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&(60u32 << 20).to_le_bytes());
    bytes.extend_from_slice(&[0u8; 16]);
    let mut cursor = std::io::Cursor::new(bytes);
    assert!(matches!(
        proto::read_hello(&mut cursor),
        Err(proto::ReadError::Malformed { .. })
    ));
    assert_eq!(cursor.position(), 8, "read past the header");
}

#[test]
fn audio_on_a_seventh_track_is_malformed_and_not_encoded() {
    // Header (8 bytes), then timestamp (8), then the track.
    let mut bytes = support::encoded(&support::audio());
    bytes[16] = 6;
    let result = read_message(&mut bytes.as_slice());
    assert!(
        matches!(result, Err(ReadError::Malformed { .. })),
        "{result:?}"
    );

    let Message::Audio(mut audio) = support::audio() else {
        unreachable!()
    };
    audio.track = 6;
    assert!(matches!(
        encode(&Message::Audio(audio), &mut Vec::new()),
        Err(EncodeError::Invalid(_))
    ));
}

#[test]
fn video_whose_alpha_length_leaves_no_alpha_is_malformed() {
    // Header (8), timestamp (8), flags, colour length: claim the colour JPEG
    // takes the whole rest, leaving no alpha.
    let mut bytes = support::encoded(&support::video_alpha());
    let rest = (bytes.len() - 8 - 8 - 1 - 4) as u32;
    bytes[17..21].copy_from_slice(&rest.to_le_bytes());
    let result = read_message(&mut bytes.as_slice());
    assert!(
        matches!(result, Err(ReadError::Malformed { .. })),
        "{result:?}"
    );
}

#[test]
fn a_video_part_with_unknown_flags_is_malformed() {
    // Header (8), timestamp (8), index (2), then the flags.
    let mut bytes = support::encoded(&support::video_part());
    bytes[18] = 0b100;
    let result = read_message(&mut bytes.as_slice());
    assert!(
        matches!(result, Err(ReadError::Malformed { .. })),
        "{result:?}"
    );
}

#[test]
fn a_video_part_over_the_video_limit_is_not_encoded() {
    let part = Message::VideoPart(proto::VideoPart {
        timestamp_ns: 1,
        index: 0,
        last: false,
        tiles: false,
        data: vec![0; limits::VIDEO as usize],
    });
    assert!(matches!(
        encode(&part, &mut Vec::new()),
        Err(EncodeError::TooLarge { .. })
    ));
}

/// The strip capability is codec id 4, which 1.1.x peers know nothing of:
/// they keep it as `Unknown(4)` (see `Codec::from_id`) and still find the
/// codecs they do know, so a receiver can list it without bumping the
/// protocol version.
#[test]
fn the_strip_capability_travels_as_codec_id_four_after_the_real_codecs() {
    let bytes = support::encoded(&support::receiver_hello());
    let Message::Hello(hello) = support::receiver_hello() else {
        unreachable!()
    };
    // Header (8), protocol (2), three strings, then the codec count and ids.
    let strings = [&hello.plugin_version, &hello.id, &hello.name]
        .iter()
        .map(|s| 2 + s.len())
        .sum::<usize>();
    let codecs = 8 + 2 + strings;
    assert_eq!(&bytes[codecs..codecs + 5], [4, 3, 2, 1, 4]);
}

/// The subscribe capability is codec id 5 after the sender's stream codec;
/// receivers that predate it read `Unknown(5)` and still find the codec.
#[test]
fn the_subscribe_capability_travels_as_codec_id_five_after_the_stream_codec() {
    let bytes = support::encoded(&support::hello());
    let Message::Hello(hello) = support::hello() else {
        unreachable!()
    };
    let strings = [&hello.plugin_version, &hello.id, &hello.name]
        .iter()
        .map(|s| 2 + s.len())
        .sum::<usize>();
    let codecs = 8 + 2 + strings;
    assert_eq!(&bytes[codecs..codecs + 3], [2, 1, 5]);
}

/// A sender that predates `Subscribe` skips it as an unknown type; this
/// build's reader must do the same for a type newer than it, which the
/// general unknown-type test covers. Here: a Subscribe with track bits 6 or
/// 7 set is malformed, like `StreamInfo.audio_tracks`.
#[test]
fn a_subscribe_with_tracks_over_six_is_malformed_and_not_encoded() {
    let mut bytes = support::encoded(&Message::Subscribe(proto::Subscribe {
        video: true,
        tracks: 1,
    }));
    bytes[9] = 0b0100_0000;
    let result = read_message(&mut bytes.as_slice());
    assert!(
        matches!(result, Err(ReadError::Malformed { .. })),
        "{result:?}"
    );
    let over = Message::Subscribe(proto::Subscribe {
        video: true,
        tracks: 0b1000_0000,
    });
    assert!(matches!(
        encode(&over, &mut Vec::new()),
        Err(EncodeError::Invalid(_))
    ));
}

/// The no-video capability is codec id 8 (7 is reserved for
/// `JpegStripSkip`); a receiver that predates it reads `Unknown(8)`.
#[test]
fn the_no_video_capability_travels_as_codec_id_eight() {
    let Message::Hello(mut hello) = support::hello() else {
        unreachable!()
    };
    hello.codecs.push(proto::Codec::NoVideo);
    let bytes = support::encoded(&Message::Hello(hello.clone()));
    let strings = [&hello.plugin_version, &hello.id, &hello.name]
        .iter()
        .map(|s| 2 + s.len())
        .sum::<usize>();
    let codecs = 8 + 2 + strings;
    assert_eq!(&bytes[codecs..codecs + 4], [3, 1, 5, 8]);
    assert_eq!(
        read_message(&mut bytes.as_slice()).unwrap(),
        Some(Message::Hello(hello))
    );
}

/// The reports capability is codec id 6; a receiver that predates it reads
/// `Unknown(6)` and never sends a report.
#[test]
fn the_reports_capability_travels_as_codec_id_six() {
    let Message::Hello(mut hello) = support::hello() else {
        unreachable!()
    };
    hello.codecs.push(proto::Codec::Reports);
    let bytes = support::encoded(&Message::Hello(hello.clone()));
    let strings = [&hello.plugin_version, &hello.id, &hello.name]
        .iter()
        .map(|s| 2 + s.len())
        .sum::<usize>();
    let codecs = 8 + 2 + strings;
    assert_eq!(&bytes[codecs..codecs + 4], [3, 1, 5, 6]);
    assert_eq!(
        read_message(&mut bytes.as_slice()).unwrap(),
        Some(Message::Hello(hello))
    );
}

/// The audio-timing capability is codec id 9; a sender that predates it reads
/// `Unknown(9)` and never sends `AudioTiming`.
#[test]
fn the_audio_timing_capability_travels_as_codec_id_nine() {
    let Message::Hello(mut hello) = support::hello() else {
        unreachable!()
    };
    hello.codecs.push(proto::Codec::AudioTiming);
    let bytes = support::encoded(&Message::Hello(hello.clone()));
    let strings = [&hello.plugin_version, &hello.id, &hello.name]
        .iter()
        .map(|s| 2 + s.len())
        .sum::<usize>();
    let codecs = 8 + 2 + strings;
    assert_eq!(&bytes[codecs..codecs + 4], [3, 1, 5, 9]);
    assert_eq!(
        read_message(&mut bytes.as_slice()).unwrap(),
        Some(Message::Hello(hello))
    );
}

/// The audio-silence capability is codec id 10; a sender that predates it
/// reads `Unknown(10)` and sends full PCM.
#[test]
fn the_audio_silence_capability_travels_as_codec_id_ten() {
    let Message::Hello(mut hello) = support::hello() else {
        unreachable!()
    };
    hello.codecs.push(proto::Codec::AudioSilence);
    let bytes = support::encoded(&Message::Hello(hello.clone()));
    let strings = [&hello.plugin_version, &hello.id, &hello.name]
        .iter()
        .map(|s| 2 + s.len())
        .sum::<usize>();
    let codecs = 8 + 2 + strings;
    assert_eq!(&bytes[codecs..codecs + 4], [3, 1, 5, 10]);
    assert_eq!(
        read_message(&mut bytes.as_slice()).unwrap(),
        Some(Message::Hello(hello))
    );
}

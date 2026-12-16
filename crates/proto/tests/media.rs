//! Video, VideoPart and Audio: encoded from borrowed data and read with
//! their data straight into its own buffer, with the same bytes and the
//! same strictness as the general path.

mod support;

use std::io::{self, BufReader, Read};

use proto::{
    Audio, EncodeError, Message, ReadError, Video, VideoPart, encode_audio, encode_tile_part,
    encode_video, encode_video_part, limits, read_message,
};

fn media_messages() -> Vec<Message> {
    vec![
        support::video(b"\xff\xd8 jpeg bytes \xff\xd9".to_vec()),
        support::video(Vec::new()),
        support::video_alpha(),
        Message::Video(Video {
            timestamp_ns: 7,
            keyframe: false,
            catch_up: true,
            data: vec![1; 3000],
            alpha: vec![2],
        }),
        support::video_part(),
        Message::VideoPart(VideoPart {
            timestamp_ns: 8,
            index: 0,
            last: false,
            tiles: false,
            data: Vec::new(),
        }),
        Message::VideoPart(VideoPart {
            timestamp_ns: 9,
            index: 1,
            last: true,
            tiles: true,
            data: vec![7; 5],
        }),
        support::audio(),
        Message::Audio(Audio {
            timestamp_ns: 9,
            track: 5,
            sample_rate: 44_100,
            channels: 0,
            frames: 0,
            data: Vec::new(),
        }),
    ]
}

/// The bytes `encode_video`, `encode_video_part` or `encode_audio` write
/// for `message`, appended to `out`.
fn encode_borrowed(message: &Message, out: &mut Vec<u8>) -> Result<(), EncodeError> {
    match message {
        Message::Video(v) => encode_video(
            out,
            v.timestamp_ns,
            v.keyframe,
            v.catch_up,
            &v.data,
            &v.alpha,
        ),
        Message::VideoPart(p) if p.tiles => {
            encode_tile_part(out, p.timestamp_ns, p.index, p.last, &p.data)
        }
        Message::VideoPart(p) => encode_video_part(out, p.timestamp_ns, p.index, p.last, &p.data),
        Message::Audio(a) => {
            let samples: Vec<f32> = a
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&b| f32::from_le_bytes(b))
                .collect();
            let frames = a.frames as usize;
            let planes: Vec<&[f32]> = if frames == 0 {
                vec![&[]; usize::from(a.channels)]
            } else {
                samples.chunks(frames).collect()
            };
            encode_audio(
                out,
                a.timestamp_ns,
                a.track,
                a.sample_rate,
                &planes,
                a.frames,
            )
        }
        _ => unreachable!("media only"),
    }
}

#[test]
fn borrowed_media_encodes_to_the_same_bytes_as_encode() {
    for message in media_messages() {
        let mut out = vec![0xaa, 0xbb];
        encode_borrowed(&message, &mut out).unwrap();
        let mut expected = vec![0xaa, 0xbb];
        expected.extend(support::encoded(&message));
        assert_eq!(out, expected, "{message:?}");
    }
}

#[test]
fn audio_from_planes_is_each_channel_in_turn_up_to_frames() {
    // support::audio is two channels of three frames, channel after channel.
    let left = [0.5f32, -0.5, 0.25, 9.0];
    let right = [-0.25f32, 1.0, -1.0, 9.0, 9.0];
    let mut out = Vec::new();
    encode_audio(&mut out, 9_876_543_210, 2, 48_000, &[&left, &right], 3).unwrap();
    assert_eq!(out, support::encoded(&support::audio()));
}

#[test]
fn audio_from_a_plane_shorter_than_frames_is_not_encoded() {
    let mut out = vec![1, 2, 3];
    let result = encode_audio(&mut out, 0, 0, 48_000, &[&[0.0; 4], &[0.0; 3]], 4);
    assert!(matches!(result, Err(EncodeError::Invalid(_))), "{result:?}");
    assert_eq!(out, [1, 2, 3]);
}

#[test]
fn borrowed_media_is_checked_like_encode() {
    let mut out = vec![1];
    let big = vec![0; limits::VIDEO as usize];
    assert!(matches!(
        encode_video(&mut out, 0, true, false, &big, &[]),
        Err(EncodeError::TooLarge { .. })
    ));
    assert!(matches!(
        encode_video_part(&mut out, 0, 0, true, &big),
        Err(EncodeError::TooLarge { .. })
    ));
    assert!(matches!(
        encode_audio(&mut out, 0, 6, 48_000, &[&[0.0]], 1),
        Err(EncodeError::Invalid(_))
    ));
    assert_eq!(out, [1]);
}

/// Hands out one byte per read, with an interruption before each.
struct Trickle<'a> {
    bytes: &'a [u8],
    interrupt: bool,
}

impl Read for Trickle<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.interrupt = !self.interrupt;
        if self.interrupt {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = buf.len().min(self.bytes.len()).min(1);
        buf[..n].copy_from_slice(&self.bytes[..n]);
        self.bytes = &self.bytes[n..];
        Ok(n)
    }
}

#[test]
fn media_reads_back_whole_however_the_bytes_arrive() {
    let messages = media_messages();
    let mut stream = Vec::new();
    for message in &messages {
        stream.extend(support::encoded(message));
    }

    let mut trickle = Trickle {
        bytes: &stream,
        interrupt: false,
    };
    for message in &messages {
        assert_eq!(read_message(&mut trickle).unwrap().as_ref(), Some(message));
    }
    assert!(read_message(&mut trickle).unwrap().is_none());

    // A buffer smaller than a header, and one that holds several messages.
    for capacity in [7, 64 * 1024] {
        let mut reader = BufReader::with_capacity(capacity, stream.as_slice());
        for message in &messages {
            assert_eq!(read_message(&mut reader).unwrap().as_ref(), Some(message));
        }
        assert!(read_message(&mut reader).unwrap().is_none());
    }
}

#[test]
fn a_media_message_cut_anywhere_is_truncated() {
    for message in media_messages() {
        let bytes = support::encoded(&message);
        for cut in 1..bytes.len() {
            let result = read_message(&mut &bytes[..cut]);
            assert!(
                matches!(result, Err(ReadError::Truncated)),
                "{message:?} cut at {cut}: {result:?}"
            );
        }
    }
}

/// `body` with the header's length set to its own.
fn with_len(header_of: &Message, body: &[u8]) -> Vec<u8> {
    support::frame(support::message_type(header_of), body.len() as u32, body)
}

#[test]
fn a_media_payload_shorter_than_its_fixed_fields_is_malformed() {
    // Fixed fields: Video 9 (13 with alpha), VideoPart 11, Audio 19.
    let cases = [
        (support::video(vec![1; 40]), 9),
        (support::video_alpha(), 13),
        (support::video_part(), 11),
        (support::audio(), 19),
    ];
    for (message, fixed) in cases {
        let payload = support::encoded(&message)[8..].to_vec();
        for len in 0..fixed {
            let bytes = with_len(&message, &payload[..len]);
            let result = read_message(&mut bytes.as_slice());
            assert!(
                matches!(
                    result,
                    Err(ReadError::Malformed {
                        reason: "payload too short",
                        ..
                    })
                ),
                "{message:?} with {len} payload bytes: {result:?}"
            );
        }
    }
}

#[test]
fn a_shorter_video_alpha_is_still_a_video_and_an_empty_one_is_malformed() {
    let message = support::video_alpha();
    let payload = support::encoded(&message)[8..].to_vec();
    let Message::Video(video) = &message else {
        unreachable!()
    };
    // Header 13, colour, then the alpha cut one byte short.
    let bytes = with_len(&message, &payload[..payload.len() - 1]);
    let read = read_message(&mut bytes.as_slice()).unwrap();
    let Some(Message::Video(short)) = read else {
        panic!("{read:?}")
    };
    assert_eq!(short.data, video.data);
    assert_eq!(short.alpha, video.alpha[..video.alpha.len() - 1]);

    let bytes = with_len(&message, &payload[..13 + video.data.len()]);
    let result = read_message(&mut bytes.as_slice());
    assert!(
        matches!(result, Err(ReadError::Malformed { .. })),
        "{result:?}"
    );
}

#[test]
fn a_malformed_media_prefix_is_rejected_before_its_data_is_read() {
    // An audio shape that disagrees with the length the header announces:
    // header (8), timestamp (8), track, sample rate (4), channels (2), then
    // frames.
    let mut bytes = support::encoded(&support::audio());
    bytes[23..27].copy_from_slice(&1_000u32.to_le_bytes());
    let mut cursor = io::Cursor::new(bytes);
    let result = read_message(&mut cursor);
    assert!(
        matches!(result, Err(ReadError::Malformed { .. })),
        "{result:?}"
    );
    assert_eq!(cursor.position(), 8 + 19, "read past the fixed fields");

    // A part with unknown flags.
    let mut bytes = support::encoded(&support::video_part());
    bytes[18] = 0b100;
    let mut cursor = io::Cursor::new(bytes);
    assert!(matches!(
        read_message(&mut cursor),
        Err(ReadError::Malformed { .. })
    ));
    assert_eq!(cursor.position(), 8 + 11, "read past the fixed fields");
}

#[test]
fn a_video_announcing_more_than_arrives_is_truncated() {
    let message = support::video(vec![3; 100]);
    let mut bytes = support::encoded(&message);
    bytes[4..8].copy_from_slice(&(60u32 << 20).to_le_bytes());
    let result = read_message(&mut bytes.as_slice());
    assert!(matches!(result, Err(ReadError::Truncated)), "{result:?}");
}

#[test]
fn audio_silence_encodes_header_only_and_reconstructs_zero_pcm() {
    let mut bytes = Vec::new();
    proto::encode_audio_silence(&mut bytes, 1_234_567_890_555, 2, 48_000, 2, 1_024).unwrap();
    // 8-byte frame header + 19-byte audio header, no PCM payload.
    assert_eq!(bytes.len(), 27);
    assert_eq!(u16::from_le_bytes([bytes[0], bytes[1]]), 15);
    assert_eq!(
        u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        19
    );

    let decoded = read_message(&mut bytes.as_slice()).unwrap();
    assert_eq!(
        decoded,
        Some(Message::Audio(proto::Audio {
            timestamp_ns: 1_234_567_890_555,
            track: 2,
            sample_rate: 48_000,
            channels: 2,
            frames: 1_024,
            data: vec![0u8; 2 * 1_024 * 4],
        }))
    );

    // Rejects invalid track or oversized expanded PCM before writing/allocating.
    let mut out = vec![7u8];
    assert!(matches!(
        proto::encode_audio_silence(&mut out, 1, 6, 48_000, 2, 1_024),
        Err(EncodeError::Invalid(_))
    ));
    assert!(matches!(
        proto::encode_audio_silence(&mut out, 1, 0, 48_000, 2, 1_000_000),
        Err(EncodeError::TooLarge { .. })
    ));
    assert_eq!(out, [7u8]);

    // Malformed on wire: oversized frames, trailing byte, or invalid track.
    let mut huge = bytes.clone();
    huge[23..27].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        read_message(&mut huge.as_slice()),
        Err(ReadError::Malformed { .. })
    ));

    let mut trailing = support::frame(15, 20, &[&bytes[8..], &[0]].concat());
    assert!(matches!(
        read_message(&mut trailing.as_slice()),
        Err(ReadError::Malformed { .. })
    ));
    trailing.clear();

    let mut bad_track = bytes.clone();
    bad_track[16] = 6;
    assert!(matches!(
        read_message(&mut bad_track.as_slice()),
        Err(ReadError::Malformed { .. })
    ));
}

//! H.264 and HEVC fixtures decode to the frames they were made from
//! (fixtures/media/README.md), through hardware and software decoders.
//!
//! Needs FFmpeg 7 (OBS's copy or Homebrew `ffmpeg@7`); skipped without it
//! unless `TELEPORT_REQUIRE_FFMPEG` is set, as CI does on macOS.

use media::video::{VideoCodec, VideoDecoder, decoding_available};
use media::{FrameRef, PixelFormat};

/// (keyframe, access unit) pairs from a fixture file.
fn packets(name: &str) -> Vec<(bool, Vec<u8>)> {
    let path = format!("{}/../../fixtures/media/{name}", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(&path).unwrap();
    let mut out = Vec::new();
    let mut rest = &bytes[..];
    while !rest.is_empty() {
        let key = rest[0] == 1;
        let len = u32::from_le_bytes(rest[1..5].try_into().unwrap()) as usize;
        out.push((key, rest[5..5 + len].to_vec()));
        rest = &rest[5 + len..];
    }
    out
}

/// Centre luma on an 8-bit scale, whatever the container.
fn centre_luma(frame: &FrameRef<'_>) -> u16 {
    let plane = frame.planes()[0];
    let (x, y) = (frame.width() as usize / 2, frame.height() as usize / 2);
    match frame.format() {
        PixelFormat::P010 | PixelFormat::I010 => {
            let i = y * plane.linesize + x * 2;
            let sample = u16::from_le_bytes([plane.data[i], plane.data[i + 1]]);
            if frame.format() == PixelFormat::P010 {
                sample >> 8
            } else {
                sample >> 2
            }
        }
        _ => u16::from(plane.data[y * plane.linesize + x]),
    }
}

fn skip() -> bool {
    match decoding_available() {
        Ok(()) => false,
        // CI sets this where it installs FFmpeg 7, so a broken loader fails.
        Err(why) if std::env::var_os("TELEPORT_REQUIRE_FFMPEG").is_some() => {
            panic!("FFmpeg 7 is required here: {why}")
        }
        Err(why) => {
            eprintln!("skipping: {why}");
            true
        }
    }
}

/// Decodes every packet and returns (format, width, height, centre luma) per frame.
fn decode_all(
    codec: VideoCodec,
    fixture: &str,
    hardware: bool,
) -> (bool, Vec<(PixelFormat, u32, u32, u16)>) {
    let mut decoder = VideoDecoder::new(codec, &[], hardware).unwrap();
    let mut frames = Vec::new();
    for (_, packet) in packets(fixture) {
        decoder
            .decode(&packet, &mut |frame| {
                frames.push((
                    frame.format(),
                    frame.width(),
                    frame.height(),
                    centre_luma(frame),
                ))
            })
            .unwrap();
    }
    eprintln!(
        "{fixture}: hardware requested {hardware}, used {}",
        decoder.is_hardware()
    );
    (decoder.is_hardware(), frames)
}

fn assert_frames(frames: &[(PixelFormat, u32, u32, u16)], formats: &[PixelFormat], what: &str) {
    assert_eq!(
        frames.len(),
        10,
        "{what}: one frame per access unit, no delay"
    );
    for (n, &(format, width, height, luma)) in frames.iter().enumerate() {
        assert!(formats.contains(&format), "{what}: frame {n} is {format:?}");
        assert_eq!((width, height), (128, 96), "{what}: frame {n}");
        let expected = 16 + 20 * n as u16;
        assert!(
            luma.abs_diff(expected) <= 3,
            "{what}: frame {n} luma {luma}, expected {expected}"
        );
    }
}

#[test]
fn eight_bit_streams_decode_in_software_and_hardware() {
    if skip() {
        return;
    }
    for (codec, fixture) in [
        (VideoCodec::H264, "h264.packets"),
        (VideoCodec::Hevc, "hevc.packets"),
    ] {
        let (hardware, frames) = decode_all(codec, fixture, false);
        assert!(!hardware);
        assert_frames(
            &frames,
            &[PixelFormat::I420],
            &format!("{fixture} software"),
        );
        let (hardware, frames) = decode_all(codec, fixture, true);
        let formats: &[PixelFormat] = if hardware {
            &[PixelFormat::Nv12]
        } else {
            &[PixelFormat::I420]
        };
        assert_frames(&frames, formats, &format!("{fixture} hardware={hardware}"));
    }
}

#[test]
fn ten_bit_hevc_keeps_ten_bits() {
    if skip() {
        return;
    }
    let (_, frames) = decode_all(VideoCodec::Hevc, "hevc10.packets", false);
    assert_frames(&frames, &[PixelFormat::I010], "hevc10 software");
    let (hardware, frames) = decode_all(VideoCodec::Hevc, "hevc10.packets", true);
    let formats: &[PixelFormat] = if hardware {
        &[PixelFormat::P010]
    } else {
        &[PixelFormat::I010]
    };
    assert_frames(&frames, formats, &format!("hevc10 hardware={hardware}"));
}

#[test]
fn decoding_resumes_at_the_next_keyframe_after_garbage() {
    if skip() {
        return;
    }
    let mut decoder = VideoDecoder::new(VideoCodec::H264, &[], false).unwrap();
    let mut lumas = Vec::new();
    // Join mid-GOP: frames 1..4 reference a keyframe this decoder never saw.
    for (n, (key, packet)) in packets("h264.packets").into_iter().enumerate().skip(1) {
        let _ = decoder.decode(&packet, &mut |frame| {
            if key || n >= 5 {
                lumas.push(centre_luma(frame));
            }
        });
    }
    let expected: Vec<u16> = (5..10).map(|n| 16 + 20 * n).collect();
    assert_eq!(lumas.len(), 5, "{lumas:?}");
    for (luma, expected) in lumas.iter().zip(expected) {
        assert!(luma.abs_diff(expected) <= 3, "{lumas:?}");
    }
}

#[test]
fn mid_stream_corrupt_keyframe_preserves_hardware_and_reopen_recovers() {
    if skip() {
        return;
    }
    let pkts = packets("h264.packets");
    let mut decoder = VideoDecoder::new(VideoCodec::H264, &[], true).unwrap();
    let mut count = 0;
    decoder
        .decode_keyframe(&pkts[0].1, &mut |_| count += 1)
        .unwrap();
    assert_eq!(count, 1);
    let was_hw = decoder.is_hardware();

    // Corrupt keyframe after valid frames: fails, but must not permanently
    // downgrade a working hardware decoder to software.
    assert!(
        decoder
            .decode_keyframe(&[0, 0, 0, 1, 0x65, 0xff, 0x00], &mut |_| {})
            .is_err()
    );
    if was_hw {
        assert!(decoder.has_hardware());
    }

    // Next valid keyframe still decodes cleanly (and on hardware if available).
    let mut recovered = 0;
    decoder
        .decode_keyframe(&pkts[5].1, &mut |_| recovered += 1)
        .unwrap();
    assert_eq!(recovered, 1);
    assert_eq!(decoder.is_hardware(), was_hw);

    // Explicit software reopen works mid-stream as well.
    decoder.reopen(false).unwrap();
    assert!(!decoder.has_hardware());
    let mut sw_frames = 0;
    decoder
        .decode_keyframe(&pkts[0].1, &mut |_| sw_frames += 1)
        .unwrap();
    assert_eq!(sw_frames, 1);
    assert!(!decoder.is_hardware());
}

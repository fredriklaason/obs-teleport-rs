mod common;

use common::{
    decoded_alpha, decoded_format, decoded_samples, expected_alpha, expected_samples, gradient,
    psnr, solid_rgb,
};
use media::jpeg::{Decoder, Encoder, Error};
use media::{FrameRef, OwnedFrame, PixelFormat, Plane};

const QUALITY: u8 = 90;
const MIN_PSNR_DB: f64 = 35.0;

/// Encodes and decodes a gradient in every format with one encoder and one
/// decoder, and checks each result against the source by PSNR.
fn assert_round_trips(width: u32, height: u32, padding: usize) {
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let mut jpeg = Vec::new();
    let mut decoded = OwnedFrame::new();
    for format in PixelFormat::ALL.into_iter().filter(|f| f.bits() == 8) {
        let source = gradient(format, width, height, padding);
        encoder.encode(&source.frame(), QUALITY, &mut jpeg).unwrap();
        decoder.decode(&jpeg, &mut decoded).unwrap();

        assert_eq!(decoded.format(), Some(decoded_format(format)), "{format:?}");
        assert_eq!(
            (decoded.width(), decoded.height()),
            (width, height),
            "{format:?}"
        );
        let db = psnr(&expected_samples(&source), &decoded_samples(&decoded));
        println!(
            "{width}x{height} padding {padding}: {format:?} {db:.1} dB, {} bytes",
            jpeg.len()
        );
        assert!(db >= MIN_PSNR_DB, "{format:?}: {db:.1} dB");
    }
}

#[test]
fn every_format_survives_a_round_trip() {
    assert_round_trips(64, 48, 0);
}

#[test]
fn row_padding_does_not_leak_into_the_image() {
    assert_round_trips(64, 48, 32);
}

#[test]
fn odd_width_and_height_survive_a_round_trip() {
    assert_round_trips(33, 17, 0);
    assert_round_trips(33, 17, 7);
}

/// NV12's chroma is split strip by strip on the coding threads, I420's is
/// read in place: the same samples must give the same bytes, whole and in
/// parts, at sizes cut into many strips, odd ones and padded rows included.
#[test]
fn nv12_codes_exactly_like_i420() {
    let mut encoder = Encoder::new().unwrap();
    let (mut nv12, mut i420) = (Vec::new(), Vec::new());
    for (width, height, padding) in [(1920, 1080, 0), (1923, 1081, 7), (33, 17, 7)] {
        let a = gradient(PixelFormat::Nv12, width, height, padding);
        let b = gradient(PixelFormat::I420, width, height, padding);
        encoder.encode(&a.frame(), QUALITY, &mut nv12).unwrap();
        encoder.encode(&b.frame(), QUALITY, &mut i420).unwrap();
        assert!(nv12 == i420, "{width}x{height}: whole frames differ");

        let mut parts = 0;
        encoder
            .encode_parts(&a.frame(), QUALITY, &mut nv12, &mut |_| parts += 1)
            .unwrap();
        encoder
            .encode_parts(&b.frame(), QUALITY, &mut i420, &mut |_| {})
            .unwrap();
        assert!(nv12 == i420, "{width}x{height}: parted frames differ");
        println!("{width}x{height}: {parts} parts");
    }
}

#[test]
fn bgr3_keeps_red_red() {
    let source = solid_rgb(PixelFormat::Bgr3, 16, 16, [255, 0, 0]);
    let mut jpeg = Vec::new();
    Encoder::new()
        .unwrap()
        .encode(&source.frame(), QUALITY, &mut jpeg)
        .unwrap();
    let mut decoded = OwnedFrame::new();
    Decoder::new().unwrap().decode(&jpeg, &mut decoded).unwrap();

    let plane = decoded.plane(0).unwrap();
    let [b, g, r] = [plane.data[0], plane.data[1], plane.data[2]];
    assert!(
        r >= 250 && g <= 5 && b <= 5,
        "BGRX pixel is b={b} g={g} r={r}"
    );
}

#[test]
fn encoder_rejects_quality_outside_1_to_100() {
    let source = gradient(PixelFormat::I420, 16, 16, 0);
    let mut encoder = Encoder::new().unwrap();
    let mut jpeg = Vec::new();
    for quality in [0, 101] {
        let result = encoder.encode(&source.frame(), quality, &mut jpeg);
        assert_eq!(result, Err(Error::InvalidQuality(quality)));
    }
}

#[test]
fn encoder_rejects_a_linesize_beyond_libjpeg_turbo_range() {
    // One row, so the plane only needs row_bytes despite the huge linesize.
    let data = [128u8; 1];
    let linesize = 1usize << 31;
    let planes = [
        Plane {
            data: &data,
            linesize,
        },
        Plane {
            data: &data,
            linesize,
        },
        Plane {
            data: &data,
            linesize,
        },
    ];
    let frame = FrameRef::new(PixelFormat::I444, 1, 1, &planes).unwrap();
    let result = Encoder::new()
        .unwrap()
        .encode(&frame, QUALITY, &mut Vec::new());
    assert_eq!(result, Err(Error::LinesizeTooLarge { plane: 0, linesize }));
}

fn valid_jpeg() -> Vec<u8> {
    let source = gradient(PixelFormat::I420, 64, 48, 0);
    let mut jpeg = Vec::new();
    Encoder::new()
        .unwrap()
        .encode(&source.frame(), QUALITY, &mut jpeg)
        .unwrap();
    jpeg
}

#[test]
fn decoder_rejects_truncated_jpeg() {
    let jpeg = valid_jpeg();
    let mut decoder = Decoder::new().unwrap();
    let mut out = OwnedFrame::new();
    for len in [0, 2, 20, jpeg.len() / 2, jpeg.len() - 2] {
        let result = decoder.decode(&jpeg[..len], &mut out);
        assert!(
            matches!(result, Err(Error::Codec(_))),
            "{len} bytes: {result:?}"
        );
    }
}

#[test]
fn decoder_rejects_garbage_bytes() {
    let garbage: Vec<u8> = (0..4096u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let result = Decoder::new()
        .unwrap()
        .decode(&garbage, &mut OwnedFrame::new());
    assert!(matches!(result, Err(Error::Codec(_))), "{result:?}");
}

#[test]
fn decoder_rejects_dimensions_over_16384_before_allocating() {
    let mut jpeg = valid_jpeg();
    // Baseline SOF0 segment: FF C0, length (2), precision (1), height (2), width (2).
    let sof = jpeg
        .windows(2)
        .position(|w| w == [0xFF, 0xC0])
        .expect("SOF0 marker");
    jpeg[sof + 7..sof + 9].copy_from_slice(&20_000u16.to_be_bytes());

    let mut out = OwnedFrame::new();
    let result = Decoder::new().unwrap().decode(&jpeg, &mut out);
    assert_eq!(
        result,
        Err(Error::InvalidDimensions {
            width: 20_000,
            height: 48
        })
    );
    assert!(out.as_frame_ref().is_none());
}

#[test]
fn decoder_rejects_more_pixels_than_8k_before_allocating() {
    let mut jpeg = valid_jpeg();
    let sof = jpeg
        .windows(2)
        .position(|w| w == [0xFF, 0xC0])
        .expect("SOF0 marker");
    // Each side is within 16384, but together far beyond any real frame.
    jpeg[sof + 5..sof + 7].copy_from_slice(&16_384u16.to_be_bytes());
    jpeg[sof + 7..sof + 9].copy_from_slice(&16_384u16.to_be_bytes());

    let mut out = OwnedFrame::new();
    let result = Decoder::new().unwrap().decode(&jpeg, &mut out);
    assert_eq!(
        result,
        Err(Error::TooManyPixels {
            width: 16_384,
            height: 16_384
        })
    );
    assert!(out.as_frame_ref().is_none());
}

#[test]
fn decoder_survives_corrupted_bytes_and_decodes_the_next_valid_jpeg() {
    let jpeg = valid_jpeg();
    let mut decoder = Decoder::new().unwrap();
    let mut out = OwnedFrame::new();
    for position in (0..jpeg.len()).step_by(7) {
        for value in [0x00, 0xFF, 0x5A] {
            let mut corrupt = jpeg.clone();
            corrupt[position] = value;
            // Must return, not panic or crash.
            let _ = decoder.decode(&corrupt, &mut out);
        }
    }
    decoder
        .decode(&jpeg, &mut out)
        .expect("decoder still works after errors");
}

#[test]
fn ten_bit_formats_are_refused_rather_than_misencoded() {
    let mut encoder = Encoder::new().unwrap();
    let mut jpeg = Vec::new();
    for format in [PixelFormat::P010, PixelFormat::I010] {
        let source = gradient(format, 16, 16, 0);
        assert!(matches!(
            encoder.encode(&source.frame(), QUALITY, &mut jpeg),
            Err(media::jpeg::Error::UnsupportedFormat(f)) if f == format
        ));
    }
}

#[test]
fn alpha_survives_a_round_trip_in_every_format_that_has_it() {
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let (mut colour, mut alpha) = (Vec::new(), Vec::new());
    let mut decoded = OwnedFrame::new();
    for (width, height, padding) in [(64, 48, 0), (33, 17, 7)] {
        for format in PixelFormat::ALL.into_iter().filter(|f| f.has_alpha()) {
            let source = gradient(format, width, height, padding);
            encoder
                .encode(&source.frame(), QUALITY, &mut colour)
                .unwrap();
            assert!(
                encoder
                    .encode_alpha(&source.frame(), QUALITY, &mut alpha)
                    .unwrap(),
                "{format:?}: alpha was not encoded"
            );
            decoder.decode(&colour, &mut decoded).unwrap();
            decoder.decode_alpha(&alpha, &mut decoded).unwrap();

            let expected_format = decoded_format(format).with_alpha();
            assert_eq!(decoded.format(), expected_format, "{format:?}");
            let colour_db = psnr(&expected_samples(&source), &decoded_samples(&decoded));
            let alpha_db = psnr(&expected_alpha(&source), &decoded_alpha(&decoded));
            println!(
                "{width}x{height}: {format:?} colour {colour_db:.1} dB, alpha {alpha_db:.1} dB, {} alpha bytes",
                alpha.len()
            );
            assert!(
                colour_db >= MIN_PSNR_DB,
                "{format:?}: colour {colour_db:.1} dB"
            );
            assert!(
                alpha_db >= MIN_PSNR_DB,
                "{format:?}: alpha {alpha_db:.1} dB"
            );
        }
    }
}

#[test]
fn an_opaque_frame_sends_no_alpha() {
    let mut encoder = Encoder::new().unwrap();
    let mut alpha = vec![7];
    let mut source = gradient(PixelFormat::Yuva, 32, 16, 3);
    for (i, byte) in source.planes[3].iter_mut().enumerate() {
        // Padding stays garbage: only image samples count.
        if i % source.linesizes[3] < 32 {
            *byte = 255;
        }
    }
    assert!(
        !encoder
            .encode_alpha(&source.frame(), QUALITY, &mut alpha)
            .unwrap()
    );
    let i420 = gradient(PixelFormat::I420, 32, 16, 0);
    assert!(
        !encoder
            .encode_alpha(&i420.frame(), QUALITY, &mut alpha)
            .unwrap()
    );
    assert_eq!(alpha, [7], "nothing was written");
}

#[test]
fn alpha_of_another_size_is_refused_and_the_colour_kept() {
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let (mut colour, mut alpha) = (Vec::new(), Vec::new());
    let small = gradient(PixelFormat::I40a, 16, 16, 0);
    encoder
        .encode_alpha(&small.frame(), QUALITY, &mut alpha)
        .unwrap();
    let big = gradient(PixelFormat::I420, 32, 16, 0);
    encoder.encode(&big.frame(), QUALITY, &mut colour).unwrap();
    let mut decoded = OwnedFrame::new();
    decoder.decode(&colour, &mut decoded).unwrap();

    assert_eq!(
        decoder.decode_alpha(&alpha, &mut decoded),
        Err(Error::AlphaMismatch)
    );
    assert_eq!(decoded.format(), Some(PixelFormat::I420));
    // A colour JPEG is not alpha either.
    assert_eq!(
        decoder.decode_alpha(&colour, &mut decoded),
        Err(Error::AlphaMismatch)
    );
}

/// (offset, stride, row bytes, rows) of a plane in a whole-image decode.
type PlaneSpan = (usize, usize, usize, usize);

/// Restart markers in a JPEG: one between each pair of strips. Entropy-coded
/// data stuffs its FF bytes, so FF D0..D7 only ever appears as a marker.
fn restart_markers(jpeg: &[u8]) -> usize {
    jpeg.windows(2)
        .filter(|w| w[0] == 0xFF && (0xD0..=0xD7).contains(&w[1]))
        .count()
}

/// A frame big enough to be cut into strips is still one standard JPEG: a
/// plain whole-image libjpeg-turbo decode (what a 1.0.0 receiver does)
/// gives exactly the samples the strip decoder gives, for every format and
/// for a last strip that is not whole MCU rows.
#[test]
fn a_frame_cut_into_strips_is_one_standard_jpeg() {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let mut jpeg = Vec::new();
    let mut decoded = OwnedFrame::new();
    for (width, height) in [(640, 360), (641, 361)] {
        for format in PixelFormat::ALL.into_iter().filter(|f| f.bits() == 8) {
            let source = gradient(format, width, height, 0);
            encoder.encode(&source.frame(), QUALITY, &mut jpeg).unwrap();
            if cores > 1 {
                assert!(
                    restart_markers(&jpeg) > 0,
                    "{format:?}: not cut into strips"
                );
            }
            decoder.decode(&jpeg, &mut decoded).unwrap();
            let ours = decoded.as_frame_ref().unwrap();

            let mut plain = turbojpeg::Decompressor::new().unwrap();
            let header = plain.read_header(&jpeg).unwrap();
            let (w, h) = (width as usize, height as usize);
            let (whole, planes): (Vec<u8>, Vec<PlaneSpan>) = if ours.format() == PixelFormat::Bgrx {
                let mut pixels = vec![0; w * 4 * h];
                let image = turbojpeg::Image {
                    pixels: &mut pixels[..],
                    width: w,
                    pitch: w * 4,
                    height: h,
                    format: turbojpeg::PixelFormat::BGRX,
                };
                plain.decompress(&jpeg, image).unwrap();
                (pixels, vec![(0, w * 4, w * 4, h)])
            } else {
                let image = turbojpeg::decompress_to_yuv(&jpeg).unwrap();
                let (sw, sh) = (header.subsamp.width(), header.subsamp.height());
                let luma_stride = w.next_multiple_of(sw).next_multiple_of(image.align);
                let luma_rows = h.next_multiple_of(sh);
                let mut planes = vec![(0, luma_stride, w, h)];
                if header.subsamp != turbojpeg::Subsamp::Gray {
                    let stride = w.div_ceil(sw).next_multiple_of(image.align);
                    let rows = h.div_ceil(sh);
                    let u = luma_stride * luma_rows;
                    planes.push((u, stride, w.div_ceil(sw), rows));
                    planes.push((u + stride * rows, stride, w.div_ceil(sw), rows));
                }
                (image.pixels, planes)
            };
            for (p, &(offset, stride, row_bytes, rows)) in planes.iter().enumerate() {
                let mine = &ours.planes()[p];
                for y in 0..rows {
                    assert_eq!(
                        &mine.data[y * mine.linesize..][..row_bytes],
                        &whole[offset + y * stride..][..row_bytes],
                        "{format:?} {width}x{height}: plane {p} row {y} differs"
                    );
                }
            }
        }
    }
}

/// Only the last real sample of the last row is in bounds. Switch back
/// and forth between the raw MCU writer, partial widths and packed pixels
/// with one set of lanes, including changes to the quality mid-stream.
#[test]
fn short_last_row_groups_match_tightly_packed_frames_and_fresh_encoders() {
    let mut encoder = Encoder::new().unwrap();
    let mut padded = Vec::new();
    let mut tight = Vec::new();
    for height in 1..=33 {
        for (format, width, quality) in [
            (PixelFormat::Nv12, 64, 95),
            (PixelFormat::I420, 63, 90),
            (PixelFormat::I420, 64, 81),
            (PixelFormat::Bgra, 64, 75),
            (PixelFormat::I40a, 64, 90),
        ] {
            let source = gradient(format, width, height, 7);
            let reference = gradient(format, width, height, 0);
            encoder
                .encode(&source.frame(), quality, &mut padded)
                .unwrap();
            Encoder::new()
                .unwrap()
                .encode(&reference.frame(), quality, &mut tight)
                .unwrap();
            assert!(padded == tight, "{format:?} {width}x{height} at {quality}");
        }
    }
}

//! Exercise the full planar API, including partial MCUs, nontrivial strides
//! and switching between standard and screen tables in one lane.

use super::*;
use turbojpeg::{Compressor, OutputBuf};

fn check_decode(decoder: &mut Decoder, jpeg: &[u8], extra: &[u8]) {
    let layout = strips::header(jpeg).unwrap();
    let header = &jpeg[..layout.sos.1];
    let mut entropy = jpeg[layout.sos.1..jpeg.len() - 2].to_vec();
    entropy.extend_from_slice(extra);
    let reference = turbojpeg::decompress_to_yuv(jpeg).unwrap();
    let widths = [reference.width, reference.uv_width(), reference.uv_width()];
    let rows = [
        reference.height,
        reference.uv_height(),
        reference.uv_height(),
    ];
    let strides = widths.map(|w| w + 7);
    let mut planes = [0, 1, 2].map(|p| vec![0x5a; strides[p] * rows[p] + 8]);
    let pointers = planes.each_mut().map(|p| p[1..].as_mut_ptr());
    let before = decoder.reader.completed;
    // SAFETY: all planes have seven spare bytes per row and guard bytes
    // at both ends. The header matches the dimensions used to allocate them.
    let outcome = unsafe {
        decoder.decode_into(
            header,
            &|_, out| {
                out.clear();
                out.extend_from_slice(header);
            },
            &entropy,
            3,
            pointers,
            strides,
            rows,
        )
    };
    assert!(matches!(outcome, DecodeOutcome::Ok));
    if transform::available() {
        assert_eq!(
            decoder.reader.completed - before,
            usize::from(extra.is_empty())
        );
    }
    let y_len = reference.y_width() * reference.y_height();
    let offsets = [
        0,
        y_len,
        y_len + reference.uv_width() * reference.uv_height(),
    ];
    for p in 0..3 {
        let w = widths[p];
        assert_eq!(planes[p][0], 0x5a);
        for r in 0..rows[p] {
            let at = offsets[p] + r * w;
            let start = 1 + r * strides[p];
            assert_eq!(
                &planes[p][start..start + w],
                &reference.pixels[at..at + w],
                "plane {p}, row {r}, dimensions {w}x{}",
                rows[p]
            );
            assert_eq!(&planes[p][start + w..start + strides[p]], &[0x5a; 7]);
        }
        assert_eq!(&planes[p][1 + rows[p] * strides[p]..], &[0x5a; 7]);
    }
}

#[test]
fn planar_scans_match_libjpeg_on_all_planes_across_quality_and_sampling_changes() {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let mut turbo = Compressor::new().unwrap();
    let mut standard = OutputBuf::new_owned();
    let mut seed = 0x932a4e71u32;
    let (width, pitch) = (80, 89);
    let data: Vec<u8> = (0..pitch * 35)
        .map(|i| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let (x, y) = (i % pitch, i / pitch);
            match x / 8 {
                0 => 0,
                1 => 255,
                2 => 128,
                3 => {
                    if (x + y) % 2 == 0 {
                        255
                    } else {
                        0
                    }
                }
                4 => (128 + y % 3) as u8,
                5 => (x * 7 + y * 3) as u8,
                _ => seed as u8,
            }
        })
        .collect();
    for q in 1..=100 {
        for (i, subsamp) in [Subsamp::Sub2x2, Subsamp::Sub2x1, Subsamp::None]
            .into_iter()
            .enumerate()
        {
            let rows = [1, 7, 8, 9, 15, 16, 17, 23, 24, 29, 32, 33][(usize::from(q) + i) % 12];
            // TurboJPEG expects the caller to pad 4:2:0 luma to even
            // height. Supply the same repeated last row the strip writer
            // uses, without giving the writer access to that extra row.
            let mut padded = data[..rows * pitch].to_vec();
            if subsamp == Subsamp::Sub2x2 && !rows.is_multiple_of(2) {
                padded.extend_from_within((rows - 1) * pitch..);
            }
            let mut yuv = Yuv {
                planes: [&data[..rows * pitch], &data[1..], &data[3..]],
                strides: [pitch; 3],
                subsamp,
            };
            encoder.compress(&yuv, width, rows, q).unwrap();
            check_decode(&mut decoder, &encoder.bytes, &[]);
            // The ends of the slider are stock JPEG. Verify the entire
            // stream, including pad bits, stuffing and dummy blocks.
            if q <= 75 || q >= 99 {
                yuv.planes[0] = &padded;
                turbo.set_quality(q.into()).unwrap();
                super::super::compress_planes(&mut turbo, &mut standard, &yuv, width, rows)
                    .unwrap();
                assert!(encoder.bytes == *standard, "{subsamp:?}, Q{q}, {rows} rows");
            }
        }
    }
}

#[test]
fn wide_scans_preserve_byte_stuffing_and_partial_words_across_chunks() {
    let (width, height) = (3840, 17);
    let mut seed = 0x6844e9a1u32;
    let pixels: Vec<_> = (0..width * height)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let image = Yuv {
        planes: [&pixels; 3],
        strides: [width; 3],
        subsamp: Subsamp::None,
    };
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let mut turbo = Compressor::new().unwrap();
    let mut standard = OutputBuf::new_owned();
    for q in [75, 100] {
        turbo.set_quality(q.into()).unwrap();
        super::super::compress_planes(&mut turbo, &mut standard, &image, width, height).unwrap();
        assert!(standard.len() > 32 * 1024);
        assert!(standard.windows(2).any(|p| p == [0xff, 0]));
        // Even a failure after emitting several chunks leaves no partial JPEG.
        let short = encoder.compress_into(&image, width, height, q, standard.len() - 1);
        assert!(short.is_err() && encoder.bytes.is_empty());
        encoder.compress(&image, width, height, q).unwrap();
        assert!(encoder.bytes == *standard);
        check_decode(&mut decoder, &encoder.bytes, &[]);
    }
}

#[test]
fn full_range_patterns_keep_every_ac_frequency_encodable() {
    // For each spatial frequency, pick the black/white block that maximises
    // its coefficient, then invert it. Exercise the strongest AC values
    // through the tuned quantizer as well as the unit steps at Q100.
    let wave = |x: usize, k: usize| (((2 * x + 1) * k) as f64 * std::f64::consts::PI / 16.0).cos();
    let width = 64 * 8;
    let mut pixels = vec![0; width * 16];
    for k in 0..64 {
        for y in 0..8 {
            for x in 0..8 {
                let i = y * width + k * 8 + x;
                let positive = wave(x, k % 8) * wave(y, k / 8) > 0.0;
                pixels[i] = if positive { 255 } else { 0 };
                pixels[i + 8 * width] = 255 - pixels[i];
            }
        }
    }
    let image = Yuv {
        planes: [&pixels; 3],
        strides: [width; 3],
        subsamp: Subsamp::None,
    };
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    for q in 76..=100 {
        encoder.compress(&image, width, 16, q).unwrap();
        check_decode(&mut decoder, &encoder.bytes, &[]);
    }
}

#[test]
fn unsupported_scan_restarts_from_the_original_bytes_then_recovers() {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    let data: Vec<_> = (0..128 * 32).map(|i| (i * 31 + i / 29) as u8).collect();
    let yuv = Yuv {
        planes: [&data; 3],
        strides: [128; 3],
        subsamp: Subsamp::Sub2x2,
    };
    encoder.compress(&yuv, 128, 32, 90).unwrap();
    for suffix in [&[][..], &[0x12, 0x34], &[0xff, 0xff], &[]] {
        // Superfluous bytes after all expected MCUs are tolerated by
        // libjpeg. Both early and late reader exits must preserve its output.
        check_decode(&mut decoder, &encoder.bytes, suffix);
    }
}

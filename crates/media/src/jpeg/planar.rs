//! Single-pass 4:2:0 compression with screen-oriented JPEG tables.
//! The public libjpeg interface exposes the tables and accepts raw MCU rows.
//! See planar.c for the compressor and its C-only error boundary.

use std::ffi::{c_int, c_void};
use std::ptr::NonNull;

use super::{Error, MAX_DIMENSION, Subsamp, Yuv};

unsafe extern "C" {
    fn teleport_420_new() -> *mut c_void;
    fn teleport_420_free(encoder: *mut c_void);
    fn teleport_420_encode(
        encoder: *mut c_void,
        width: u32,
        height: u32,
        planes: *const *const u8,
        strides: *const usize,
        quality: c_int,
        output: *mut u8,
        capacity: usize,
    ) -> usize;
}

struct Handle(NonNull<c_void>);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: this is the unique owner of a successful teleport_420_new.
        unsafe { teleport_420_free(self.0.as_ptr()) }
    }
}

#[derive(Default)]
pub(super) struct Encoder {
    handle: Option<Handle>,
    pub(super) bytes: Vec<u8>,
}

impl Encoder {
    pub(super) fn compress(
        &mut self,
        yuv: &Yuv<'_>,
        width: usize,
        rows: usize,
        quality: u8,
    ) -> Result<(), Error> {
        let bound = turbojpeg::compressed_buf_len(width, rows, Subsamp::Sub2x2)?;
        self.compress_into(yuv, width, rows, quality, bound)
    }

    fn compress_into(
        &mut self,
        yuv: &Yuv<'_>,
        width: usize,
        rows: usize,
        quality: u8,
        bound: usize,
    ) -> Result<(), Error> {
        // libjpeg reads complete horizontal MCUs. The final group of rows
        // is padded by repeating pointers in C, never by reading past a plane.
        assert_eq!(yuv.subsamp, Subsamp::Sub2x2);
        let valid = 1..=MAX_DIMENSION as usize;
        assert!(valid.contains(&width) && width.is_multiple_of(16) && valid.contains(&rows));
        assert!(bound > 0 && (1..=100).contains(&quality));
        for (p, (&stride, plane)) in yuv.strides.iter().zip(yuv.planes).enumerate() {
            let down = if p == 0 { 1 } else { 2 };
            let last = (rows - 1) / down;
            let bytes = width / down;
            assert!(
                stride >= bytes && plane.len() >= bytes && (plane.len() - bytes) / stride >= last
            );
        }
        let planes = yuv.planes.map(|plane| plane.as_ptr());
        self.bytes.clear();
        self.bytes
            .try_reserve_exact(bound)
            .map_err(|e| Error::Codec(e.to_string()))?;
        if self.handle.is_none() {
            // SAFETY: no preconditions. A null result owns nothing.
            self.handle = NonNull::new(unsafe { teleport_420_new() }).map(Handle);
        }
        let Some(handle) = &self.handle else {
            return Err(Error::Codec("could not create a 4:2:0 compressor".into()));
        };
        // SAFETY: the three planes cover every row as checked above. The
        // compressor is used exclusively and borrows inputs and destination
        // only for this call. It fails on reaching the output capacity.
        let len = unsafe {
            teleport_420_encode(
                handle.0.as_ptr(),
                width as u32,
                rows as u32,
                planes.as_ptr(),
                yuv.strides.as_ptr(),
                quality.into(),
                self.bytes.as_mut_ptr(),
                bound,
            )
        };
        if len == 0 || len > bound {
            self.handle = None;
            return Err(Error::Codec("4:2:0 compression failed".into()));
        }
        // SAFETY: the encoder wrote exactly this prefix of the allocation.
        unsafe { self.bytes.set_len(len) }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbojpeg::{Compressor, OutputBuf};

    fn image() -> Yuv<'static> {
        Yuv {
            planes: [&[64; 32 * 16], &[123; 16 * 8], &[170; 16 * 8]],
            strides: [32, 16, 16],
            subsamp: Subsamp::Sub2x2,
        }
    }

    #[test]
    fn short_output_discards_the_compressor_and_the_next_strip_succeeds() {
        let mut encoder = Encoder::default();
        let image = image();
        encoder.compress(&image, 32, 16, 90).unwrap();
        let expected = encoder.bytes.clone();
        let short = encoder.compress_into(&image, 32, 16, 90, 32);
        assert!(short.is_err());
        assert!(encoder.handle.is_none() && encoder.bytes.is_empty());
        encoder.compress(&image, 32, 16, 90).unwrap();
        assert_eq!(encoder.bytes, expected);
    }

    #[test]
    fn standard_settings_match_turbojpeg_even_after_switching_tables() {
        let mut encoder = Encoder::default();
        let mut turbo = Compressor::new().unwrap();
        let mut reference = OutputBuf::new_owned();
        let pixels: Vec<u8> = (0..32 * 24 * 3 / 2)
            .map(|i| (i * 37 + i / 17) as u8)
            .collect();
        let (y, chroma) = pixels.split_at(32 * 24);
        let (cb, cr) = chroma.split_at(16 * 12);
        let image = Yuv {
            planes: [y, cb, cr],
            strides: [32, 16, 16],
            subsamp: Subsamp::Sub2x2,
        };
        // 24 rows also exercises the short final MCU group of a 1080p frame.
        for quality in [90, 75, 95, 99, 81, 100, 98, 70] {
            encoder.compress(&image, 32, 24, quality).unwrap();
            turbo.set_quality(quality.into()).unwrap();
            super::super::compress_planes(&mut turbo, &mut reference, &image, 32, 24).unwrap();
            if (76..=98).contains(&quality) {
                assert_ne!(steps(&encoder.bytes), steps(&reference));
            } else {
                assert!(encoder.bytes == *reference, "quality {quality}");
            }
        }
    }

    // libjpeg writes each baseline quantization table in a DQT segment
    // of length 67 (two length bytes, one selector, 64 one-byte steps).
    fn steps(jpeg: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        for table in [0, 1] {
            let at = jpeg
                .windows(5)
                .position(|w| w == [0xff, 0xdb, 0, 67, table])
                .expect("missing DQT");
            result.extend_from_slice(&jpeg[at + 5..at + 69]);
        }
        result
    }

    fn luminance_ac(jpeg: &[u8]) -> &[u8] {
        // DHT, length 181, AC table 0, 16 code counts and 162 symbols.
        let marker = [0xff, 0xc4, 0, 181, 0x10];
        let at = jpeg
            .windows(marker.len())
            .position(|w| w == marker)
            .expect("missing luminance AC table")
            + marker.len();
        &jpeg[at..at + 16 + 162]
    }

    #[test]
    fn luminance_ac_codes_cover_every_baseline_symbol_once() {
        let mut encoder = Encoder::default();
        encoder.compress(&image(), 32, 16, 90).unwrap();
        let (counts, symbols) = luminance_ac(&encoder.bytes).split_at(16);
        let mut slots = 1;
        for &count in counts {
            slots = 2 * slots - i32::from(count);
            assert!(slots > 0, "oversubscribed or uses the all-ones code");
        }
        assert_eq!(counts.iter().copied().map(usize::from).sum::<usize>(), 162);
        let mut symbols = symbols.to_vec();
        symbols.sort_unstable();
        // End of block, 16 zeros, and each (zero run, magnitude size).
        let valid = (0..=u8::MAX).filter(|&s| s == 0 || s == 0xf0 || (1..=10).contains(&(s & 15)));
        assert!(symbols.into_iter().eq(valid));
    }

    #[test]
    fn quality_never_coarsens_any_coefficient_or_collapses_99_into_100() {
        let mut encoder = Encoder::default();
        let mut turbo = Compressor::new().unwrap();
        let mut reference = OutputBuf::new_owned();
        let image = image();
        let mut previous = vec![255; 128];
        for q in 1..=100 {
            encoder.compress(&image, 32, 16, q).unwrap();
            let current = steps(&encoder.bytes);
            assert!(
                current
                    .iter()
                    .zip(&previous)
                    .all(|(&c, &p)| c > 0 && c <= p),
                "quality {q}"
            );
            if q >= 90 {
                assert_ne!(current, previous, "quality {q}");
            }
            turbo.set_quality(q.into()).unwrap();
            super::super::compress_planes(&mut turbo, &mut reference, &image, 32, 16).unwrap();
            assert_eq!(
                luminance_ac(&encoder.bytes) != luminance_ac(&reference),
                (76..=95).contains(&q),
                "quality {q}"
            );
            let standard = steps(&reference);
            if q <= 75 || q >= 99 {
                assert_eq!(current, standard, "quality {q}");
            } else {
                // DC on both planes and the two lowest luma AC bands.
                assert_eq!(&current[..6], &standard[..6], "quality {q}");
                assert_eq!(current[64], standard[64], "quality {q}");
            }
            if q == 90 {
                assert_eq!(&current[65..70], &[3, 3, 4, 4, 4]);
            }
            previous = current;
        }
    }
}

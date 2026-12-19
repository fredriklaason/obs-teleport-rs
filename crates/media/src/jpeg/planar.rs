//! Single-pass planar YCbCr (4:2:0, 4:2:2, 4:4:4) compression with
//! screen-oriented JPEG tables, plus direct raw planar strip decoding.
//! Libjpeg owns headers, validation and the fallback codec. On supported CPUs
//! Rust codes baseline scans between the same integer SIMD transforms.
//! All calls that can longjmp stay inside planar.c.

#[cfg(test)]
mod comparison;
mod reader;
mod transform;
mod writer;

use std::ffi::{c_int, c_uint, c_void};
use std::ptr::NonNull;

use super::{Error, MAX_DIMENSION, Subsamp, Yuv};
use crate::strips;

// JPEG transmits each 8x8 block in zigzag order. The transform kernels
// take raster order and may require 32-byte alignment.
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

#[derive(Clone, Copy)]
#[repr(C, align(32))]
struct Block([i16; 64]);

const EMPTY: Block = Block([0; 64]);

/// One DHT, copied by planar.c. Tables always come in the order DC Y,
/// DC chroma, AC Y, AC chroma.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
struct Huffman {
    counts: [u8; 16],
    values: [u8; 256],
}

impl Huffman {
    const EMPTY: Self = Self {
        counts: [0; 16],
        values: [0; 256],
    };

    /// Walk canonical codes in increasing order of length, reserving
    /// the all-ones prefix for JPEG's padding bits.
    fn codes(&self, mut visit: impl FnMut(usize, usize, u8)) -> Option<()> {
        let mut values = self.values.iter();
        let mut code = 0;
        for (i, &count) in self.counts.iter().enumerate() {
            let width = i + 1;
            code *= 2;
            if code + usize::from(count) >= 1 << width {
                return None;
            }
            for _ in 0..count {
                visit(code, width, *values.next()?);
                code += 1;
            }
        }
        (code != 0).then_some(())
    }
}

unsafe extern "C" {
    fn teleport_420_new() -> *mut c_void;
    fn teleport_420_free(encoder: *mut c_void);
    fn teleport_planar_template(
        encoder: *mut c_void,
        h_samp: c_int,
        v_samp: c_int,
        quality: c_int,
        output: *mut u8,
        capacity: usize,
        steps: *mut [u16; 64],
        codes: *mut Huffman,
    ) -> usize;
    fn teleport_planar_encode(
        encoder: *mut c_void,
        width: u32,
        height: u32,
        h_samp: c_int,
        v_samp: c_int,
        planes: *const *const u8,
        strides: *const usize,
        quality: c_int,
        output: *mut u8,
        capacity: usize,
    ) -> usize;

    fn teleport_planar_decoder_new() -> *mut c_void;
    fn teleport_planar_decoder_free(decoder: *mut c_void);
    fn teleport_planar_decode(
        decoder: *mut c_void,
        header: *const u8,
        header_len: usize,
        entropy: *const u8,
        entropy_len: usize,
        plane_count: c_uint,
        planes: *const *mut u8,
        strides: *const usize,
        rows: *const usize,
        reader: *mut c_void,
        read_blocks: reader::ReadBlocks,
    ) -> c_int;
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
    writer: writer::Writer,
    pub(super) bytes: Vec<u8>,
}

impl Encoder {
    /// Whether `planar::Encoder` supports this subsampling and width (whole
    /// horizontal MCUs: 16 px for 4:2:0 / 4:2:2, 8 px for 4:4:4).
    pub(super) fn supports(subsamp: Subsamp, width: usize) -> bool {
        match subsamp {
            Subsamp::Sub2x2 | Subsamp::Sub2x1 => width.is_multiple_of(16),
            Subsamp::None => width.is_multiple_of(8),
            _ => false,
        }
    }

    pub(super) fn compress(
        &mut self,
        yuv: &Yuv<'_>,
        width: usize,
        rows: usize,
        quality: u8,
    ) -> Result<(), Error> {
        let bound = turbojpeg::compressed_buf_len(width, rows, yuv.subsamp)?;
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
        // is padded by repeating the final row, never by reading past a plane.
        let (h_samp, v_samp) = match yuv.subsamp {
            Subsamp::Sub2x2 => (2usize, 2usize),
            Subsamp::Sub2x1 => (2, 1),
            Subsamp::None => (1, 1),
            other => panic!("unsupported planar subsampling: {other:?}"),
        };
        let valid = 1..=MAX_DIMENSION as usize;
        assert!(
            valid.contains(&width) && width.is_multiple_of(h_samp * 8) && valid.contains(&rows)
        );
        assert!(bound > 0 && (1..=100).contains(&quality));
        for (p, (&stride, plane)) in yuv.strides.iter().zip(yuv.planes).enumerate() {
            let down_x = if p == 0 { 1 } else { h_samp };
            let down_y = if p == 0 { 1 } else { v_samp };
            let last = (rows - 1) / down_y;
            let bytes = width / down_x;
            assert!(
                stride >= bytes && plane.len() >= bytes && (plane.len() - bytes) / stride >= last
            );
        }
        self.bytes.clear();
        self.bytes
            .try_reserve_exact(bound)
            .map_err(|e| Error::Codec(e.to_string()))?;
        if self.handle.is_none() {
            // SAFETY: no preconditions. A null result owns nothing.
            self.handle = NonNull::new(unsafe { teleport_420_new() }).map(Handle);
        }
        let Some(handle) = &self.handle else {
            return Err(Error::Codec("could not create a planar compressor".into()));
        };
        if transform::available() {
            let result =
                self.writer
                    .encode(handle, yuv, (width, rows), quality, &mut self.bytes, bound);
            if result.is_err() {
                self.handle = None;
                self.bytes.clear();
            }
            return result;
        }
        let planes = yuv.planes.map(|plane| plane.as_ptr());
        // SAFETY: the three planes cover every row as checked above. The
        // compressor is used exclusively and borrows inputs and destination
        // only for this call. It fails on reaching the output capacity.
        let len = unsafe {
            teleport_planar_encode(
                handle.0.as_ptr(),
                width as u32,
                rows as u32,
                h_samp as c_int,
                v_samp as c_int,
                planes.as_ptr(),
                yuv.strides.as_ptr(),
                quality.into(),
                self.bytes.as_mut_ptr(),
                bound,
            )
        };
        if len == 0 || len > bound {
            self.handle = None;
            return Err(Error::Codec("planar compression failed".into()));
        }
        // SAFETY: the encoder wrote exactly this prefix of the allocation.
        unsafe { self.bytes.set_len(len) }
        Ok(())
    }
}

struct DecoderHandle(NonNull<c_void>);

// SAFETY: each lane owns its decoder handle exclusively and uses it on one
// thread at a time (`&mut self`).
unsafe impl Send for DecoderHandle {}

impl Drop for DecoderHandle {
    fn drop(&mut self) {
        // SAFETY: unique owner of a successful `teleport_planar_decoder_new`.
        unsafe { teleport_planar_decoder_free(self.0.as_ptr()) }
    }
}

pub(super) enum DecodeOutcome {
    Ok,
    /// Stride or sampling factor not handled by the direct raw planar path;
    /// caller should fall back to TurboJPEG.
    Fallback,
    Err(Error),
}

/// Borrowed strip header and entropy bytes passed to [`Decoder::decode_strip`].
pub(super) struct StripInput<'a> {
    pub(super) head: &'a strips::Head,
    pub(super) first: &'a [u8],
    pub(super) index: usize,
    pub(super) entropy: &'a [u8],
}

/// Raw planar strip decoder with DQT/DHT header-table reuse.
#[derive(Default)]
pub(super) struct Decoder {
    handle: Option<DecoderHandle>,
    reader: reader::Reader,
    /// Normalized header (height & DRI zeroed) currently loaded in `handle`.
    cached_header: Vec<u8>,
    /// Reusable scratch buffer for the patched full header or 33-byte mini header.
    work_header: Vec<u8>,
    #[cfg(test)]
    cache_hits: usize,
}

impl Decoder {
    /// Decodes a strip into `planes` without reassembling a JPEG.
    pub(super) fn decode_strip(
        &mut self,
        input: StripInput<'_>,
        planes: &mut [&mut [u8]],
        strides: [usize; 3],
        rows: [usize; 3],
    ) -> DecodeOutcome {
        let count = planes.len();
        if count != 1 && count != 3 {
            return DecodeOutcome::Err(Error::Codec("unsupported plane count".into()));
        }
        let mut pointers = [std::ptr::null_mut::<u8>(); 3];
        for (i, plane) in planes.iter_mut().enumerate().take(3) {
            if strides[i]
                .checked_mul(rows[i])
                .is_none_or(|n| plane.len() < n)
            {
                return DecodeOutcome::Err(Error::Codec("decode plane too small".into()));
            }
            pointers[i] = plane.as_mut_ptr();
        }

        let cache_hit =
            self.handle.is_some() && input.head.header_matches(&self.cached_header, input.first);
        if cache_hit {
            #[cfg(test)]
            {
                self.cache_hits += 1;
            }
            input
                .head
                .write_mini_header(input.first, input.index, &mut self.work_header);
        } else {
            // Recreate the handle on table changes so JPOOL_PERMANENT never
            // grows and no stale DQT/DHT tables survive across streams.
            self.cached_header.clear();
            self.handle = NonNull::new(unsafe { teleport_planar_decoder_new() }).map(DecoderHandle);
            input
                .head
                .write_header(input.first, input.index, &mut self.work_header);
        }
        let Some(handle) = &self.handle else {
            return DecodeOutcome::Err(Error::Codec("could not create a planar decoder".into()));
        };

        // SAFETY: `pointers[i]` has at least `strides[i] * rows[i]` writable
        // bytes (verified above), C verifies `downsampled_width <= strides[i]`,
        // `width_in_blocks * 8 <= strides[i]` and `downsampled_height <= rows[i]`
        // before writing, and `work_header`/`entropy` are read within bounds.
        let mut scan = self.reader.scan(input.entropy);
        let status = unsafe {
            teleport_planar_decode(
                handle.0.as_ptr(),
                self.work_header.as_ptr(),
                self.work_header.len(),
                input.entropy.as_ptr(),
                input.entropy.len(),
                count as c_uint,
                pointers.as_ptr(),
                strides.as_ptr(),
                rows.as_ptr(),
                (&raw mut scan).cast(),
                reader::read_blocks,
            )
        };
        match status {
            0 => {
                if !cache_hit {
                    input
                        .head
                        .write_normalized_header(input.first, &mut self.cached_header);
                }
                DecodeOutcome::Ok
            }
            -2 => DecodeOutcome::Fallback,
            _ => {
                self.handle = None;
                self.cached_header.clear();
                DecodeOutcome::Err(Error::Codec("planar JPEG decode failed".into()))
            }
        }
    }
}

impl Decoder {
    /// Decodes one JPEG (header written by `header`, borrowed `entropy`)
    /// straight into `pointers`. `tables` identifies the header's tables:
    /// while it matches the last successful decode's, `header` is asked for
    /// the 33-byte mini header (`full` false) and libjpeg keeps its tables.
    ///
    /// # Safety
    ///
    /// Each `pointers[i]` must address `rows[i]` rows `strides[i]` bytes
    /// apart, each with room for the plane's width in whole blocks.
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn decode_into(
        &mut self,
        tables: &[u8],
        header: &dyn Fn(bool, &mut Vec<u8>),
        entropy: &[u8],
        count: usize,
        pointers: [*mut u8; 3],
        strides: [usize; 3],
        rows: [usize; 3],
    ) -> DecodeOutcome {
        if count != 1 && count != 3 {
            return DecodeOutcome::Err(Error::Codec("unsupported plane count".into()));
        }
        let cache_hit = self.handle.is_some() && self.cached_header == tables;
        if !cache_hit {
            self.cached_header.clear();
            // SAFETY: no preconditions. A null result owns nothing.
            self.handle = NonNull::new(unsafe { teleport_planar_decoder_new() }).map(DecoderHandle);
        }
        header(!cache_hit, &mut self.work_header);
        let Some(handle) = &self.handle else {
            return DecodeOutcome::Err(Error::Codec("could not create a planar decoder".into()));
        };
        // SAFETY: the caller vouches for the planes; C checks the header's
        // plane sizes against `strides` and `rows` before writing.
        let mut scan = self.reader.scan(entropy);
        let status = unsafe {
            teleport_planar_decode(
                handle.0.as_ptr(),
                self.work_header.as_ptr(),
                self.work_header.len(),
                entropy.as_ptr(),
                entropy.len(),
                count as c_uint,
                pointers.as_ptr(),
                strides.as_ptr(),
                rows.as_ptr(),
                (&raw mut scan).cast(),
                reader::read_blocks,
            )
        };
        match status {
            0 => {
                if !cache_hit {
                    self.cached_header.extend_from_slice(tables);
                }
                DecodeOutcome::Ok
            }
            -2 => DecodeOutcome::Fallback,
            _ => {
                self.handle = None;
                self.cached_header.clear();
                DecodeOutcome::Err(Error::Codec("planar JPEG decode failed".into()))
            }
        }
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
        // Switching subsampling (4:4:4 and 4:2:2) on the same compressor handle
        // matches TurboJPEG bit-for-bit at standard qualities (75, 100) and
        // applies custom tables at 90.
        let full: Vec<u8> = (0..32 * 24).map(|i| (i * 41 + i / 13) as u8).collect();
        let half: Vec<u8> = (0..16 * 24).map(|i| (i * 29 + i / 11) as u8).collect();
        for (subsamp, u, v, c_stride) in [
            (Subsamp::None, full.as_slice(), full.as_slice(), 32usize),
            (Subsamp::Sub2x1, half.as_slice(), half.as_slice(), 16usize),
        ] {
            let img = Yuv {
                planes: [&full, u, v],
                strides: [32, c_stride, c_stride],
                subsamp,
            };
            for quality in [75, 90, 100] {
                encoder.compress(&img, 32, 24, quality).unwrap();
                turbo.set_quality(quality.into()).unwrap();
                super::super::compress_planes(&mut turbo, &mut reference, &img, 32, 24).unwrap();
                if quality == 90 {
                    assert_ne!(steps(&encoder.bytes), steps(&reference));
                } else {
                    assert!(encoder.bytes == *reference, "{subsamp:?} quality {quality}");
                }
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

    #[test]
    fn planar_strip_decoder_reuses_tables_across_strips_and_reloads_on_quality_change() {
        let (w, h) = (64usize, 64usize);
        let y_src: Vec<u8> = (0..w * h).map(|i| ((i * 13 + i / 7) % 256) as u8).collect();
        let u_src: Vec<u8> = (0..(w / 2) * (h / 2))
            .map(|i| ((i * 29 + 40) % 256) as u8)
            .collect();
        let v_src: Vec<u8> = (0..(w / 2) * (h / 2))
            .map(|i| ((i * 17 + 160) % 256) as u8)
            .collect();
        let planes = [
            crate::frame::Plane {
                data: &y_src,
                linesize: w,
            },
            crate::frame::Plane {
                data: &u_src,
                linesize: w / 2,
            },
            crate::frame::Plane {
                data: &v_src,
                linesize: w / 2,
            },
        ];
        let frame = crate::frame::FrameRef::new(
            crate::format::PixelFormat::I420,
            w as u32,
            h as u32,
            &planes,
        )
        .unwrap();

        let mut enc = super::super::Encoder::new().unwrap();
        let mut dec = Decoder::default();

        for (round, quality) in [90u8, 90, 82].into_iter().enumerate() {
            let mut jpeg = Vec::new();
            enc.encode_parts(&frame, quality, &mut jpeg, &mut |_| {})
                .unwrap();
            let cuts = strips::split(&jpeg).expect("64x64 splits into strips");
            assert!(cuts.head.strips.len() >= 2);
            let reference = turbojpeg::decompress_to_yuv(&jpeg).unwrap();
            let hits_before = dec.cache_hits;

            for (k, strip) in cuts.head.strips.iter().enumerate() {
                let mut y = vec![0u8; w * strip.rows];
                let mut u = vec![0u8; (w / 2) * (strip.rows / 2)];
                let mut v = vec![0u8; (w / 2) * (strip.rows / 2)];
                let outcome = dec.decode_strip(
                    StripInput {
                        head: &cuts.head,
                        first: &jpeg,
                        index: k,
                        entropy: cuts.strip_data(&jpeg, k),
                    },
                    &mut [&mut y, &mut u, &mut v],
                    [w, w / 2, w / 2],
                    [strip.rows, strip.rows / 2, strip.rows / 2],
                );
                assert!(matches!(outcome, DecodeOutcome::Ok));
                // Verify bit-exact luma rows against whole-frame TurboJPEG decode.
                let ref_y = &reference.pixels[strip.y * w..(strip.y + strip.rows) * w];
                assert_eq!(y, ref_y, "round {round} quality {quality} strip {k}");
            }

            let expected_new_hits = match round {
                0 => cuts.head.strips.len() - 1, // strip 0 loads tables, rest hit cache
                1 => cuts.head.strips.len(),     // same quality: every strip hits cache
                _ => cuts.head.strips.len() - 1, // quality changed: strip 0 reloads, rest hit
            };
            assert_eq!(
                dec.cache_hits - hits_before,
                expected_new_hits,
                "round {round} quality {quality}"
            );
        }
    }
}

//! Planar YUV views for the encoder.
//!
//! libjpeg-turbo compresses planar YUV from separate planes with their own
//! strides, but it reads every luma row and column up to the next multiple of
//! the chroma subsampling factor. Planar and NV12 luma whose size is already
//! a multiple is passed through without copying; odd-sized luma is copied
//! into scratch with its last column and row repeated. NV12 chroma and packed
//! 4:2:2 frames are split strip by strip on the threads that code the strips.
//! Both honour `linesize`.

use turbojpeg::Subsamp;

use crate::frame::{FrameRef, Plane};

/// Three planes and their strides, ready for `tj3CompressFromYUVPlanes8`.
pub(crate) struct Yuv<'a> {
    pub(crate) planes: [&'a [u8]; 3],
    pub(crate) strides: [usize; 3],
    pub(crate) subsamp: Subsamp,
}

impl<'a> Yuv<'a> {
    /// The planes from luma row `y` on; `y` starts an MCU row, so chroma
    /// rows divide evenly.
    pub(crate) fn rows_from(&self, y: usize) -> Yuv<'a> {
        let chroma_y = y / self.subsamp.height();
        let [y_plane, u_plane, v_plane] = self.planes;
        let [y_stride, u_stride, v_stride] = self.strides;
        Yuv {
            planes: [
                &y_plane[y * y_stride..],
                &u_plane[chroma_y * u_stride..],
                &v_plane[chroma_y * v_stride..],
            ],
            strides: self.strides,
            subsamp: self.subsamp,
        }
    }
}

/// Byte positions of Y0, U, Y1 and V inside one packed 4:2:2 macropixel.
#[derive(Clone, Copy)]
pub(crate) struct Packed422 {
    y0: usize,
    u: usize,
    y1: usize,
    v: usize,
}

pub(crate) const YUY2: Packed422 = Packed422 {
    y0: 0,
    u: 1,
    y1: 2,
    v: 3,
};
pub(crate) const UYVY: Packed422 = Packed422 {
    u: 0,
    y0: 1,
    v: 2,
    y1: 3,
};
pub(crate) const YVYU: Packed422 = Packed422 {
    y0: 0,
    v: 1,
    y1: 2,
    u: 3,
};

/// Scratch planes reused across frames.
#[derive(Debug, Default)]
pub(crate) struct Scratch {
    planes: [Vec<u8>; 3],
}

/// I420 (`Sub2x2`), I422 (`Sub2x1`) or I444 (`None`) frames, read in place
/// unless odd luma needs padding.
pub(crate) fn planar<'a>(
    frame: &FrameRef<'a>,
    subsamp: Subsamp,
    scratch: &'a mut Scratch,
) -> Yuv<'a> {
    let (y, width, height) = frame.plane(0);
    let (u, _, _) = frame.plane(1);
    let (v, _, _) = frame.plane(2);
    let padded_width = width.next_multiple_of(subsamp.width());
    let padded_height = height.next_multiple_of(subsamp.height());
    let (luma, luma_stride) = if padded_width == width && padded_height == height {
        (y.data, y.linesize)
    } else {
        let dst = sized(&mut scratch.planes[0], padded_width, padded_height);
        copy_rows(dst, padded_width, y, width, height);
        replicate_edges(dst, padded_width, width, height);
        (&*dst, padded_width)
    };
    Yuv {
        planes: [luma, u.data, v.data],
        strides: [luma_stride, u.linesize, v.linesize],
        subsamp,
    }
}

/// NV12 as the encoder reads it: luma in place unless odd, chroma still
/// interleaved. Each strip splits its own chroma rows ([`Nv12::strip`]) on
/// the thread that codes it, so the split runs in parallel, the first strip
/// starts at once, and the planes are still in that core's cache when
/// libjpeg-turbo reads them.
pub(crate) struct Nv12<'a> {
    luma: &'a [u8],
    luma_stride: usize,
    uv: Plane<'a>,
    chroma_width: usize,
}

/// One strip's split planes, reused across frames (`luma` is only allocated
/// for packed 4:2:2; NV12 reads luma in place and uses `cb`/`cr` only).
#[derive(Debug, Default)]
pub(crate) struct Chroma {
    luma: Vec<u8>,
    cb: Vec<u8>,
    cr: Vec<u8>,
}

pub(crate) fn nv12<'a>(frame: &FrameRef<'a>, scratch: &'a mut Scratch) -> Nv12<'a> {
    let (y, width, height) = frame.plane(0);
    let (uv, uv_bytes, _) = frame.plane(1);
    let padded_width = width.next_multiple_of(2);
    let padded_height = height.next_multiple_of(2);

    let (luma, luma_stride) = if padded_width == width && padded_height == height {
        (y.data, y.linesize)
    } else {
        let luma = sized(&mut scratch.planes[0], padded_width, padded_height);
        copy_rows(luma, padded_width, y, width, height);
        replicate_edges(luma, padded_width, width, height);
        (&*luma, padded_width)
    };
    Nv12 {
        luma,
        luma_stride,
        uv,
        chroma_width: uv_bytes / 2,
    }
}

impl<'a> Nv12<'a> {
    /// I420 planes for the `rows` luma rows from row `y` (even, as strips
    /// start on MCU rows): luma read in place, the chroma rows they need
    /// split into `chroma`.
    pub(crate) fn strip<'c>(&'c self, y: usize, rows: usize, chroma: &'c mut Chroma) -> Yuv<'c> {
        let width = self.chroma_width;
        let first = y / 2;
        let count = rows.div_ceil(2);
        let cb = sized(&mut chroma.cb, width, count);
        let cr = sized(&mut chroma.cr, width, count);
        let rows = cb.chunks_exact_mut(width).zip(cr.chunks_exact_mut(width));
        for (row, (cb_row, cr_row)) in rows.enumerate() {
            split_uv_row(self.uv.row(first + row, width * 2), cb_row, cr_row);
        }
        Yuv {
            planes: [&self.luma[y * self.luma_stride..], cb, cr],
            strides: [self.luma_stride, width, width],
            subsamp: Subsamp::Sub2x2,
        }
    }
}

/// Packed 4:2:2 (YUY2, UYVY, YVYU) split strip by strip on the threads that
/// code the strips, just like [`Nv12`].
pub(crate) struct Packed422Frame<'a> {
    src: Plane<'a>,
    order: Packed422,
    width: usize,
    row_bytes: usize,
    chroma_width: usize,
    padded_width: usize,
}

pub(crate) fn packed_422<'a>(frame: &FrameRef<'a>, order: Packed422) -> Packed422Frame<'a> {
    let (src, row_bytes, _height) = frame.plane(0);
    let width = frame.width() as usize;
    let chroma_width = row_bytes / 4;
    let padded_width = chroma_width * 2;
    Packed422Frame {
        src,
        order,
        width,
        row_bytes,
        chroma_width,
        padded_width,
    }
}

impl Packed422Frame<'_> {
    /// I422 planes for the `rows` rows starting at `y`, split into `planes`.
    pub(crate) fn strip<'c>(&self, y: usize, rows: usize, planes: &'c mut Chroma) -> Yuv<'c> {
        let padded_width = self.padded_width;
        let chroma_width = self.chroma_width;
        let luma = sized(&mut planes.luma, padded_width, rows);
        let cb = sized(&mut planes.cb, chroma_width, rows);
        let cr = sized(&mut planes.cr, chroma_width, rows);

        let dst_rows = luma
            .chunks_exact_mut(padded_width)
            .zip(cb.chunks_exact_mut(chroma_width))
            .zip(cr.chunks_exact_mut(chroma_width));
        for (row, ((luma_row, cb_row), cr_row)) in dst_rows.enumerate() {
            split_packed422_row(
                self.src.row(y + row, self.row_bytes),
                self.order,
                luma_row,
                cb_row,
                cr_row,
            );
        }
        // An odd width's last Y1 is padding inside the macropixel.
        replicate_edges(luma, padded_width, self.width, rows);

        Yuv {
            planes: [luma, cb, cr],
            strides: [padded_width, chroma_width, chroma_width],
            subsamp: Subsamp::Sub2x1,
        }
    }
}

/// Resizes `buf` to `rows` rows of `stride` bytes, keeping its allocation.
fn sized(buf: &mut Vec<u8>, stride: usize, rows: usize) -> &mut [u8] {
    buf.resize(stride * rows, 0);
    buf
}

/// Copies `rows` rows of `width` bytes from `src` into `dst` rows `stride` apart.
fn copy_rows(dst: &mut [u8], stride: usize, src: Plane<'_>, width: usize, rows: usize) {
    for (y, dst_row) in dst.chunks_exact_mut(stride).take(rows).enumerate() {
        dst_row[..width].copy_from_slice(src.row(y, width));
    }
}

/// Fills columns from `width` and rows from `rows` to the end of `dst` by
/// repeating the last real column and row.
fn replicate_edges(dst: &mut [u8], stride: usize, width: usize, rows: usize) {
    if width < stride {
        for row in dst.chunks_exact_mut(stride).take(rows) {
            let last = row[width - 1];
            row[width..].fill(last);
        }
    }
    let total_rows = dst.len() / stride;
    for y in rows..total_rows {
        dst.copy_within((y - 1) * stride..y * stride, y * stride);
    }
}

/// Deinterleaves `src` (`width * 2` bytes of `[U, V]` pairs) into `cb` and `cr`.
fn split_uv_row(src: &[u8], cb: &mut [u8], cr: &mut [u8]) {
    let width = cb.len().min(cr.len()).min(src.len() / 2);
    let mut i = 0usize;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vld2q_u8, vst1q_u8};
        while i + 16 <= width {
            // SAFETY: `i + 16 <= width` guarantees `2 * (i + 16) <= src.len()`
            // and `i + 16 <= cb.len(), cr.len()`. NEON is baseline on aarch64.
            unsafe {
                let uv = vld2q_u8(src.as_ptr().add(i * 2));
                vst1q_u8(cb.as_mut_ptr().add(i), uv.0);
                vst1q_u8(cr.as_mut_ptr().add(i), uv.1);
            }
            i += 16;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{
            _mm_and_si128, _mm_loadu_si128, _mm_packus_epi16, _mm_set1_epi16, _mm_srli_epi16,
            _mm_storeu_si128,
        };
        // SAFETY: SSE2 is baseline on x86_64; bounds checked by `i + 16 <= width`.
        unsafe {
            let mask = _mm_set1_epi16(0x00FF);
            while i + 16 <= width {
                let lo = _mm_loadu_si128(src.as_ptr().add(i * 2).cast());
                let hi = _mm_loadu_si128(src.as_ptr().add(i * 2 + 16).cast());
                let u = _mm_packus_epi16(_mm_and_si128(lo, mask), _mm_and_si128(hi, mask));
                let v = _mm_packus_epi16(_mm_srli_epi16(lo, 8), _mm_srli_epi16(hi, 8));
                _mm_storeu_si128(cb.as_mut_ptr().add(i).cast(), u);
                _mm_storeu_si128(cr.as_mut_ptr().add(i).cast(), v);
                i += 16;
            }
        }
    }

    while i < width {
        cb[i] = src[i * 2];
        cr[i] = src[i * 2 + 1];
        i += 1;
    }
}

/// Splits one packed 4:2:2 row (`chroma_width * 4` bytes) into planar luma, Cb, Cr.
fn split_packed422_row(
    src: &[u8],
    order: Packed422,
    luma: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
) {
    let chroma_width = cb
        .len()
        .min(cr.len())
        .min(luma.len() / 2)
        .min(src.len() / 4);
    let mut i = 0usize;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{uint8x16x2_t, vld4q_u8, vst1q_u8, vst2q_u8};
        while i + 16 <= chroma_width {
            // SAFETY: `i + 16 <= chroma_width` guarantees 64 readable bytes in
            // `src`, 32 writable bytes in `luma`, and 16 each in `cb`/`cr`.
            unsafe {
                let lanes = vld4q_u8(src.as_ptr().add(i * 4));
                let pick = [lanes.0, lanes.1, lanes.2, lanes.3];
                let y_interleaved = uint8x16x2_t(pick[order.y0], pick[order.y1]);
                vst2q_u8(luma.as_mut_ptr().add(i * 2), y_interleaved);
                vst1q_u8(cb.as_mut_ptr().add(i), pick[order.u]);
                vst1q_u8(cr.as_mut_ptr().add(i), pick[order.v]);
            }
            i += 16;
        }
    }

    while i < chroma_width {
        let px = &src[i * 4..i * 4 + 4];
        luma[i * 2] = px[order.y0];
        luma[i * 2 + 1] = px[order.y1];
        cb[i] = px[order.u];
        cr[i] = px[order.v];
        i += 1;
    }
}

/// Returns `true` if every 4-byte pixel in `row` (`width * 4` bytes) has alpha
/// (byte 3) equal to 255.
pub(crate) fn row_is_opaque(row: &[u8]) -> bool {
    let pixels = row.len() / 4;
    let mut i = 0usize;

    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vld4q_u8, vminvq_u8};
        while i + 16 <= pixels {
            // SAFETY: `i + 16 <= pixels` guarantees 64 readable bytes.
            let min_alpha = unsafe { vminvq_u8(vld4q_u8(row.as_ptr().add(i * 4)).3) };
            if min_alpha != 255 {
                return false;
            }
            i += 16;
        }
    }

    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{
            _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi32,
        };
        // SAFETY: SSE2 is baseline on x86_64; bounds checked by `i + 4 <= pixels`.
        unsafe {
            let alpha_mask = _mm_set1_epi32(0xFF00_0000u32 as i32);
            while i + 4 <= pixels {
                let v = _mm_loadu_si128(row.as_ptr().add(i * 4).cast());
                let eq = _mm_cmpeq_epi8(_mm_and_si128(v, alpha_mask), alpha_mask);
                if (_mm_movemask_epi8(eq) & 0x8888) != 0x8888 {
                    return false;
                }
                i += 4;
            }
        }
    }

    while i < pixels {
        if row[i * 4 + 3] != 255 {
            return false;
        }
        i += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simd_split_uv_and_packed422_match_scalar_across_all_tail_widths() {
        for width in 0..=67usize {
            let src: Vec<u8> = (0..width * 2)
                .map(|k| ((k * 37 + 11) % 256) as u8)
                .collect();
            let (mut cb, mut cr) = (vec![0u8; width], vec![0u8; width]);
            split_uv_row(&src, &mut cb, &mut cr);
            for i in 0..width {
                assert_eq!(cb[i], src[i * 2], "uv cb width={width} i={i}");
                assert_eq!(cr[i], src[i * 2 + 1], "uv cr width={width} i={i}");
            }

            let src4: Vec<u8> = (0..width * 4).map(|k| ((k * 53 + 7) % 256) as u8).collect();
            for order in [YUY2, UYVY, YVYU] {
                let (mut y, mut u, mut v) =
                    (vec![0u8; width * 2], vec![0u8; width], vec![0u8; width]);
                split_packed422_row(&src4, order, &mut y, &mut u, &mut v);
                for i in 0..width {
                    let px = &src4[i * 4..i * 4 + 4];
                    assert_eq!(y[i * 2], px[order.y0], "422 y0 width={width} i={i}");
                    assert_eq!(y[i * 2 + 1], px[order.y1], "422 y1 width={width} i={i}");
                    assert_eq!(u[i], px[order.u], "422 u width={width} i={i}");
                    assert_eq!(v[i], px[order.v], "422 v width={width} i={i}");
                }
            }
        }
    }

    #[test]
    fn simd_row_is_opaque_detects_single_transparent_pixel_at_any_position() {
        for pixels in 0..=67usize {
            let mut row = vec![255u8; pixels * 4];
            for p in 0..pixels {
                row[p * 4] = (p % 251) as u8;
                row[p * 4 + 1] = ((p * 3) % 251) as u8;
                row[p * 4 + 2] = ((p * 7) % 251) as u8;
            }
            assert!(row_is_opaque(&row), "all opaque pixels={pixels}");
            for p in 0..pixels {
                row[p * 4 + 3] = 254;
                assert!(!row_is_opaque(&row), "pixels={pixels} transparent at {p}");
                row[p * 4 + 3] = 255;
            }
        }
    }
}

//! Planar YUV views for the encoder.
//!
//! libjpeg-turbo compresses planar YUV from separate planes with their own
//! strides, but it reads every luma row and column up to the next multiple of
//! the chroma subsampling factor. Planar and NV12 luma whose size is already
//! a multiple is passed through without copying; odd-sized luma is copied
//! into scratch with its last column and row repeated. NV12 chroma is split
//! strip by strip on the threads that code the strips; packed 4:2:2 is split
//! into scratch planes up front. Both honour `linesize`.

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

/// One strip's Cb and Cr planes, reused across frames.
#[derive(Debug, Default)]
pub(crate) struct Chroma {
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
            let (pairs, _) = self.uv.row(first + row, width * 2).as_chunks::<2>();
            for ((&[u, v], cb), cr) in pairs.iter().zip(cb_row.iter_mut()).zip(cr_row.iter_mut()) {
                *cb = u;
                *cr = v;
            }
        }
        Yuv {
            planes: [&self.luma[y * self.luma_stride..], cb, cr],
            strides: [self.luma_stride, width, width],
            subsamp: Subsamp::Sub2x2,
        }
    }
}

/// Packed 4:2:2 (YUY2, UYVY, YVYU) split into I422 planes.
pub(crate) fn packed_422<'a>(
    frame: &FrameRef<'_>,
    order: Packed422,
    scratch: &'a mut Scratch,
) -> Yuv<'a> {
    let (src, row_bytes, height) = frame.plane(0);
    let width = frame.width() as usize;
    let chroma_width = row_bytes / 4;
    let padded_width = chroma_width * 2;
    let [luma, cb, cr] = &mut scratch.planes;
    let luma = sized(luma, padded_width, height);
    let cb = sized(cb, chroma_width, height);
    let cr = sized(cr, chroma_width, height);

    let rows = luma
        .chunks_exact_mut(padded_width)
        .zip(cb.chunks_exact_mut(chroma_width))
        .zip(cr.chunks_exact_mut(chroma_width));
    for (row, ((luma_row, cb_row), cr_row)) in rows.enumerate() {
        let (pixels, _) = src.row(row, row_bytes).as_chunks::<4>();
        let (luma_pairs, _) = luma_row.as_chunks_mut::<2>();
        let dst = luma_pairs
            .iter_mut()
            .zip(cb_row.iter_mut())
            .zip(cr_row.iter_mut());
        for (px, ((y, cb), cr)) in pixels.iter().zip(dst) {
            y[0] = px[order.y0];
            y[1] = px[order.y1];
            *cb = px[order.u];
            *cr = px[order.v];
        }
    }
    // An odd width's last Y1 is padding inside the macropixel.
    replicate_edges(luma, padded_width, width, height);

    Yuv {
        planes: [luma, cb, cr],
        strides: [padded_width, chroma_width, chroma_width],
        subsamp: Subsamp::Sub2x1,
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

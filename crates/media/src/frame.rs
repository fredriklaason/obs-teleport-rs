//! Borrowed and owned video frames whose planes carry their real row stride.

use std::fmt;

use crate::format::{self, MAX_DIMENSION, PixelFormat};

/// Most planes any [`PixelFormat`] has.
pub(crate) const MAX_PLANES: usize = 4;

/// Row alignment [`OwnedFrame`] gives its planes.
const OWNED_ALIGN: usize = 32;

/// One plane of a frame: `data` starts at the first row, rows are `linesize`
/// bytes apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub linesize: usize,
}

impl<'a> Plane<'a> {
    /// Samples of row `y`, without padding. Callers stay within the validated
    /// rows of a [`FrameRef`].
    pub(crate) fn row(&self, y: usize, row_bytes: usize) -> &'a [u8] {
        let start = y * self.linesize;
        &self.data[start..start + row_bytes]
    }
}

/// Why a frame was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// Width or height is 0 or above [`MAX_DIMENSION`].
    InvalidDimensions { width: u32, height: u32 },
    /// The format needs `expected` planes.
    PlaneCount { expected: usize, actual: usize },
    /// A plane's rows overlap.
    LinesizeTooSmall {
        plane: usize,
        linesize: usize,
        row_bytes: usize,
    },
    /// A plane holds fewer bytes than `linesize * (rows - 1) + row_bytes`.
    PlaneTooShort {
        plane: usize,
        len: usize,
        required: usize,
    },
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::InvalidDimensions { width, height } => {
                write!(
                    f,
                    "frame size {width}x{height} is outside 1..={MAX_DIMENSION}"
                )
            }
            FrameError::PlaneCount { expected, actual } => {
                write!(f, "format needs {expected} planes, got {actual}")
            }
            FrameError::LinesizeTooSmall {
                plane,
                linesize,
                row_bytes,
            } => {
                write!(
                    f,
                    "plane {plane}: linesize {linesize} is below row size {row_bytes}"
                )
            }
            FrameError::PlaneTooShort {
                plane,
                len,
                required,
            } => {
                write!(f, "plane {plane}: {len} bytes, needs {required}")
            }
        }
    }
}

impl std::error::Error for FrameError {}

/// A validated, borrowed frame: every plane holds all its rows.
#[derive(Debug, Clone, Copy)]
pub struct FrameRef<'a> {
    format: PixelFormat,
    width: u32,
    height: u32,
    planes: [Plane<'a>; MAX_PLANES],
}

impl<'a> FrameRef<'a> {
    /// Checks dimensions, plane count, and that each plane holds
    /// `linesize * (rows - 1) + row_bytes` bytes with `linesize >= row_bytes`.
    pub fn new(
        format: PixelFormat,
        width: u32,
        height: u32,
        planes: &[Plane<'a>],
    ) -> Result<FrameRef<'a>, FrameError> {
        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return Err(FrameError::InvalidDimensions { width, height });
        }
        let expected = format::plane_count(format);
        if planes.len() != expected {
            return Err(FrameError::PlaneCount {
                expected,
                actual: planes.len(),
            });
        }
        let mut stored = [Plane::default(); MAX_PLANES];
        for (index, plane) in planes.iter().enumerate() {
            let row_bytes = format::row_bytes(format, width, index);
            let rows = format::plane_rows(format, height, index);
            if plane.linesize < row_bytes {
                return Err(FrameError::LinesizeTooSmall {
                    plane: index,
                    linesize: plane.linesize,
                    row_bytes,
                });
            }
            let required = plane
                .linesize
                .checked_mul(rows - 1)
                .and_then(|n| n.checked_add(row_bytes))
                .unwrap_or(usize::MAX);
            if plane.data.len() < required {
                return Err(FrameError::PlaneTooShort {
                    plane: index,
                    len: plane.data.len(),
                    required,
                });
            }
            stored[index] = *plane;
        }
        Ok(FrameRef {
            format,
            width,
            height,
            planes: stored,
        })
    }

    pub fn format(&self) -> PixelFormat {
        self.format
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The format's planes, in order.
    pub fn planes(&self) -> &[Plane<'a>] {
        &self.planes[..format::plane_count(self.format)]
    }

    /// Plane `index` with its row size and row count.
    pub(crate) fn plane(&self, index: usize) -> (Plane<'a>, usize, usize) {
        (
            self.planes[index],
            format::row_bytes(self.format, self.width, index),
            format::plane_rows(self.format, self.height, index),
        )
    }
}

/// Where one plane of an [`OwnedFrame`] lives in its buffer.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PlaneLayout {
    pub(crate) offset: usize,
    pub(crate) linesize: usize,
}

/// A frame that owns its pixels. Refilling it with a frame of the same format
/// and size reuses the allocation.
#[derive(Debug, Default)]
pub struct OwnedFrame {
    /// `None` until the first fill.
    shape: Option<(PixelFormat, u32, u32)>,
    layout: [PlaneLayout; MAX_PLANES],
    buf: Vec<u8>,
}

impl OwnedFrame {
    /// An empty frame; [`as_frame_ref`](Self::as_frame_ref) returns `None`
    /// until it is filled.
    pub fn new() -> OwnedFrame {
        OwnedFrame::default()
    }

    /// Storage kept by this frame, including row padding and reusable capacity.
    pub fn allocated_bytes(&self) -> usize {
        self.buf.capacity()
    }

    /// Copies `frame` row by row; each plane gets a 32-byte aligned linesize.
    pub fn copy_from(&mut self, frame: &FrameRef<'_>) {
        let format = frame.format();
        let mut layout = [PlaneLayout::default(); MAX_PLANES];
        let mut total = 0;
        for (index, slot) in layout
            .iter_mut()
            .enumerate()
            .take(format::plane_count(format))
        {
            let (_, row_bytes, rows) = frame.plane(index);
            let linesize = row_bytes.next_multiple_of(OWNED_ALIGN);
            *slot = PlaneLayout {
                offset: total,
                linesize,
            };
            total += linesize * rows;
        }
        let buf = self.prepare(format, frame.width(), frame.height(), layout, total);
        for (index, slot) in layout.iter().enumerate().take(format::plane_count(format)) {
            let (src, row_bytes, rows) = frame.plane(index);
            if src.linesize == row_bytes && slot.linesize == row_bytes {
                let bytes = row_bytes * rows;
                buf[slot.offset..slot.offset + bytes].copy_from_slice(&src.data[..bytes]);
                continue;
            }
            for y in 0..rows {
                let start = slot.offset + y * slot.linesize;
                buf[start..start + row_bytes].copy_from_slice(src.row(y, row_bytes));
            }
        }
    }

    /// Copies `frame` like [`copy_from`](Self::copy_from), unpremultiplying
    /// RGB channels by alpha for packed 8-bit `BGRA`/`RGBA` frames (such as
    /// premultiplied GPU render targets like `obs_view`) so straight-alpha
    /// receivers do not darken semi-transparent edges. Other formats are copied
    /// unchanged.
    pub fn copy_from_unpremultiplied(&mut self, frame: &FrameRef<'_>) {
        let format = frame.format();
        if !matches!(format, PixelFormat::Bgra | PixelFormat::Rgba) {
            self.copy_from(frame);
            return;
        }
        // Fixed-point reciprocals: `recip[a] = ceil(255 * 2^16 / a)`.
        // Matches exact rounded `(c * 255 + a / 2) / a` across all 65,536 `(c, a)` pairs.
        const RECIP: [u32; 256] = {
            let mut table = [0u32; 256];
            let mut a = 1usize;
            while a < 256 {
                table[a] = (255u32 << 16).div_ceil(a as u32);
                a += 1;
            }
            table
        };
        let Some((dst, dst_linesize)) = self.packed_mut(format, frame.width(), frame.height())
        else {
            return;
        };
        let (src, row_bytes, rows) = frame.plane(0);
        for y in 0..rows {
            let src_row = src.row(y, row_bytes).as_chunks::<4>().0;
            let dst_row = dst[y * dst_linesize..][..row_bytes].as_chunks_mut::<4>().0;
            for (d, &[c0, c1, c2, a]) in dst_row.iter_mut().zip(src_row) {
                *d = match a {
                    255 => [c0, c1, c2, 255],
                    0 => [0, 0, 0, 0],
                    a => {
                        let r = RECIP[usize::from(a)];
                        let unpre =
                            |c: u8| (((u32::from(c) * r + (1 << 15)) >> 16).min(255)) as u8;
                        [unpre(c0), unpre(c1), unpre(c2), a]
                    }
                };
            }
        }
    }

    /// Shapes this frame as `width`×`height` of the one-plane packed
    /// `format` and returns its pixels, rows `linesize` apart, for the caller
    /// to fill in place of [`copy_from`](Self::copy_from), keeping the
    /// allocation as it does. `None` for a format with more planes or a size
    /// [`FrameRef::new`] rejects.
    pub fn packed_mut(
        &mut self,
        format: PixelFormat,
        width: u32,
        height: u32,
    ) -> Option<(&mut [u8], usize)> {
        if format::plane_count(format) != 1
            || !(1..=MAX_DIMENSION).contains(&width)
            || !(1..=MAX_DIMENSION).contains(&height)
        {
            return None;
        }
        let linesize = format::row_bytes(format, width, 0).next_multiple_of(OWNED_ALIGN);
        let mut layout = [PlaneLayout::default(); MAX_PLANES];
        layout[0].linesize = linesize;
        let len = linesize * format::plane_rows(format, height, 0);
        let buf = self.prepare(format, width, height, layout, len);
        Some((buf, linesize))
    }

    /// Shapes this frame as `width`×`height` of `format` and returns each of
    /// its planes with their linesize, for the caller to fill in place of
    /// [`copy_from`](Self::copy_from), keeping the allocation as it does;
    /// planes the format does not have are empty. Each plane's linesize is
    /// its row size rounded up to 32 bytes. `None` for a size
    /// [`FrameRef::new`] rejects.
    pub fn planes_mut(
        &mut self,
        format: PixelFormat,
        width: u32,
        height: u32,
    ) -> Option<[(&mut [u8], usize); MAX_PLANES]> {
        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return None;
        }
        let count = format::plane_count(format);
        let mut layout = [PlaneLayout::default(); MAX_PLANES];
        let mut total = 0;
        for (index, slot) in layout.iter_mut().enumerate().take(count) {
            let linesize = format::row_bytes(format, width, index).next_multiple_of(OWNED_ALIGN);
            *slot = PlaneLayout {
                offset: total,
                linesize,
            };
            total += linesize * format::plane_rows(format, height, index);
        }
        let mut rest = self.prepare(format, width, height, layout, total);
        let mut planes: [(&mut [u8], usize); MAX_PLANES] = Default::default();
        for (index, (plane, slot)) in planes.iter_mut().zip(layout).enumerate().take(count) {
            let len = slot.linesize * format::plane_rows(format, height, index);
            let (this, tail) = std::mem::take(&mut rest).split_at_mut(len);
            *plane = (this, slot.linesize);
            rest = tail;
        }
        Some(planes)
    }

    /// Sets the shape and plane layout and returns the whole buffer, at least
    /// `len` bytes and large enough for every plane's rows.
    pub(crate) fn prepare(
        &mut self,
        format: PixelFormat,
        width: u32,
        height: u32,
        layout: [PlaneLayout; MAX_PLANES],
        len: usize,
    ) -> &mut [u8] {
        let mut needed = len;
        for (index, slot) in layout.iter().enumerate().take(format::plane_count(format)) {
            let rows = format::plane_rows(format, height, index);
            needed = needed.max(slot.offset + slot.linesize * rows);
        }
        self.buf.resize(needed, 0);
        self.shape = Some((format, width, height));
        self.layout = layout;
        &mut self.buf
    }

    /// Where each plane lives in the buffer.
    pub(crate) fn layout(&self) -> [PlaneLayout; MAX_PLANES] {
        self.layout
    }

    /// The frame, or `None` before the first fill.
    pub fn as_frame_ref(&self) -> Option<FrameRef<'_>> {
        let (format, width, height) = self.shape?;
        let mut planes = [Plane::default(); MAX_PLANES];
        for (index, plane) in planes
            .iter_mut()
            .enumerate()
            .take(format::plane_count(format))
        {
            *plane = self.plane_at(format, height, index);
        }
        Some(FrameRef {
            format,
            width,
            height,
            planes,
        })
    }

    pub fn format(&self) -> Option<PixelFormat> {
        self.shape.map(|(format, _, _)| format)
    }

    pub fn width(&self) -> u32 {
        self.shape.map_or(0, |(_, width, _)| width)
    }

    pub fn height(&self) -> u32 {
        self.shape.map_or(0, |(_, _, height)| height)
    }

    /// Plane `index`: `linesize * rows` bytes starting at its first row.
    /// `None` for a plane the format does not have or before the first fill.
    pub fn plane(&self, index: usize) -> Option<Plane<'_>> {
        let (format, _, height) = self.shape?;
        (index < format::plane_count(format)).then(|| self.plane_at(format, height, index))
    }

    fn plane_at(&self, format: PixelFormat, height: u32, index: usize) -> Plane<'_> {
        let slot = self.layout[index];
        let rows = format::plane_rows(format, height, index);
        Plane {
            data: &self.buf[slot.offset..slot.offset + slot.linesize * rows],
            linesize: slot.linesize,
        }
    }
}

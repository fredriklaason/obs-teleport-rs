//! Pixel layouts: the single owner of how many planes a format has, how many
//! rows each plane holds and how many bytes one row of samples takes.
//!
//! Odd sizes round chroma up: a 33×17 I420 frame has 17×9 chroma planes. A
//! packed 4:2:2 row covers whole macropixels, so a 33-pixel YUY2 row is 68 bytes.

/// Largest width or height this crate accepts, in pixels.
pub const MAX_DIMENSION: u32 = 16384;

/// The OBS raw video formats this crate understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// Planar Y, U, V with 2×2 chroma subsampling.
    I420,
    /// Y plane, then one plane of interleaved U, V with 2×2 chroma subsampling.
    Nv12,
    /// Planar Y, U, V with 2×1 chroma subsampling.
    I422,
    /// Planar Y, U, V without chroma subsampling.
    I444,
    /// Packed 4:2:2, bytes Y0 U Y1 V.
    Yuy2,
    /// Packed 4:2:2, bytes U Y0 V Y1.
    Uyvy,
    /// Packed 4:2:2, bytes Y0 V Y1 U.
    Yvyu,
    /// Packed 8-bit R G B A.
    Rgba,
    /// Packed 8-bit B G R A.
    Bgra,
    /// Packed 8-bit B G R and one unused byte.
    Bgrx,
    /// [`PixelFormat::Bgrx`] that JPEG codes as YCbCr 4:2:0 (JFIF: BT.601,
    /// full range), as a camera does, instead of RGB 4:4:4, so it costs no
    /// more than a YUV frame on the wire. For opaque frames whose colour
    /// matrix the sender states as JFIF's, such as OBS's canvas read back.
    BgrxJfif,
    /// Packed 8-bit B G R, three bytes per pixel.
    Bgr3,
    /// One plane of 8-bit luma (greyscale).
    Y800,
    /// Like [`PixelFormat::Nv12`] with 16-bit little-endian samples holding
    /// 10 bits in the high bits (hardware decoder output for 10-bit video).
    P010,
    /// Like [`PixelFormat::I420`] with 16-bit little-endian samples holding
    /// 10 bits in the low bits (software decoder output for 10-bit video).
    I010,
    /// [`PixelFormat::I420`] plus a full-size alpha plane.
    I40a,
    /// [`PixelFormat::I422`] plus a full-size alpha plane.
    I42a,
    /// [`PixelFormat::I444`] plus an alpha plane.
    Yuva,
}

impl PixelFormat {
    /// Every format, in declaration order.
    pub const ALL: [PixelFormat; 18] = [
        PixelFormat::I420,
        PixelFormat::Nv12,
        PixelFormat::I422,
        PixelFormat::I444,
        PixelFormat::Yuy2,
        PixelFormat::Uyvy,
        PixelFormat::Yvyu,
        PixelFormat::Rgba,
        PixelFormat::Bgra,
        PixelFormat::Bgrx,
        PixelFormat::BgrxJfif,
        PixelFormat::Bgr3,
        PixelFormat::Y800,
        PixelFormat::P010,
        PixelFormat::I010,
        PixelFormat::I40a,
        PixelFormat::I42a,
        PixelFormat::Yuva,
    ];

    /// Bits per sample: 8, or 10 for the 16-bit-container formats, which the
    /// JPEG path does not take.
    pub fn bits(self) -> u8 {
        match self {
            PixelFormat::P010 | PixelFormat::I010 => 10,
            _ => 8,
        }
    }

    /// Whether frames of this format carry alpha.
    pub fn has_alpha(self) -> bool {
        matches!(
            self,
            PixelFormat::Rgba
                | PixelFormat::Bgra
                | PixelFormat::I40a
                | PixelFormat::I42a
                | PixelFormat::Yuva
        )
    }

    /// The format with an alpha plane added (I420 → I40A, BGRX → BGRA), or
    /// `None` if there is none.
    pub fn with_alpha(self) -> Option<PixelFormat> {
        Some(match self {
            PixelFormat::I420 => PixelFormat::I40a,
            PixelFormat::I422 => PixelFormat::I42a,
            PixelFormat::I444 => PixelFormat::Yuva,
            PixelFormat::Bgrx => PixelFormat::Bgra,
            _ => return None,
        })
    }
}

/// Number of planes `format` stores.
pub fn plane_count(format: PixelFormat) -> usize {
    match format {
        PixelFormat::I40a | PixelFormat::I42a | PixelFormat::Yuva => 4,
        PixelFormat::I420 | PixelFormat::I422 | PixelFormat::I444 | PixelFormat::I010 => 3,
        PixelFormat::Nv12 | PixelFormat::P010 => 2,
        PixelFormat::Yuy2
        | PixelFormat::Uyvy
        | PixelFormat::Yvyu
        | PixelFormat::Rgba
        | PixelFormat::Bgra
        | PixelFormat::Bgrx
        | PixelFormat::BgrxJfif
        | PixelFormat::Bgr3
        | PixelFormat::Y800 => 1,
    }
}

/// Rows in `plane` of a frame `height` pixels tall; 0 for a plane the format
/// does not have.
pub fn plane_rows(format: PixelFormat, height: u32, plane: usize) -> usize {
    if plane >= plane_count(format) {
        return 0;
    }
    let height = height as usize;
    match (format, plane) {
        (PixelFormat::I420 | PixelFormat::Nv12 | PixelFormat::P010 | PixelFormat::I010, 1..)
        | (PixelFormat::I40a, 1 | 2) => height.div_ceil(2),
        _ => height,
    }
}

/// Bytes one row of samples takes in `plane` of a frame `width` pixels wide,
/// excluding row padding; 0 for a plane the format does not have.
pub fn row_bytes(format: PixelFormat, width: u32, plane: usize) -> usize {
    if plane >= plane_count(format) {
        return 0;
    }
    let width = width as usize;
    let half = width.div_ceil(2);
    match (format, plane) {
        (PixelFormat::I420 | PixelFormat::I422, 1..)
        | (PixelFormat::I40a | PixelFormat::I42a, 1 | 2) => half,
        (PixelFormat::Nv12, 1) => half.saturating_mul(2),
        (PixelFormat::P010, 0) | (PixelFormat::I010, 0) => width.saturating_mul(2),
        (PixelFormat::P010, 1) => half.saturating_mul(4),
        (PixelFormat::I010, 1..) => half.saturating_mul(2),
        (PixelFormat::Yuy2 | PixelFormat::Uyvy | PixelFormat::Yvyu, _) => half.saturating_mul(4),
        (PixelFormat::Rgba | PixelFormat::Bgra | PixelFormat::Bgrx | PixelFormat::BgrxJfif, _) => {
            width.saturating_mul(4)
        }
        (PixelFormat::Bgr3, _) => width.saturating_mul(3),
        _ => width,
    }
}

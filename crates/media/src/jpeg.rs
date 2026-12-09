//! JPEG encode and decode on one reused libjpeg-turbo handle each.
//!
//! Packed RGB frames become RGB-colourspace 4:4:4 JPEGs, so colour survives
//! without knowing the sender's YUV matrix; they decode to [`PixelFormat::Bgrx`].
//! YUV frames keep their samples and subsampling (NV12 → 4:2:0, packed 4:2:2 →
//! 4:2:2) and decode to planar I420/I422/I444 for OBS to convert on the GPU.
//! Y800 becomes a greyscale JPEG and decodes to Y800.
//!
//! Alpha (docs/DESIGN.md §6, P7) travels as a second, greyscale JPEG of the alpha
//! plane: [`Encoder::encode_alpha`] makes it (or nothing for an opaque frame),
//! [`Decoder::decode_alpha`] adds it to a decoded frame as I40A, I42A, YUVA
//! or BGRA.

use std::fmt;

use turbojpeg::{
    Colorspace, Compressor, Decompressor, Image, OutputBuf, Subsamp, YuvImage, YuvPlanesImage,
};

use crate::convert::{self, Scratch, Yuv};
use crate::format::{MAX_DIMENSION, PixelFormat};
use crate::frame::{FrameRef, MAX_PLANES, OwnedFrame, PlaneLayout};

/// Row alignment of decoded planes.
const DECODE_ALIGN: usize = 32;

/// Most pixels a decoded frame may have: 8K (8192×4320). Bounds what a
/// sender's JPEG header can make a receiver allocate (BGRX: about 140 MB).
pub const MAX_DECODE_PIXELS: usize = 8192 * 4320;

/// Why encoding or decoding failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Quality must be 1..=100.
    InvalidQuality(u8),
    /// A plane's linesize exceeds libjpeg-turbo's `int` stride.
    LinesizeTooLarge { plane: usize, linesize: usize },
    /// The JPEG's width or height is 0 or above [`MAX_DIMENSION`].
    InvalidDimensions { width: usize, height: usize },
    /// The JPEG has more than [`MAX_DECODE_PIXELS`] pixels.
    TooManyPixels { width: usize, height: usize },
    /// The JPEG's colourspace is not YCbCr, greyscale or RGB.
    UnsupportedColorspace,
    /// The JPEG's chroma subsampling is not 4:4:4, 4:2:2 or 4:2:0.
    UnsupportedSubsampling,
    /// Progressive and lossless JPEGs are not decoded.
    UnsupportedCoding,
    /// libjpeg-turbo reported an error, e.g. for corrupt or truncated data.
    Codec(String),
    /// JPEG takes 8-bit formats only.
    UnsupportedFormat(PixelFormat),
    /// An alpha JPEG that is not greyscale or not the colour image's size,
    /// or a colour image that cannot take alpha.
    AlphaMismatch,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidQuality(quality) => {
                write!(f, "JPEG quality {quality} is outside 1..=100")
            }
            Error::LinesizeTooLarge { plane, linesize } => {
                write!(
                    f,
                    "plane {plane}: linesize {linesize} exceeds libjpeg-turbo's limit"
                )
            }
            Error::InvalidDimensions { width, height } => {
                write!(
                    f,
                    "JPEG size {width}x{height} is outside 1..={MAX_DIMENSION}"
                )
            }
            Error::TooManyPixels { width, height } => {
                write!(
                    f,
                    "JPEG size {width}x{height} exceeds {MAX_DECODE_PIXELS} pixels"
                )
            }
            Error::UnsupportedColorspace => f.write_str("unsupported JPEG colourspace"),
            Error::UnsupportedSubsampling => f.write_str("unsupported JPEG chroma subsampling"),
            Error::UnsupportedCoding => {
                f.write_str("progressive and lossless JPEGs are not supported")
            }
            Error::Codec(message) => write!(f, "libjpeg-turbo: {message}"),
            Error::UnsupportedFormat(format) => write!(f, "JPEG cannot encode {format:?}"),
            Error::AlphaMismatch => f.write_str("alpha JPEG does not match the colour image"),
        }
    }
}

impl std::error::Error for Error {}

impl From<turbojpeg::Error> for Error {
    fn from(error: turbojpeg::Error) -> Self {
        Error::Codec(error.to_string())
    }
}

/// Compresses frames. Keep one per worker; the handle, output buffer and
/// conversion scratch are reused across frames.
pub struct Encoder {
    compressor: Compressor,
    output: OutputBuf<'static>,
    scratch: Scratch,
    /// Alpha gathered from packed RGBA/BGRA.
    alpha: Vec<u8>,
}

// SAFETY: `output` is an owned libjpeg-turbo allocation that only this
// encoder references; it is not Send solely because it holds a raw pointer.
// `Compressor` is Send.
unsafe impl Send for Encoder {}

impl fmt::Debug for Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoder").finish_non_exhaustive()
    }
}

impl Encoder {
    pub fn new() -> Result<Encoder, Error> {
        Ok(Encoder {
            compressor: Compressor::new()?,
            output: OutputBuf::new_owned(),
            scratch: Scratch::default(),
            alpha: Vec::new(),
        })
    }

    /// Compresses `frame` at `quality` (1..=100) into `out`, replacing its
    /// contents. Every plane's linesize is honoured; alpha is left to
    /// [`encode_alpha`](Self::encode_alpha).
    pub fn encode(
        &mut self,
        frame: &FrameRef<'_>,
        quality: u8,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        if !(1..=100).contains(&quality) {
            return Err(Error::InvalidQuality(quality));
        }
        // The turbojpeg crate panics on strides that do not fit a C int.
        for (plane, p) in frame.planes().iter().enumerate() {
            if i32::try_from(p.linesize).is_err() {
                return Err(Error::LinesizeTooLarge {
                    plane,
                    linesize: p.linesize,
                });
            }
        }
        let Encoder {
            compressor,
            output,
            scratch,
            ..
        } = self;
        compressor.set_quality(i32::from(quality))?;
        match frame.format() {
            PixelFormat::Rgba => packed(compressor, output, frame, turbojpeg::PixelFormat::RGBA)?,
            PixelFormat::Bgra => packed(compressor, output, frame, turbojpeg::PixelFormat::BGRA)?,
            PixelFormat::Bgrx => packed(compressor, output, frame, turbojpeg::PixelFormat::BGRX)?,
            PixelFormat::Bgr3 => packed(compressor, output, frame, turbojpeg::PixelFormat::BGR)?,
            PixelFormat::Y800 => packed(compressor, output, frame, turbojpeg::PixelFormat::GRAY)?,
            format @ (PixelFormat::P010 | PixelFormat::I010) => {
                return Err(Error::UnsupportedFormat(format));
            }
            PixelFormat::I420 | PixelFormat::I40a => yuv(
                compressor,
                output,
                frame,
                convert::planar(frame, Subsamp::Sub2x2, scratch),
            )?,
            PixelFormat::I422 | PixelFormat::I42a => yuv(
                compressor,
                output,
                frame,
                convert::planar(frame, Subsamp::Sub2x1, scratch),
            )?,
            PixelFormat::I444 | PixelFormat::Yuva => yuv(
                compressor,
                output,
                frame,
                convert::planar(frame, Subsamp::None, scratch),
            )?,
            PixelFormat::Nv12 => yuv(compressor, output, frame, convert::nv12(frame, scratch))?,
            PixelFormat::Yuy2 => yuv(
                compressor,
                output,
                frame,
                convert::packed_422(frame, convert::YUY2, scratch),
            )?,
            PixelFormat::Uyvy => yuv(
                compressor,
                output,
                frame,
                convert::packed_422(frame, convert::UYVY, scratch),
            )?,
            PixelFormat::Yvyu => yuv(
                compressor,
                output,
                frame,
                convert::packed_422(frame, convert::YVYU, scratch),
            )?,
        }
        out.clear();
        out.extend_from_slice(output);
        Ok(())
    }

    /// Compresses `frame`'s alpha as a greyscale JPEG into `out`. Returns
    /// false, leaving `out` alone, when the format has no alpha or every pixel
    /// is opaque, so opaque sources cost nothing extra.
    pub fn encode_alpha(
        &mut self,
        frame: &FrameRef<'_>,
        quality: u8,
        out: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        if !(1..=100).contains(&quality) {
            return Err(Error::InvalidQuality(quality));
        }
        let (width, height) = (frame.width() as usize, frame.height() as usize);
        let (pixels, pitch) = match frame.format() {
            PixelFormat::Rgba | PixelFormat::Bgra => {
                let (plane, _, _) = frame.plane(0);
                self.alpha.clear();
                self.alpha.reserve(width * height);
                for y in 0..height {
                    let row = &plane.data[y * plane.linesize..][..width * 4];
                    self.alpha
                        .extend(row.as_chunks::<4>().0.iter().map(|px| px[3]));
                }
                (&self.alpha[..], width)
            }
            PixelFormat::I40a | PixelFormat::I42a | PixelFormat::Yuva => {
                let (plane, _, _) = frame.plane(3);
                if i32::try_from(plane.linesize).is_err() {
                    return Err(Error::LinesizeTooLarge {
                        plane: 3,
                        linesize: plane.linesize,
                    });
                }
                (plane.data, plane.linesize)
            }
            _ => return Ok(false),
        };
        let opaque = (0..height).all(|y| pixels[y * pitch..][..width].iter().all(|&a| a == 255));
        if opaque {
            return Ok(false);
        }
        self.compressor.set_quality(i32::from(quality))?;
        self.compressor.set_subsamp(Subsamp::Gray)?;
        self.compressor.set_colorspace(Colorspace::Gray)?;
        let image = Image {
            pixels,
            width,
            pitch,
            height,
            format: turbojpeg::PixelFormat::GRAY,
        };
        self.compressor.compress(image, &mut self.output)?;
        out.clear();
        out.extend_from_slice(&self.output);
        Ok(true)
    }
}

/// Packed RGB as an RGB-colourspace 4:4:4 JPEG, or Y800 as greyscale, read
/// directly with its pitch.
fn packed(
    compressor: &mut Compressor,
    output: &mut OutputBuf<'static>,
    frame: &FrameRef<'_>,
    format: turbojpeg::PixelFormat,
) -> Result<(), Error> {
    let (subsamp, colorspace) = match format {
        turbojpeg::PixelFormat::GRAY => (Subsamp::Gray, Colorspace::Gray),
        _ => (Subsamp::None, Colorspace::RGB),
    };
    compressor.set_subsamp(subsamp)?;
    compressor.set_colorspace(colorspace)?;
    let (plane, _, _) = frame.plane(0);
    let image = Image {
        pixels: plane.data,
        width: frame.width() as usize,
        pitch: plane.linesize,
        height: frame.height() as usize,
        format,
    };
    compressor.compress(image, output)?;
    Ok(())
}

/// Planar YUV as a YCbCr JPEG, read from each plane with its own stride.
fn yuv(
    compressor: &mut Compressor,
    output: &mut OutputBuf<'static>,
    frame: &FrameRef<'_>,
    planes: Yuv<'_>,
) -> Result<(), Error> {
    compressor.set_colorspace(Colorspace::YCbCr)?;
    let [y_plane, u_plane, v_plane] = planes.planes;
    let [y_stride, u_stride, v_stride] = planes.strides;
    let image = YuvPlanesImage {
        y_plane,
        u_plane,
        v_plane,
        width: frame.width() as usize,
        height: frame.height() as usize,
        y_stride,
        u_stride,
        v_stride,
        subsamp: planes.subsamp,
    };
    compressor.compress_yuv_planes(&image, output)?;
    Ok(())
}

/// Decompresses JPEGs. Keep one per worker; the handle is reused.
pub struct Decoder {
    decompressor: Decompressor,
    /// Decoded alpha for packed BGRA output.
    alpha: Vec<u8>,
}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder").finish_non_exhaustive()
    }
}

impl Decoder {
    pub fn new() -> Result<Decoder, Error> {
        Ok(Decoder {
            decompressor: Decompressor::new()?,
            alpha: Vec::new(),
        })
    }

    /// Decodes `jpeg` into `out`: I420, I422 or I444 for YCbCr, Y800 for
    /// greyscale, Bgrx for RGB. The header is checked before `out` grows. On
    /// error `out` may hold a partial image.
    pub fn decode(&mut self, jpeg: &[u8], out: &mut OwnedFrame) -> Result<(), Error> {
        let result = self.decode_into(jpeg, out);
        if result.is_err() {
            // A failed tj3DecompressHeader leaves the handle mid-header, and the
            // next JPEG would be parsed from that stale state. Start clean.
            if let Ok(fresh) = Decompressor::new() {
                self.decompressor = fresh;
            }
        }
        result
    }

    /// Adds the alpha in greyscale `jpeg` to `out`, a frame [`decode`](Self::decode)
    /// just filled: I420 → I40A, I422 → I42A, I444 → YUVA, Bgrx → BGRA. On
    /// error `out` keeps its colour and may have lost its alpha.
    pub fn decode_alpha(&mut self, jpeg: &[u8], out: &mut OwnedFrame) -> Result<(), Error> {
        let result = self.decode_alpha_into(jpeg, out);
        if result.is_err()
            && let Ok(fresh) = Decompressor::new()
        {
            self.decompressor = fresh;
        }
        result
    }

    fn decode_alpha_into(&mut self, jpeg: &[u8], out: &mut OwnedFrame) -> Result<(), Error> {
        let (Some(format), width, height) = (out.format(), out.width(), out.height()) else {
            return Err(Error::AlphaMismatch);
        };
        let Some(with_alpha) = format.with_alpha() else {
            return Err(Error::AlphaMismatch);
        };
        let header = self.decompressor.read_header(jpeg)?;
        if header.colorspace != Colorspace::Gray
            || header.width != width as usize
            || header.height != height as usize
            || header.is_lossless
            || header.is_progressive
        {
            return Err(Error::AlphaMismatch);
        }
        let (w, h) = (width as usize, height as usize);
        let mut layout = out.layout();
        if format == PixelFormat::Bgrx {
            self.alpha.resize(w * h, 0);
            let image = Image {
                pixels: &mut self.alpha[..],
                width: w,
                pitch: w,
                height: h,
                format: turbojpeg::PixelFormat::GRAY,
            };
            self.decompressor.decompress(jpeg, image)?;
            let pitch = layout[0].linesize;
            let pixels = out.prepare(with_alpha, width, height, layout, 0);
            for y in 0..h {
                let row = &mut pixels[y * pitch..][..w * 4];
                for (px, &a) in row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(&self.alpha[y * w..][..w])
                {
                    px[3] = a;
                }
            }
            return Ok(());
        }
        let planes = crate::format::plane_count(format);
        let end = (0..planes)
            .map(|i| {
                layout[i].offset + layout[i].linesize * crate::format::plane_rows(format, height, i)
            })
            .max()
            .unwrap_or(0);
        let pitch = w.next_multiple_of(DECODE_ALIGN);
        layout[3] = PlaneLayout {
            offset: end.next_multiple_of(DECODE_ALIGN),
            linesize: pitch,
        };
        let offset = layout[3].offset;
        let pixels = out.prepare(with_alpha, width, height, layout, offset + pitch * h);
        let image = Image {
            pixels: &mut pixels[offset..offset + pitch * h],
            width: w,
            pitch,
            height: h,
            format: turbojpeg::PixelFormat::GRAY,
        };
        self.decompressor.decompress(jpeg, image)?;
        Ok(())
    }

    fn decode_into(&mut self, jpeg: &[u8], out: &mut OwnedFrame) -> Result<(), Error> {
        let header = self.decompressor.read_header(jpeg)?;
        let (width, height) = (header.width, header.height);
        let max = MAX_DIMENSION as usize;
        if !(1..=max).contains(&width) || !(1..=max).contains(&height) {
            return Err(Error::InvalidDimensions { width, height });
        }
        if width * height > MAX_DECODE_PIXELS {
            return Err(Error::TooManyPixels { width, height });
        }
        if header.is_lossless || header.is_progressive {
            return Err(Error::UnsupportedCoding);
        }
        let known_subsamp = matches!(
            header.subsamp,
            Subsamp::None | Subsamp::Sub2x1 | Subsamp::Sub2x2
        );
        let format = match header.colorspace {
            Colorspace::Gray => PixelFormat::Y800,
            Colorspace::RGB if known_subsamp => PixelFormat::Bgrx,
            Colorspace::YCbCr => match header.subsamp {
                Subsamp::None => PixelFormat::I444,
                Subsamp::Sub2x1 => PixelFormat::I422,
                Subsamp::Sub2x2 => PixelFormat::I420,
                _ => return Err(Error::UnsupportedSubsampling),
            },
            Colorspace::RGB => return Err(Error::UnsupportedSubsampling),
            Colorspace::CMYK | Colorspace::YCCK => return Err(Error::UnsupportedColorspace),
        };
        // Both dimensions are at most MAX_DIMENSION, so they fit in u32.
        let (frame_width, frame_height) = (width as u32, height as u32);

        if format == PixelFormat::Bgrx {
            let pitch = (width * 4).next_multiple_of(DECODE_ALIGN);
            let mut layout = [PlaneLayout::default(); MAX_PLANES];
            layout[0] = PlaneLayout {
                offset: 0,
                linesize: pitch,
            };
            let pixels = out.prepare(format, frame_width, frame_height, layout, pitch * height);
            let image = Image {
                pixels,
                width,
                pitch,
                height,
                format: turbojpeg::PixelFormat::BGRX,
            };
            self.decompressor.decompress(jpeg, image)?;
            return Ok(());
        }

        let subsamp = header.subsamp;
        let len = turbojpeg::yuv_pixels_len(width, DECODE_ALIGN, height, subsamp)?;
        let pixels = out.prepare(
            format,
            frame_width,
            frame_height,
            yuv_layout(width, height, subsamp),
            len,
        );
        let image = YuvImage {
            pixels,
            width,
            align: DECODE_ALIGN,
            height,
            subsamp,
        };
        self.decompressor.decompress_to_yuv(jpeg, image)?;
        Ok(())
    }
}

/// Plane offsets and strides that `tj3DecompressToYUV8` writes for `align`
/// [`DECODE_ALIGN`]: luma padded to whole subsampling units, planes back to back.
fn yuv_layout(width: usize, height: usize, subsamp: Subsamp) -> [PlaneLayout; MAX_PLANES] {
    let mut layout = [PlaneLayout::default(); MAX_PLANES];
    if subsamp == Subsamp::Gray {
        layout[0].linesize = width.next_multiple_of(DECODE_ALIGN);
        return layout;
    }
    let (sub_w, sub_h) = (subsamp.width(), subsamp.height());
    let luma_stride = width.next_multiple_of(sub_w).next_multiple_of(DECODE_ALIGN);
    let luma_rows = height.next_multiple_of(sub_h);
    let chroma_stride = width.div_ceil(sub_w).next_multiple_of(DECODE_ALIGN);
    let chroma_rows = height.div_ceil(sub_h);
    layout[0] = PlaneLayout {
        offset: 0,
        linesize: luma_stride,
    };
    layout[1] = PlaneLayout {
        offset: luma_stride * luma_rows,
        linesize: chroma_stride,
    };
    layout[2] = PlaneLayout {
        offset: luma_stride * luma_rows + chroma_stride * chroma_rows,
        linesize: chroma_stride,
    };
    layout
}

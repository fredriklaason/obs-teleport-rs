//! JPEG encode and decode on reused libjpeg-turbo handles. Each frame is cut
//! into strips that are coded in parallel (see [`strips`]).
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

use std::ffi::c_int;
use std::fmt;
use std::sync::Mutex;

use turbojpeg::{Colorspace, Compressor, Decompressor, Image, OutputBuf, Subsamp, YuvPlanesImage};

use crate::convert::{self, Scratch, Yuv};
use crate::crew::Crew;
use crate::format::{MAX_DIMENSION, PixelFormat};
use crate::frame::{FrameRef, MAX_PLANES, OwnedFrame, PlaneLayout};
use crate::strips::{self, Cuts, Strip};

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

/// Most strips a frame is cut into. Measured on 12 performance cores, 12
/// and 16 strips both beat 8 at the same CPU; strips are claimed one at a
/// time, so a slow core never holds more than one.
const MAX_STRIPS: usize = 16;

/// The threads that code strips, or None on a one-core machine (frames are
/// then coded whole).
fn crew() -> Option<&'static Crew> {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cores < 2 {
        return None;
    }
    Crew::get(cores.min(MAX_STRIPS) - 1)
}

/// Strips to cut a frame into: one per thread, the caller included.
fn strips_wanted() -> usize {
    crew().map_or(1, |crew| crew.helpers() + 1)
}

/// Runs `code` on each (lane, item) pair, on the crew when there are
/// several. `lanes` must be at least as many as `work`.
fn each_lane<L: Send, T: Send>(
    lanes: &mut [L],
    work: Vec<T>,
    code: impl Fn(&mut L, T) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    match crew() {
        Some(crew) if work.len() > 1 => {
            let slots: Vec<Mutex<Option<(&mut L, T)>>> = lanes
                .iter_mut()
                .zip(work)
                .map(|pair| Mutex::new(Some(pair)))
                .collect();
            let failure = Mutex::new(None);
            crew.for_each(slots.len(), &|i| {
                let taken = slots[i].lock().ok().and_then(|mut slot| slot.take());
                if let Some((lane, item)) = taken
                    && let Err(e) = code(lane, item)
                    && let Ok(mut failure) = failure.lock()
                {
                    failure.get_or_insert(e);
                }
            });
            match failure.into_inner() {
                Ok(Some(e)) => Err(e),
                _ => Ok(()),
            }
        }
        _ => lanes
            .iter_mut()
            .zip(work)
            .try_for_each(|(lane, item)| code(lane, item)),
    }
}

/// Compresses frames. Keep one per worker; handles, output buffers and
/// conversion scratch are reused across frames. Each frame is cut into
/// strips that compress in parallel and are joined into one standard JPEG
/// (see [`strips`]).
pub struct Encoder {
    lanes: Vec<Lane>,
    scratch: Scratch,
    /// Alpha gathered from packed RGBA/BGRA.
    alpha: Vec<u8>,
}

/// Compresses one strip.
struct Lane {
    compressor: Compressor,
    output: OutputBuf<'static>,
}

// SAFETY: `output` is an owned libjpeg-turbo allocation that only this lane
// references; it is not Send solely because it holds a raw pointer.
// `Compressor` is Send.
unsafe impl Send for Lane {}

impl Lane {
    fn new() -> Result<Lane, Error> {
        Ok(Lane {
            compressor: Compressor::new()?,
            output: OutputBuf::new_owned(),
        })
    }
}

impl fmt::Debug for Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoder").finish_non_exhaustive()
    }
}

/// What a frame compresses from.
enum Source<'a> {
    /// Interleaved pixels (RGB or greyscale), read with their pitch.
    Packed {
        data: &'a [u8],
        pitch: usize,
        format: turbojpeg::PixelFormat,
        subsamp: Subsamp,
        colorspace: Colorspace,
    },
    /// Planar YUV.
    Planes(Yuv<'a>),
}

impl Source<'_> {
    fn subsamp(&self) -> Subsamp {
        match self {
            Source::Packed { subsamp, .. } => *subsamp,
            Source::Planes(yuv) => yuv.subsamp,
        }
    }

    /// MCU size in pixels: strips are whole MCU rows.
    fn mcu(&self) -> (usize, usize) {
        match self.subsamp() {
            Subsamp::Sub2x2 => (16, 16),
            Subsamp::Sub2x1 => (16, 8),
            _ => (8, 8),
        }
    }

    /// Compresses the rows `strip` covers into `lane.output`.
    fn compress(
        &self,
        lane: &mut Lane,
        width: usize,
        strip: Strip,
        quality: u8,
    ) -> Result<(), Error> {
        let Lane { compressor, output } = lane;
        compressor.set_quality(i32::from(quality))?;
        match self {
            Source::Packed {
                data,
                pitch,
                format,
                subsamp,
                colorspace,
            } => {
                compressor.set_subsamp(*subsamp)?;
                compressor.set_colorspace(*colorspace)?;
                let image = Image {
                    pixels: &data[strip.y * pitch..],
                    width,
                    pitch: *pitch,
                    height: strip.rows,
                    format: *format,
                };
                compressor.compress(image, output)?;
            }
            Source::Planes(yuv) => {
                compressor.set_colorspace(Colorspace::YCbCr)?;
                // Strips start on MCU rows, so chroma rows divide evenly.
                let chroma_y = strip.y / yuv.subsamp.height();
                let [y_plane, u_plane, v_plane] = yuv.planes;
                let [y_stride, u_stride, v_stride] = yuv.strides;
                let image = YuvPlanesImage {
                    y_plane: &y_plane[strip.y * y_stride..],
                    u_plane: &u_plane[chroma_y * u_stride..],
                    v_plane: &v_plane[chroma_y * v_stride..],
                    width,
                    height: strip.rows,
                    y_stride,
                    u_stride,
                    v_stride,
                    subsamp: yuv.subsamp,
                };
                compressor.compress_yuv_planes(&image, output)?;
            }
        }
        Ok(())
    }
}

/// Compresses `source` into `out`, in strips when the frame has several MCU
/// rows and the pool runs.
fn compress(
    lanes: &mut Vec<Lane>,
    source: &Source<'_>,
    (width, height): (usize, usize),
    quality: u8,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let (strips, interval) = strips::plan(width, height, source.mcu(), strips_wanted());
    while lanes.len() < strips.len() {
        lanes.push(Lane::new()?);
    }
    if strips.len() == 1 {
        let lane = &mut lanes[0];
        source.compress(lane, width, strips[0], quality)?;
        out.clear();
        out.extend_from_slice(&lane.output);
        return Ok(());
    }
    let lanes = &mut lanes[..strips.len()];
    each_lane(lanes, strips, |lane, strip| {
        source.compress(lane, width, strip, quality)
    })?;
    let parts: Vec<&[u8]> = lanes.iter().map(|lane| &lane.output[..]).collect();
    if !strips::stitch(&parts, interval, height, out) {
        return Err(Error::Codec("could not join JPEG strips".into()));
    }
    Ok(())
}

impl Encoder {
    pub fn new() -> Result<Encoder, Error> {
        Ok(Encoder {
            lanes: vec![Lane::new()?],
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
        let Encoder { lanes, scratch, .. } = self;
        let source = match frame.format() {
            PixelFormat::Rgba => packed(frame, turbojpeg::PixelFormat::RGBA),
            PixelFormat::Bgra => packed(frame, turbojpeg::PixelFormat::BGRA),
            PixelFormat::Bgrx => packed(frame, turbojpeg::PixelFormat::BGRX),
            PixelFormat::Bgr3 => packed(frame, turbojpeg::PixelFormat::BGR),
            PixelFormat::Y800 => packed(frame, turbojpeg::PixelFormat::GRAY),
            format @ (PixelFormat::P010 | PixelFormat::I010) => {
                return Err(Error::UnsupportedFormat(format));
            }
            PixelFormat::I420 | PixelFormat::I40a => {
                Source::Planes(convert::planar(frame, Subsamp::Sub2x2, scratch))
            }
            PixelFormat::I422 | PixelFormat::I42a => {
                Source::Planes(convert::planar(frame, Subsamp::Sub2x1, scratch))
            }
            PixelFormat::I444 | PixelFormat::Yuva => {
                Source::Planes(convert::planar(frame, Subsamp::None, scratch))
            }
            PixelFormat::Nv12 => Source::Planes(convert::nv12(frame, scratch)),
            PixelFormat::Yuy2 => Source::Planes(convert::packed_422(frame, convert::YUY2, scratch)),
            PixelFormat::Uyvy => Source::Planes(convert::packed_422(frame, convert::UYVY, scratch)),
            PixelFormat::Yvyu => Source::Planes(convert::packed_422(frame, convert::YVYU, scratch)),
        };
        let size = (frame.width() as usize, frame.height() as usize);
        compress(lanes, &source, size, quality, out)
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
        let Encoder { lanes, alpha, .. } = self;
        let (pixels, pitch) = match frame.format() {
            PixelFormat::Rgba | PixelFormat::Bgra => {
                let (plane, _, _) = frame.plane(0);
                alpha.clear();
                alpha.reserve(width * height);
                for y in 0..height {
                    let row = &plane.data[y * plane.linesize..][..width * 4];
                    alpha.extend(row.as_chunks::<4>().0.iter().map(|px| px[3]));
                }
                (&alpha[..], width)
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
        let source = Source::Packed {
            data: pixels,
            pitch,
            format: turbojpeg::PixelFormat::GRAY,
            subsamp: Subsamp::Gray,
            colorspace: Colorspace::Gray,
        };
        compress(lanes, &source, (width, height), quality, out)?;
        Ok(true)
    }
}

/// Packed RGB as an RGB-colourspace 4:4:4 JPEG, or Y800 as greyscale, read
/// directly with its pitch.
fn packed<'a>(frame: &FrameRef<'a>, format: turbojpeg::PixelFormat) -> Source<'a> {
    let (subsamp, colorspace) = match format {
        turbojpeg::PixelFormat::GRAY => (Subsamp::Gray, Colorspace::Gray),
        _ => (Subsamp::None, Colorspace::RGB),
    };
    let (plane, _, _) = frame.plane(0);
    Source::Packed {
        data: plane.data,
        pitch: plane.linesize,
        format,
        subsamp,
        colorspace,
    }
}

/// Decompresses JPEGs. Keep one per worker; handles are reused. A JPEG made
/// of strips (see [`strips`]) decodes them in parallel.
pub struct Decoder {
    /// Reads and checks headers.
    decompressor: Decompressor,
    lanes: Vec<DecodeLane>,
    /// Decoded alpha for packed BGRA output.
    alpha: Vec<u8>,
}

/// Decodes one strip.
struct DecodeLane {
    /// Into interleaved pixels.
    packed: Decompressor,
    /// Into separate planes.
    planes: PlanesDecompressor,
    /// This lane's strip as a standalone JPEG.
    jpeg: Vec<u8>,
}

impl DecodeLane {
    fn new() -> Result<DecodeLane, Error> {
        Ok(DecodeLane {
            packed: Decompressor::new()?,
            planes: PlanesDecompressor::new()?,
            jpeg: Vec::new(),
        })
    }
}

/// A libjpeg-turbo handle for `tj3DecompressToYUVPlanes8`, which the
/// turbojpeg crate does not wrap: it writes each plane at its own address,
/// so strips land in place in one frame.
struct PlanesDecompressor(turbojpeg::raw::tjhandle);

// SAFETY: the handle is used by one thread at a time (`&mut self`).
unsafe impl Send for PlanesDecompressor {}

impl Drop for PlanesDecompressor {
    fn drop(&mut self) {
        // SAFETY: the handle came from tj3Init and is destroyed once.
        unsafe { turbojpeg::raw::tj3Destroy(self.0) }
    }
}

impl PlanesDecompressor {
    fn new() -> Result<PlanesDecompressor, Error> {
        // SAFETY: tj3Init has no preconditions.
        let handle =
            unsafe { turbojpeg::raw::tj3Init(turbojpeg::raw::TJINIT_TJINIT_DECOMPRESS as c_int) };
        if handle.is_null() {
            return Err(Error::Codec("could not create a decompressor".into()));
        }
        Ok(PlanesDecompressor(handle))
    }

    /// Decodes `jpeg` into `planes` (one for greyscale, three for YCbCr),
    /// rows `strides` apart. Each plane must hold all of the image's rows,
    /// luma padded to whole chroma rows, as [`yuv_layout`] lays them out.
    fn decode(
        &mut self,
        jpeg: &[u8],
        planes: &mut [&mut [u8]],
        strides: [usize; 3],
        rows: [usize; 3],
    ) -> Result<(), Error> {
        let mut pointers = [std::ptr::null_mut::<u8>(); 3];
        let mut pitches = [0 as c_int; 3];
        for (i, plane) in planes.iter_mut().enumerate().take(3) {
            if plane.len() < strides[i] * rows[i] {
                return Err(Error::Codec("decode plane too small".into()));
            }
            pointers[i] = plane.as_mut_ptr();
            pitches[i] = c_int::try_from(strides[i]).map_err(|_| Error::LinesizeTooLarge {
                plane: i,
                linesize: strides[i],
            })?;
        }
        // SAFETY: each pointer addresses `strides[i] * rows[i]` writable
        // bytes, all the rows libjpeg-turbo writes for this JPEG's height
        // (the caller checked the header); the JPEG is read within its length.
        let failed = unsafe {
            turbojpeg::raw::tj3DecompressHeader(self.0, jpeg.as_ptr(), jpeg.len() as _) != 0
                || turbojpeg::raw::tj3DecompressToYUVPlanes8(
                    self.0,
                    jpeg.as_ptr(),
                    jpeg.len() as _,
                    pointers.as_mut_ptr(),
                    pitches.as_mut_ptr(),
                ) != 0
        };
        if failed {
            // SAFETY: the handle is valid; the string lives until its next call.
            let message =
                unsafe { std::ffi::CStr::from_ptr(turbojpeg::raw::tj3GetErrorStr(self.0)) };
            return Err(Error::Codec(message.to_string_lossy().into_owned()));
        }
        Ok(())
    }
}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder").finish_non_exhaustive()
    }
}

/// The rows each piece of `jpeg` covers, and where it cuts: its strips
/// when it was stitched and the crew runs, else the whole image.
fn pieces(jpeg: &[u8], height: usize) -> (Vec<Strip>, Option<Cuts>) {
    match crew().and_then(|_| strips::split(jpeg)) {
        Some(cuts) => (cuts.strips.clone(), Some(cuts)),
        None => (vec![Strip { y: 0, rows: height }], None),
    }
}

/// Piece `k` of `jpeg`: the whole JPEG, or strip `k` written into `buffer`.
fn piece<'a>(jpeg: &'a [u8], cuts: Option<&Cuts>, k: usize, buffer: &'a mut Vec<u8>) -> &'a [u8] {
    match cuts {
        Some(cuts) => {
            cuts.write(jpeg, k, buffer);
            buffer
        }
        None => jpeg,
    }
}

/// Cuts `region` into one run of rows per strip: `rows_of(strip)` rows
/// `stride` apart, the last strip taking the rest.
fn cut<'a>(
    mut region: &'a mut [u8],
    stride: usize,
    strips: &[Strip],
    rows_of: impl Fn(Strip) -> usize,
) -> Vec<&'a mut [u8]> {
    let mut runs = Vec::with_capacity(strips.len());
    for (k, &strip) in strips.iter().enumerate() {
        let len = if k + 1 == strips.len() {
            region.len()
        } else {
            (rows_of(strip) * stride).min(region.len())
        };
        let (run, rest) = std::mem::take(&mut region).split_at_mut(len);
        runs.push(run);
        region = rest;
    }
    runs
}

/// Runs `decode` for each (lane, strip) item, starting lanes as needed.
fn run_lanes<T: Send>(
    lanes: &mut Vec<DecodeLane>,
    work: Vec<T>,
    decode: impl Fn(&mut DecodeLane, T) -> Result<(), Error> + Sync,
) -> Result<(), Error> {
    while lanes.len() < work.len() {
        lanes.push(DecodeLane::new()?);
    }
    each_lane(lanes, work, decode)
}

/// Decodes `jpeg` into interleaved `pixels` (`format`, rows `pitch` apart).
fn decode_rows(
    lanes: &mut Vec<DecodeLane>,
    jpeg: &[u8],
    pixels: &mut [u8],
    (width, height, pitch): (usize, usize, usize),
    format: turbojpeg::PixelFormat,
) -> Result<(), Error> {
    let (strips, cuts) = pieces(jpeg, height);
    let runs = cut(pixels, pitch, &strips, |s| s.rows);
    let work: Vec<_> = strips.into_iter().zip(runs).enumerate().collect();
    run_lanes(lanes, work, |lane, (k, (strip, run))| {
        let image = Image {
            pixels: run,
            width,
            pitch,
            height: strip.rows,
            format,
        };
        let data = piece(jpeg, cuts.as_ref(), k, &mut lane.jpeg);
        lane.packed.decompress(data, image)?;
        Ok(())
    })
}

/// Decodes `jpeg` into the planes of `pixels` laid out by [`yuv_layout`].
fn decode_planes(
    lanes: &mut Vec<DecodeLane>,
    jpeg: &[u8],
    pixels: &mut [u8],
    height: usize,
    subsamp: Subsamp,
    layout: &[PlaneLayout; MAX_PLANES],
) -> Result<(), Error> {
    let (planes, chroma_down) = if subsamp == Subsamp::Gray {
        (1, 1)
    } else {
        (3, subsamp.height())
    };
    let (strips, cuts) = pieces(jpeg, height);
    // Planes lie back to back: cut the buffer at each plane's offset.
    let mut regions = Vec::with_capacity(planes);
    let mut rest = pixels;
    for p in 1..planes {
        let (region, tail) = rest.split_at_mut(layout[p].offset - layout[p - 1].offset);
        regions.push(region);
        rest = tail;
    }
    regions.push(rest);
    let mut runs: Vec<Vec<&mut [u8]>> = strips.iter().map(|_| Vec::new()).collect();
    for (p, region) in regions.into_iter().enumerate() {
        let down = if p == 0 { 1 } else { chroma_down };
        let pieces = cut(region, layout[p].linesize, &strips, |s| s.rows / down);
        for (k, piece) in pieces.into_iter().enumerate() {
            runs[k].push(piece);
        }
    }
    let strides = [layout[0].linesize, layout[1].linesize, layout[2].linesize];
    let work: Vec<_> = strips.into_iter().zip(runs).enumerate().collect();
    run_lanes(lanes, work, |lane, (k, (strip, mut planes))| {
        let luma = strip.rows.next_multiple_of(chroma_down);
        let rows = [luma, luma / chroma_down, luma / chroma_down];
        let data = piece(jpeg, cuts.as_ref(), k, &mut lane.jpeg);
        lane.planes.decode(data, &mut planes, strides, rows)
    })
}

impl Decoder {
    pub fn new() -> Result<Decoder, Error> {
        Ok(Decoder {
            decompressor: Decompressor::new()?,
            lanes: Vec::new(),
            alpha: Vec::new(),
        })
    }

    /// A failed decode can leave a handle mid-header, and the next JPEG would
    /// be parsed from that stale state. Start clean.
    fn reset(&mut self) {
        if let Ok(fresh) = Decompressor::new() {
            self.decompressor = fresh;
        }
        self.lanes.clear();
    }

    /// Decodes `jpeg` into `out`: I420, I422 or I444 for YCbCr, Y800 for
    /// greyscale, Bgrx for RGB. The header is checked before `out` grows. On
    /// error `out` may hold a partial image.
    pub fn decode(&mut self, jpeg: &[u8], out: &mut OwnedFrame) -> Result<(), Error> {
        let result = self.decode_into(jpeg, out);
        if result.is_err() {
            self.reset();
        }
        result
    }

    /// Adds the alpha in greyscale `jpeg` to `out`, a frame [`decode`](Self::decode)
    /// just filled: I420 → I40A, I422 → I42A, I444 → YUVA, Bgrx → BGRA. On
    /// error `out` keeps its colour and may have lost its alpha.
    pub fn decode_alpha(&mut self, jpeg: &[u8], out: &mut OwnedFrame) -> Result<(), Error> {
        let result = self.decode_alpha_into(jpeg, out);
        if result.is_err() {
            self.reset();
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
        let Decoder { lanes, alpha, .. } = self;
        if format == PixelFormat::Bgrx {
            alpha.resize(w * h, 0);
            decode_rows(lanes, jpeg, alpha, (w, h, w), turbojpeg::PixelFormat::GRAY)?;
            let pitch = layout[0].linesize;
            let pixels = out.prepare(with_alpha, width, height, layout, 0);
            for y in 0..h {
                let row = &mut pixels[y * pitch..][..w * 4];
                for (px, &a) in row
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(&alpha[y * w..][..w])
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
        decode_rows(
            lanes,
            jpeg,
            &mut pixels[offset..offset + pitch * h],
            (w, h, pitch),
            turbojpeg::PixelFormat::GRAY,
        )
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
        let Decoder { lanes, .. } = self;

        if format == PixelFormat::Bgrx {
            let pitch = (width * 4).next_multiple_of(DECODE_ALIGN);
            let mut layout = [PlaneLayout::default(); MAX_PLANES];
            layout[0] = PlaneLayout {
                offset: 0,
                linesize: pitch,
            };
            let pixels = out.prepare(format, frame_width, frame_height, layout, pitch * height);
            return decode_rows(
                lanes,
                jpeg,
                pixels,
                (width, height, pitch),
                turbojpeg::PixelFormat::BGRX,
            );
        }

        let subsamp = header.subsamp;
        let len = turbojpeg::yuv_pixels_len(width, DECODE_ALIGN, height, subsamp)?;
        let layout = yuv_layout(width, height, subsamp);
        let pixels = out.prepare(format, frame_width, frame_height, layout, len);
        decode_planes(lanes, jpeg, pixels, height, subsamp, &layout)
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

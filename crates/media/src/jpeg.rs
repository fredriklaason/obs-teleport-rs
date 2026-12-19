//! JPEG encode and decode on reused libjpeg-turbo handles. Each frame is cut
//! into strips that are coded in parallel and joined into a standard JPEG.
//! At whole MCU widths (16 pixels for 4:2:0 and 4:2:2, 8 for 4:4:4),
//! YUV frames use custom tables at qualities 76–98. See
//! [`Encoder::encode_parts`] for streaming.
//!
//! Packed RGB frames become RGB-colourspace 4:4:4 JPEGs, so colour survives
//! without knowing the sender's YUV matrix; they decode to [`PixelFormat::Bgrx`].
//! The exception is [`PixelFormat::BgrxJfif`], such as OBS's canvas read back:
//! it becomes a YCbCr 4:2:0 JPEG (JFIF's BT.601 full-range matrix), half the
//! size, and decodes to I420.
//! YUV frames keep their samples and subsampling (NV12 → 4:2:0, packed 4:2:2 →
//! 4:2:2) and decode to planar I420/I422/I444 for OBS to convert on the GPU.
//! Y800 becomes a greyscale JPEG and decodes to Y800.
//!
//! Alpha (docs/DESIGN.md §6, P7) travels as a second, greyscale JPEG of the alpha
//! plane: [`Encoder::encode_alpha`] makes it (or nothing for an opaque frame),
//! [`Decoder::decode_alpha`] adds it to a decoded frame as I40A, I42A, YUVA
//! or BGRA.
//!
//! A frame can also travel in parts, one strip each, to cut latency:
//! [`Encoder::encode_parts`] hands each part over as soon as its strip and
//! those above it are coded, and [`PartDecoder`] decodes each strip as its
//! part arrives, on a few decode threads of its own.

mod parts;
mod planar;
mod tiles;
pub use parts::{Canceller, Done, PartDecoder, PartedFrame, shutdown};
use std::ffi::c_int;
use std::fmt;
#[cfg(test)]
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
pub use tiles::{
    TILE_WIDTH, TileCanceller, TileCounts, TileDecoder, TileDone, TileEmit, TileFrame, TileGrid,
    TileMask, Tolerance, codes_every_tile, tile_part_counts,
};

use turbojpeg::{Colorspace, Compressor, Decompressor, Image, OutputBuf, Subsamp, YuvPlanesImage};

use crate::convert::{self, Chroma, Nv12, Packed422Frame, Scratch, Yuv};
use crate::crew::{Crew, Pool};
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
    /// A part that does not follow its frame: out of order, or not framed
    /// as that part of a striped JPEG must be.
    BadPart,
    /// The frame was given up before all its parts decoded.
    Abandoned,
    /// A frame in tiles skips a tile the receiver's reference does not
    /// hold: the sender must code every tile again.
    Stale,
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
            Error::BadPart => f.write_str("JPEG part out of order or malformed"),
            Error::Abandoned => f.write_str("frame abandoned before all its parts decoded"),
            Error::Stale => f.write_str("frame in tiles needs a tile the reference lacks"),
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

/// Strips per crew thread when a frame travels in parts: smaller strips
/// leave sooner and decode sooner after the last one arrives, at the same
/// total coding time. Measured at 1440p60 over gigabit on 18 cores (45
/// strips of two MCU rows): 16 strips 10.3 ms p50, 32 10.0, 45 9.9, 90
/// 10.0 with more CPU.
const PARTS_PER_THREAD: usize = 4;
/// Most parts a frame is cut into.
pub(crate) const MAX_PARTS: usize = 64;

/// The threads that code strips, or None on a one-core machine (frames are
/// then coded whole).
fn crew() -> Option<Arc<Crew>> {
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

/// Strips to cut a frame that travels in parts into.
fn parts_wanted() -> usize {
    (strips_wanted() * PARTS_PER_THREAD).min(MAX_PARTS)
}

/// Runs `code` on each (index, lane, item), on the crew when there are
/// several. `lanes` must be at least as many as `work`.
fn each_lane<L: Send, T: Send>(
    lanes: &mut [L],
    work: Vec<T>,
    code: impl Fn(usize, &mut L, T) -> Result<(), Error> + Sync,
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
                    && let Err(e) = code(i, lane, item)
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
            .enumerate()
            .try_for_each(|(i, (lane, item))| code(i, lane, item)),
    }
}

/// Compresses frames in parallel strips. Keep one per worker to reuse
/// compressor handles, output buffers and conversion scratch across frames.
pub struct Encoder {
    /// One per strip. Lane k is locked by the thread coding strip k, then
    /// by the caller to join it: the crew finishes one before the other
    /// starts, so the lock is never contended.
    lanes: Vec<Mutex<Lane>>,
    /// The current frame's strips.
    strips: Vec<Strip>,
    scratch: Scratch,
    /// Alpha gathered from packed RGBA/BGRA.
    alpha: Vec<u8>,
    /// Memory between frames in tiles.
    tiles: tiles::EncoderTiles,
    /// How many threads frames in parts need.
    pace: Pace,
}

/// Paces strip coding to the link a frame in parts leaves on. Strips leave
/// in order, so coding them faster than the link carries them only makes
/// them wait, and each extra thread woken is a core woken from idle: on a
/// gigabit link at 1440p two threads deliver frames as soon as sixteen do,
/// for less CPU. Without a link rate every crew thread codes.
#[derive(Debug, Default)]
struct Pace {
    /// The slowest rate the parts must keep up with, bits per second.
    link_bps: Option<u64>,
    /// The last frame in parts: thread time its strips took to code, and
    /// its size.
    coded: Option<(Duration, usize)>,
}

/// Coding at least this many times as fast as the link leaves room for a
/// frame that costs more than the one before.
const PACE_MARGIN: f64 = 2.0;

impl Pace {
    /// Helpers to wake for the next frame, the caller coding too.
    fn helpers(&self) -> usize {
        match (self.link_bps, self.coded) {
            (Some(bps), Some((took, bytes))) if bps > 0 && bytes > 0 => {
                let wire = bytes as f64 * 8.0 / bps as f64;
                let threads = (took.as_secs_f64() / wire * PACE_MARGIN).ceil();
                // At least one helper: a caller descheduled mid-frame must
                // not stall every strip behind it.
                (threads as usize).saturating_sub(1).max(1)
            }
            _ => usize::MAX,
        }
    }
}

/// Compresses one strip.
struct Lane {
    compressor: Compressor,
    output: OutputBuf<'static>,
    planar: planar::Encoder,
    /// This strip's chroma, split from NV12.
    chroma: Chroma,
    /// How coding the strip went, until the caller joins it.
    result: Result<(), Error>,
    /// This strip's work for a frame in tiles.
    tile: tiles::LaneTiles,
    /// How long coding the last strip took.
    took: Duration,
}

// SAFETY: `output` is an owned libjpeg-turbo allocation that only this lane
// references; it is not Send solely because it holds a raw pointer.
// The planar compressor is owned and used exclusively by this lane too.
unsafe impl Send for Lane {}

impl Lane {
    fn jpeg(&self) -> &[u8] {
        if self.planar.bytes.is_empty() {
            &self.output
        } else {
            &self.planar.bytes
        }
    }

    fn new() -> Result<Lane, Error> {
        Ok(Lane {
            compressor: Compressor::new()?,
            output: OutputBuf::new_owned(),
            planar: planar::Encoder::default(),
            chroma: Chroma::default(),
            result: Ok(()),
            tile: tiles::LaneTiles::default(),
            took: Duration::ZERO,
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
    /// NV12, whose chroma each strip splits itself.
    Nv12(Nv12<'a>),
    /// Packed 4:2:2 (YUY2/UYVY/YVYU), split per strip in parallel.
    Packed422(Packed422Frame<'a>),
}

impl Source<'_> {
    fn subsamp(&self) -> Subsamp {
        match self {
            Source::Packed { subsamp, .. } => *subsamp,
            Source::Planes(yuv) => yuv.subsamp,
            Source::Nv12(_) => Subsamp::Sub2x2,
            Source::Packed422(_) => Subsamp::Sub2x1,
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

    /// Compresses the rows `strip` covers into the lane.
    fn compress(
        &self,
        lane: &mut Lane,
        width: usize,
        strip: Strip,
        quality: u8,
    ) -> Result<(), Error> {
        let Lane {
            compressor,
            output,
            planar,
            chroma,
            ..
        } = lane;
        planar.bytes.clear();
        let yuv = match self {
            Source::Packed {
                data,
                pitch,
                format,
                subsamp,
                colorspace,
            } => {
                compressor.set_quality(quality.into())?;
                compressor.set_subsamp(*subsamp)?;
                compressor.set_colorspace(*colorspace)?;
                let image = Image {
                    pixels: &data[strip.y * pitch..],
                    width,
                    pitch: *pitch,
                    height: strip.rows,
                    format: *format,
                };
                return Ok(compressor.compress(image, output)?);
            }
            Source::Planes(yuv) => yuv.rows_from(strip.y),
            Source::Nv12(nv12) => nv12.strip(strip.y, strip.rows, chroma),
            Source::Packed422(packed) => packed.strip(strip.y, strip.rows, chroma),
        };
        // The raw planar writer takes full horizontal MCUs (16 px for
        // 4:2:0/4:2:2, 8 px for 4:4:4). TurboJPEG pads partial columns itself.
        if planar::Encoder::supports(yuv.subsamp, width) {
            return planar.compress(&yuv, width, strip.rows, quality);
        }
        compressor.set_quality(quality.into())?;
        compress_planes(compressor, output, &yuv, width, strip.rows)
    }
}

/// Compresses `rows` rows of `yuv`, from its first, into `output`.
fn compress_planes(
    compressor: &mut Compressor,
    output: &mut OutputBuf<'static>,
    yuv: &Yuv<'_>,
    width: usize,
    rows: usize,
) -> Result<(), Error> {
    compressor.set_colorspace(Colorspace::YCbCr)?;
    let [y_plane, u_plane, v_plane] = yuv.planes;
    let [y_stride, u_stride, v_stride] = yuv.strides;
    let image = YuvPlanesImage {
        y_plane,
        u_plane,
        v_plane,
        width,
        height: rows,
        y_stride,
        u_stride,
        v_stride,
        subsamp: yuv.subsamp,
    };
    compressor.compress_yuv_planes(&image, output)?;
    Ok(())
}

/// Compresses `source` into `out`, in strips when the frame has several MCU
/// rows and the pool runs.
fn compress(
    lanes: &mut Vec<Mutex<Lane>>,
    strips: &mut Vec<Strip>,
    source: &Source<'_>,
    (width, height): (usize, usize),
    quality: u8,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let interval = strips::plan(width, height, source.mcu(), strips_wanted(), strips);
    let count = strips.len();
    add_lanes(lanes, count)?;
    let lanes = &mut lanes[..count];
    let code = |k: usize, lane: &mut Lane| source.compress(lane, width, strips[k], quality);
    let work = |k: usize| code_in(&lanes[k], k, &code);
    match crew() {
        Some(crew) if count > 1 => crew.for_each(count, &work),
        _ => (0..count).for_each(work),
    }
    out.clear();
    for (k, lane) in lanes.iter_mut().enumerate() {
        let lane = lane.get_mut().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut lane.result, Ok(()))?;
        if count == 1 {
            out.extend_from_slice(lane.jpeg());
        } else if !strips::append_part(out, lane.jpeg(), k, count, interval, height) {
            return Err(Error::Codec("could not join JPEG strips".into()));
        }
    }
    Ok(())
}

fn add_lanes(lanes: &mut Vec<Mutex<Lane>>, count: usize) -> Result<(), Error> {
    while lanes.len() < count {
        lanes.push(Mutex::new(Lane::new()?));
    }
    Ok(())
}

enum PartBuffer<'a> {
    Whole(&'a mut Vec<u8>),
    Strip(&'a mut Vec<u8>),
}

/// What codes strip k into a lane.
type Coder<'a> = dyn Fn(usize, &mut Lane) -> Result<(), Error> + Sync + 'a;

/// Codes strip k in `lane` with `code`, leaving the result there.
fn code_in(lane: &Mutex<Lane>, k: usize, code: &Coder<'_>) {
    let mut lane = lock(lane);
    let started = Instant::now();
    let result = code(k, &mut lane);
    lane.took = started.elapsed();
    lane.result = result;
}

/// Codes strip k into `lanes[k]` for every lane, on the crew, and appends
/// each strip's part to `out` and hands it to `emit` in order, as soon as
/// it and every strip before it are coded, waking at most `wake` helpers.
/// Stops at the first error, so the last part is emitted only when every
/// strip coded. Returns the bytes emitted.
fn code_in_order(
    lanes: &[Mutex<Lane>],
    interval: u16,
    height: usize,
    code: &Coder<'_>,
    wake: usize,
    out: PartBuffer<'_>,
    emit: &mut dyn FnMut(Part<'_>),
) -> Result<usize, Error> {
    let count = lanes.len();
    let work = |k: usize| code_in(&lanes[k], k, code);
    let separate = matches!(out, PartBuffer::Strip(_));
    let (PartBuffer::Whole(out) | PartBuffer::Strip(out)) = out;
    out.clear();
    let mut failure = None;
    let mut bytes = 0;
    let mut ready = |k: usize| {
        if failure.is_some() {
            return;
        }
        let mut lane = lock(&lanes[k]);
        if separate {
            out.clear();
        }
        let start = out.len();
        if let Err(e) = std::mem::replace(&mut lane.result, Ok(())) {
            failure = Some(e);
        } else if !strips::append_part(out, lane.jpeg(), k, count, interval, height) {
            failure = Some(Error::Codec("could not join JPEG strips".into()));
        } else {
            drop(lane);
            bytes += out.len() - start;
            emit(Part {
                index: k as u16,
                last: k + 1 == count,
                data: &out[start..],
            });
        }
    };
    match crew() {
        Some(crew) if count > 1 => crew.for_each_in_order_waking(count, wake, &work, &mut ready),
        _ => (0..count).for_each(|k| {
            work(k);
            ready(k);
        }),
    }
    failure.map_or(Ok(bytes), Err)
}

/// One strip of a frame from [`Encoder::encode_parts`]. In order, the
/// parts are the whole JPEG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part<'a> {
    /// 0 for the first part, which carries the header.
    pub index: u16,
    pub last: bool,
    pub data: &'a [u8],
}

impl Encoder {
    pub fn new() -> Result<Encoder, Error> {
        Ok(Encoder {
            lanes: vec![Mutex::new(Lane::new()?)],
            strips: Vec::new(),
            scratch: Scratch::default(),
            alpha: Vec::new(),
            tiles: tiles::EncoderTiles::default(),
            pace: Pace::default(),
        })
    }

    /// Sets the slowest link rate, in bits per second, that frames in
    /// parts must keep up with (None: as fast as the crew can). Strips are
    /// then coded on only as many threads as keep comfortably ahead of it;
    /// the bytes are the same either way.
    pub fn set_link_rate(&mut self, bits_per_second: Option<u64>) {
        self.pace.link_bps = bits_per_second;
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
        let Encoder {
            lanes,
            strips,
            scratch,
            ..
        } = self;
        let source = source(frame, quality, scratch)?;
        let size = (frame.width() as usize, frame.height() as usize);
        compress(lanes, strips, &source, size, quality, out)
    }

    /// Compresses `frame` like [`encode`](Self::encode), in more strips, and
    /// calls `emit` with each [`Part`] in order as soon as it is coded, while
    /// later strips are still being coded. `out` ends up holding the whole
    /// JPEG, the parts back to back. On error some parts may have been
    /// emitted, never the last.
    pub fn encode_parts(
        &mut self,
        frame: &FrameRef<'_>,
        quality: u8,
        out: &mut Vec<u8>,
        emit: &mut dyn FnMut(Part<'_>),
    ) -> Result<(), Error> {
        self.parts(frame, quality, PartBuffer::Whole(out), emit)
    }

    /// Like [`Self::encode_parts`] for receivers that all accept strips.
    /// Each part reuses the same scratch space once the callback returns.
    pub fn stream_parts(
        &mut self,
        frame: &FrameRef<'_>,
        quality: u8,
        scratch: &mut Vec<u8>,
        emit: &mut dyn FnMut(Part<'_>),
    ) -> Result<(), Error> {
        self.parts(frame, quality, PartBuffer::Strip(scratch), emit)
    }

    fn parts(
        &mut self,
        frame: &FrameRef<'_>,
        quality: u8,
        out: PartBuffer<'_>,
        emit: &mut dyn FnMut(Part<'_>),
    ) -> Result<(), Error> {
        let Encoder {
            lanes,
            strips,
            scratch,
            pace,
            ..
        } = self;
        let source = source(frame, quality, scratch)?;
        let (width, height) = (frame.width() as usize, frame.height() as usize);
        let interval = strips::plan(width, height, source.mcu(), parts_wanted(), strips);
        add_lanes(lanes, strips.len())?;
        let lanes = &lanes[..strips.len()];
        let code = |k: usize, lane: &mut Lane| source.compress(lane, width, strips[k], quality);
        let bytes = code_in_order(lanes, interval, height, &code, pace.helpers(), out, emit)?;
        let took = lanes.iter().map(|lane| lock(lane).took).sum();
        pace.coded = Some((took, bytes));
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
        let Encoder {
            lanes,
            strips,
            alpha,
            ..
        } = self;
        let (pixels, pitch) = match frame.format() {
            PixelFormat::Rgba | PixelFormat::Bgra => {
                let (plane, _, _) = frame.plane(0);
                // Fast read-only opacity scan: opaque frames return immediately
                // without allocating or writing into `self.alpha`.
                let first_transparent = (0..height).find(|&y| {
                    let row = &plane.data[y * plane.linesize..][..width * 4];
                    !convert::row_is_opaque(row)
                });
                let Some(first_y) = first_transparent else {
                    return Ok(false);
                };
                alpha.clear();
                alpha.reserve(width * height);
                alpha.resize(first_y * width, 255);
                for y in first_y..height {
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
                let opaque = (0..height).all(|y| {
                    plane.data[y * plane.linesize..][..width]
                        .iter()
                        .all(|&a| a == 255)
                });
                if opaque {
                    return Ok(false);
                }
                (plane.data, plane.linesize)
            }
            _ => return Ok(false),
        };
        let source = Source::Packed {
            data: pixels,
            pitch,
            format: turbojpeg::PixelFormat::GRAY,
            subsamp: Subsamp::Gray,
            colorspace: Colorspace::Gray,
        };
        compress(lanes, strips, &source, (width, height), quality, out)?;
        Ok(true)
    }
}

/// What `frame` compresses from, after checking `quality` and its strides.
fn source<'a>(
    frame: &FrameRef<'a>,
    quality: u8,
    scratch: &'a mut Scratch,
) -> Result<Source<'a>, Error> {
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
    Ok(match frame.format() {
        PixelFormat::Rgba => packed(frame, turbojpeg::PixelFormat::RGBA),
        PixelFormat::Bgra => packed(frame, turbojpeg::PixelFormat::BGRA),
        PixelFormat::Bgrx => packed(frame, turbojpeg::PixelFormat::BGRX),
        PixelFormat::BgrxJfif => {
            let (plane, _, _) = frame.plane(0);
            Source::Packed {
                data: plane.data,
                pitch: plane.linesize,
                format: turbojpeg::PixelFormat::BGRX,
                subsamp: Subsamp::Sub2x2,
                colorspace: Colorspace::YCbCr,
            }
        }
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
        PixelFormat::Nv12 => Source::Nv12(convert::nv12(frame, scratch)),
        PixelFormat::Yuy2 => Source::Packed422(convert::packed_422(frame, convert::YUY2)),
        PixelFormat::Uyvy => Source::Packed422(convert::packed_422(frame, convert::UYVY)),
        PixelFormat::Yvyu => Source::Packed422(convert::packed_422(frame, convert::YVYU)),
    })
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

/// Decompresses JPEGs, decoding strips in parallel when present. Keep one
/// per worker to reuse the handles.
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
    /// Direct libjpeg raw planar strip decoder (reuses DQT/DHT, zero-copy entropy).
    planar: planar::Decoder,
    /// Fallback planar decompressor for whole JPEGs or narrow strides.
    planes: PlanesDecompressor,
    /// This lane's strip as a standalone JPEG (for packed RGB or fallback).
    jpeg: Vec<u8>,
}

impl DecodeLane {
    fn new() -> Result<DecodeLane, Error> {
        Ok(DecodeLane {
            packed: Decompressor::new()?,
            planar: planar::Decoder::default(),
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
        // SAFETY: the handle is valid and the JPEG is read within its length.
        if unsafe { turbojpeg::raw::tj3DecompressHeader(self.0, jpeg.as_ptr(), jpeg.len() as _) }
            != 0
        {
            return Err(self.error());
        }
        // The header libjpeg-turbo will decode by, not the one the caller
        // parsed: a crafted JPEG can show the two different sizes, and
        // libjpeg-turbo writes as many rows and columns as its own says.
        self.check_fits(planes.len(), strides, rows)?;
        // SAFETY: each pointer addresses `strides[i] * rows[i]` writable
        // bytes, and `check_fits` showed that every plane libjpeg-turbo
        // writes for this header fits in them; the JPEG is read within its
        // length.
        let failed = unsafe {
            turbojpeg::raw::tj3DecompressToYUVPlanes8(
                self.0,
                jpeg.as_ptr(),
                jpeg.len() as _,
                pointers.as_mut_ptr(),
                pitches.as_mut_ptr(),
            ) != 0
        };
        if failed {
            return Err(self.error());
        }
        Ok(())
    }

    /// Whether the planes libjpeg-turbo writes for the header just read fit
    /// `count` planes of `rows[i]` rows `strides[i]` bytes apart: as many
    /// planes (one for greyscale, three otherwise), no plane wider than its
    /// stride or taller than its rows.
    fn check_fits(&self, count: usize, strides: [usize; 3], rows: [usize; 3]) -> Result<(), Error> {
        use turbojpeg::raw;
        // SAFETY: the handle is valid; these read the parsed header.
        let (width, height, subsamp) = unsafe {
            (
                raw::tj3Get(self.0, raw::TJPARAM_TJPARAM_JPEGWIDTH as c_int),
                raw::tj3Get(self.0, raw::TJPARAM_TJPARAM_JPEGHEIGHT as c_int),
                raw::tj3Get(self.0, raw::TJPARAM_TJPARAM_SUBSAMP as c_int),
            )
        };
        let mismatch = || Error::Codec("JPEG header does not match the frame".into());
        let planes = if subsamp == raw::TJSAMP_TJSAMP_GRAY as c_int {
            1
        } else {
            3
        };
        if width <= 0 || height <= 0 || subsamp < 0 || planes != count.min(3) {
            return Err(mismatch());
        }
        for i in 0..planes {
            let component = i as c_int;
            // SAFETY: pure functions of their arguments.
            let (plane_width, plane_height) = unsafe {
                (
                    raw::tj3YUVPlaneWidth(component, width, subsamp),
                    raw::tj3YUVPlaneHeight(component, height, subsamp),
                )
            };
            let (Ok(plane_width), Ok(plane_height)) =
                (usize::try_from(plane_width), usize::try_from(plane_height))
            else {
                return Err(mismatch());
            };
            if plane_width > strides[i] || plane_height > rows[i] {
                return Err(mismatch());
            }
        }
        Ok(())
    }

    /// libjpeg-turbo's message for the last failure.
    fn error(&self) -> Error {
        // SAFETY: the handle is valid; the string lives until its next call.
        let message = unsafe { std::ffi::CStr::from_ptr(turbojpeg::raw::tj3GetErrorStr(self.0)) };
        Error::Codec(message.to_string_lossy().into_owned())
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
        Some(cuts) => (cuts.head.strips.clone(), Some(cuts)),
        None => (vec![Strip { y: 0, rows: height }], None),
    }
}

/// Cuts the next strip's run off the front of `region`: `len` bytes, or all
/// that is left for the `last` strip.
fn cut<'a>(region: &mut &'a mut [u8], len: usize, last: bool) -> &'a mut [u8] {
    let len = if last {
        region.len()
    } else {
        len.min(region.len())
    };
    let (run, rest) = std::mem::take(region).split_at_mut(len);
    *region = rest;
    run
}

/// How a decoded image lies in its buffer.
#[derive(Debug, Clone, Copy)]
enum Shape {
    /// Interleaved `format` pixels, rows `pitch` apart.
    Rows {
        width: usize,
        pitch: usize,
        format: turbojpeg::PixelFormat,
    },
    /// Planes laid out by [`yuv_layout`]: one for greyscale, three for YCbCr.
    Planes {
        subsamp: Subsamp,
        layout: [PlaneLayout; MAX_PLANES],
    },
}

/// Where one strip decodes to: its rows of the image.
enum Target<'a> {
    Rows {
        run: &'a mut [u8],
        width: usize,
        pitch: usize,
        rows: usize,
        format: turbojpeg::PixelFormat,
    },
    Planes {
        /// The first `count` hold this strip's rows of each plane.
        runs: [&'a mut [u8]; 3],
        count: usize,
        strides: [usize; 3],
        rows: [usize; 3],
    },
}

/// Cuts `pixels`, an image of `shape`, into the rows each strip decodes to.
fn targets<'a>(shape: &Shape, pixels: &'a mut [u8], strips: &[Strip]) -> Vec<Target<'a>> {
    let last = |k: usize| k + 1 == strips.len();
    match *shape {
        Shape::Rows {
            width,
            pitch,
            format,
        } => {
            let mut rest = pixels;
            strips
                .iter()
                .enumerate()
                .map(|(k, strip)| Target::Rows {
                    run: cut(&mut rest, strip.rows * pitch, last(k)),
                    width,
                    pitch,
                    rows: strip.rows,
                    format,
                })
                .collect()
        }
        Shape::Planes { subsamp, layout } => {
            let (count, chroma_down) = if subsamp == Subsamp::Gray {
                (1, 1)
            } else {
                (3, subsamp.height())
            };
            // Planes lie back to back: cut the buffer at each plane's offset.
            let mut regions: [&mut [u8]; 3] = Default::default();
            let mut rest = pixels;
            for p in 0..count {
                regions[p] = if p + 1 == count {
                    std::mem::take(&mut rest)
                } else {
                    cut(&mut rest, layout[p + 1].offset - layout[p].offset, false)
                };
            }
            let strides = [layout[0].linesize, layout[1].linesize, layout[2].linesize];
            strips
                .iter()
                .enumerate()
                .map(|(k, strip)| {
                    let mut runs: [&mut [u8]; 3] = Default::default();
                    for p in 0..count {
                        let down = if p == 0 { 1 } else { chroma_down };
                        let len = strip.rows / down * strides[p];
                        runs[p] = cut(&mut regions[p], len, last(k));
                    }
                    let luma = strip.rows.next_multiple_of(chroma_down);
                    Target::Planes {
                        runs,
                        count,
                        strides,
                        rows: [luma, luma / chroma_down, luma / chroma_down],
                    }
                })
                .collect()
        }
    }
}

impl DecodeLane {
    /// Decodes a whole JPEG `jpeg` into `target`.
    fn decode_whole(&mut self, jpeg: &[u8], target: Target<'_>) -> Result<(), Error> {
        match target {
            Target::Rows {
                run,
                width,
                pitch,
                rows,
                format,
            } => {
                let image = Image {
                    pixels: run,
                    width,
                    pitch,
                    height: rows,
                    format,
                };
                self.packed.decompress(jpeg, image)?;
                Ok(())
            }
            Target::Planes {
                mut runs,
                count,
                strides,
                rows,
            } => self.planes.decode(jpeg, &mut runs[..count], strides, rows),
        }
    }

    /// Decodes strip `k` of a stitched JPEG (`head`, `first`, borrowed
    /// `entropy`) into `target`. Planar YCbCr and greyscale strips decode
    /// directly without copying `entropy` or re-parsing DQT/DHT tables.
    fn decode_strip(
        &mut self,
        head: &strips::Head,
        first: &[u8],
        k: usize,
        entropy: &[u8],
        target: Target<'_>,
    ) -> Result<(), Error> {
        match target {
            Target::Planes {
                mut runs,
                count,
                strides,
                rows,
            } => match self.planar.decode_strip(
                planar::StripInput {
                    head,
                    first,
                    index: k,
                    entropy,
                },
                &mut runs[..count],
                strides,
                rows,
            ) {
                planar::DecodeOutcome::Ok => Ok(()),
                planar::DecodeOutcome::Err(e) => Err(e),
                planar::DecodeOutcome::Fallback => {
                    head.write(first, k, entropy, &mut self.jpeg);
                    self.planes
                        .decode(&self.jpeg, &mut runs[..count], strides, rows)
                }
            },
            target @ Target::Rows { .. } => {
                head.write(first, k, entropy, &mut self.jpeg);
                let jpeg = std::mem::take(&mut self.jpeg);
                let result = self.decode_whole(&jpeg, target);
                self.jpeg = jpeg;
                result
            }
        }
    }
}

/// Decodes `jpeg` into `pixels`, an image of `shape` and `height` rows, in
/// parallel strips when it was stitched.
fn decode_image(
    lanes: &mut Vec<DecodeLane>,
    jpeg: &[u8],
    pixels: &mut [u8],
    height: usize,
    shape: &Shape,
) -> Result<(), Error> {
    let (strips, cuts) = pieces(jpeg, height);
    let work = targets(shape, pixels, &strips);
    while lanes.len() < work.len() {
        lanes.push(DecodeLane::new()?);
    }
    each_lane(lanes, work, |k, lane, target| match cuts.as_ref() {
        Some(cuts) => {
            let entropy = cuts.strip_data(jpeg, k);
            lane.decode_strip(&cuts.head, jpeg, k, entropy, target)
        }
        None => lane.decode_whole(jpeg, target),
    })
}

/// Checks a JPEG's header before anything grows, and lays `out` out for
/// it: I420, I422 or I444 for YCbCr, Y800 for greyscale, Bgrx for RGB.
/// Returns how the image lies in the pixels it returns.
fn prepare<'a>(
    header: &turbojpeg::DecompressHeader,
    out: &'a mut OwnedFrame,
) -> Result<(Shape, &'a mut [u8]), Error> {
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
        let shape = Shape::Rows {
            width,
            pitch,
            format: turbojpeg::PixelFormat::BGRX,
        };
        return Ok((shape, pixels));
    }
    let subsamp = header.subsamp;
    let len = turbojpeg::yuv_pixels_len(width, DECODE_ALIGN, height, subsamp)?;
    let layout = yuv_layout(width, height, subsamp);
    let pixels = out.prepare(format, frame_width, frame_height, layout, len);
    Ok((Shape::Planes { subsamp, layout }, pixels))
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
            let shape = Shape::Rows {
                width: w,
                pitch: w,
                format: turbojpeg::PixelFormat::GRAY,
            };
            decode_image(lanes, jpeg, alpha, h, &shape)?;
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
        let shape = Shape::Rows {
            width: w,
            pitch,
            format: turbojpeg::PixelFormat::GRAY,
        };
        decode_image(
            lanes,
            jpeg,
            &mut pixels[offset..offset + pitch * h],
            h,
            &shape,
        )
    }

    fn decode_into(&mut self, jpeg: &[u8], out: &mut OwnedFrame) -> Result<(), Error> {
        let header = self.decompressor.read_header(jpeg)?;
        let (shape, pixels) = prepare(&header, out)?;
        decode_image(&mut self.lanes, jpeg, pixels, header.height, &shape)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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

#[cfg(test)]
mod planes_tests {
    use super::*;
    use crate::frame::Plane;

    /// A 64×48 I420 JPEG.
    fn jpeg_64x48() -> Vec<u8> {
        let (luma, chroma) = (vec![128u8; 64 * 48], vec![128u8; 32 * 24]);
        let planes = [
            Plane {
                data: &luma,
                linesize: 64,
            },
            Plane {
                data: &chroma,
                linesize: 32,
            },
            Plane {
                data: &chroma,
                linesize: 32,
            },
        ];
        let frame = FrameRef::new(PixelFormat::I420, 64, 48, &planes).unwrap();
        let mut jpeg = Vec::new();
        Encoder::new()
            .unwrap()
            .encode(&frame, 90, &mut jpeg)
            .unwrap();
        jpeg
    }

    #[test]
    fn a_jpeg_taller_or_wider_than_its_planes_is_refused_before_decoding() {
        let jpeg = jpeg_64x48();
        let mut decompressor = PlanesDecompressor::new().unwrap();
        // Room for a 16-row strip only: libjpeg-turbo would write 48 rows.
        let (mut y, mut u, mut v) = (vec![0u8; 64 * 16], vec![0u8; 32 * 8], vec![0u8; 32 * 8]);
        let result = decompressor.decode(
            &jpeg,
            &mut [&mut y, &mut u, &mut v],
            [64, 32, 32],
            [16, 8, 8],
        );
        assert!(result.is_err());
        // Too narrow: 32-byte luma rows for a 64-wide image.
        let (mut y, mut u, mut v) = (vec![0u8; 32 * 48], vec![0u8; 16 * 24], vec![0u8; 16 * 24]);
        let result = decompressor.decode(
            &jpeg,
            &mut [&mut y, &mut u, &mut v],
            [32, 16, 16],
            [48, 24, 24],
        );
        assert!(result.is_err());
        // The planes it needs decode.
        let (mut y, mut u, mut v) = (vec![0u8; 64 * 48], vec![0u8; 32 * 24], vec![0u8; 32 * 24]);
        decompressor
            .decode(
                &jpeg,
                &mut [&mut y, &mut u, &mut v],
                [64, 32, 32],
                [48, 24, 24],
            )
            .unwrap();
    }
}

#[cfg(test)]
mod parts_tests {
    use super::*;

    #[test]
    fn pace_wakes_enough_helpers_to_code_twice_as_fast_as_the_link() {
        let pace = |link_bps, coded| Pace { link_bps, coded }.helpers();
        let ms = Duration::from_millis;
        // No rate, or nothing coded yet: the whole crew.
        assert_eq!(pace(None, Some((ms(6), 1_000_000))), usize::MAX);
        assert_eq!(pace(Some(940_000_000), None), usize::MAX);
        // 1 MB on gigabit takes 8.5 ms; 6 ms of coding needs 2 threads.
        assert_eq!(pace(Some(940_000_000), Some((ms(6), 1_000_000))), 1);
        // On 2.5 GbE 3.4 ms: 4 threads.
        assert_eq!(pace(Some(2_350_000_000), Some((ms(6), 1_000_000))), 3);
        // On loopback's 20 Gbit/s, all of a 16-thread crew.
        assert!(pace(Some(20_000_000_000), Some((ms(6), 1_000_000))) >= 15);
        // Never the caller alone.
        assert_eq!(pace(Some(1_000), Some((ms(6), 1_000_000))), 1);
    }

    /// A greyscale image 16 wide and `rows` tall, its strips of 16 rows and
    /// their restart interval.
    fn grey(rows: usize) -> (Vec<u8>, Vec<Strip>, u16) {
        let pixels = (0..16 * rows).map(|i| (i * 7 % 251) as u8).collect();
        let mut strips = Vec::new();
        let interval = strips::plan(16, rows, (8, 8), rows / 16, &mut strips);
        assert!(strips.iter().all(|s| s.rows == 16));
        (pixels, strips, interval)
    }

    fn lanes(count: usize) -> Vec<Mutex<Lane>> {
        let mut lanes = Vec::new();
        add_lanes(&mut lanes, count).unwrap();
        lanes
    }

    /// Codes strip k of `pixels`; later strips finish sooner.
    fn coder<'a>(
        pixels: &'a [u8],
        strips: &'a [Strip],
    ) -> impl Fn(usize, &mut Lane) -> Result<(), Error> + Sync + 'a {
        move |k, lane| {
            let micros = 20 * (strips.len() - k) as u64;
            std::thread::sleep(Duration::from_micros(micros));
            let source = Source::Packed {
                data: pixels,
                pitch: 16,
                format: turbojpeg::PixelFormat::GRAY,
                subsamp: Subsamp::Gray,
                colorspace: Colorspace::Gray,
            };
            source.compress(lane, 16, strips[k], 90)
        }
    }

    #[test]
    fn many_parts_leave_in_order_and_join_to_the_whole_jpeg() {
        let (pixels, strips, interval) = grey(16 * MAX_PARTS);
        let lanes = lanes(strips.len());
        let code = coder(&pixels, &strips);
        let mut decoder = Decoder::new().unwrap();
        for _ in 0..20 {
            let (mut out, mut parts) = (Vec::new(), Vec::new());
            let mut emit = |part: Part<'_>| parts.push((part.index, part.last, part.data.to_vec()));
            code_in_order(
                &lanes,
                interval,
                16 * MAX_PARTS,
                &code,
                usize::MAX,
                PartBuffer::Whole(&mut out),
                &mut emit,
            )
            .unwrap();
            let indices: Vec<u16> = parts.iter().map(|p| p.0).collect();
            assert_eq!(indices, (0..MAX_PARTS as u16).collect::<Vec<_>>());
            assert!(
                parts
                    .iter()
                    .all(|p| p.1 == (usize::from(p.0) + 1 == MAX_PARTS))
            );
            assert_eq!(
                parts.iter().flat_map(|p| p.2.clone()).collect::<Vec<_>>(),
                out
            );
            let mut frame = OwnedFrame::new();
            decoder.decode(&out, &mut frame).unwrap();
            assert_eq!(frame.height() as usize, 16 * MAX_PARTS);
        }
    }

    #[test]
    fn an_error_in_one_strip_stops_the_parts_there_and_is_returned() {
        let (pixels, strips, interval) = grey(16 * 12);
        let lanes = lanes(strips.len());
        let good = coder(&pixels, &strips);
        let code = |k: usize, lane: &mut Lane| {
            if k == 5 {
                Err(Error::Codec("strip 5".into()))
            } else {
                good(k, lane)
            }
        };
        for _ in 0..50 {
            let mut indices = Vec::new();
            let mut emit = |part: Part<'_>| {
                assert!(!part.last);
                indices.push(part.index);
            };
            let result = code_in_order(
                &lanes,
                interval,
                16 * 12,
                &code,
                usize::MAX,
                PartBuffer::Whole(&mut Vec::new()),
                &mut emit,
            );
            assert_eq!(result, Err(Error::Codec("strip 5".into())));
            assert_eq!(indices, [0, 1, 2, 3, 4]);
        }
    }

    #[test]
    fn a_panic_in_one_strip_reaches_the_caller_and_leaves_the_lanes_usable() {
        let (pixels, strips, interval) = grey(16 * 12);
        let lanes = lanes(strips.len());
        let good = coder(&pixels, &strips);
        let code = |k: usize, lane: &mut Lane| {
            assert_ne!(k, 5, "strip 5 fails");
            good(k, lane)
        };
        let mut decoder = Decoder::new().unwrap();
        for _ in 0..20 {
            let mut indices = Vec::new();
            let mut emit = |part: Part<'_>| {
                assert!(!part.last);
                indices.push(part.index);
            };
            let result = catch_unwind(AssertUnwindSafe(|| {
                code_in_order(
                    &lanes,
                    interval,
                    16 * 12,
                    &code,
                    usize::MAX,
                    PartBuffer::Whole(&mut Vec::new()),
                    &mut emit,
                )
            }));
            assert!(result.is_err());
            assert!(indices.len() <= 5 && indices.iter().copied().eq(0..indices.len() as u16));
            // Strip 5's lane was poisoned; the next frame codes in it anyway.
            let (mut out, mut count) = (Vec::new(), 0);
            let mut emit = |part: Part<'_>| {
                assert_eq!(usize::from(part.index), count);
                count += 1;
            };
            code_in_order(
                &lanes,
                interval,
                16 * 12,
                &good,
                usize::MAX,
                PartBuffer::Whole(&mut out),
                &mut emit,
            )
            .unwrap();
            assert_eq!(count, strips.len());
            decoder.decode(&out, &mut OwnedFrame::new()).unwrap();
        }
    }
}

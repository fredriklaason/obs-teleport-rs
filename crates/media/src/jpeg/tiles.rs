//! Frames that carry only the tiles that changed since the frame before.
//!
//! A frame in tiles is cut into the same strips as a frame in parts
//! ([`Encoder::encode_parts`]), and each strip into tiles a whole number of
//! MCUs wide. Only the tiles that changed (or that the caller asks to
//! resend) are coded; each maximal run of such tiles in a strip
//! is coded as a JPEG of its own, the run's width and the strip's height, with
//! the frame's settings. Unchanged tiles are not coded or sent.
//!
//! Whether a tile changed is judged against the source the receiver's copy
//! of it is a picture of: the previous frame for a tile coded (or
//! bit-identical) since, else the encoder's held copy of what it was last
//! coded from. With a [`Tolerance`] other than [`Tolerance::EXACT`], a tile whose
//! samples all stay within it of that source is skipped too, and coded
//! again from the current frame when it drifts out of it or its turn to be
//! refreshed comes. The receiver cannot tell the difference.
//!
//! The receiver ([`TileDecoder`]) keeps a reference picture per connection.
//! Every strip of every frame is applied to it in order: coded runs are
//! decoded straight into the reference's rows, then the strip's rows are
//! copied into the frame being shown. A frame's strip waits for the previous
//! frame's same strip, so strips of two frames can decode at once without
//! racing. The reference is updated even for frames that are not shown (late,
//! no frame buffer free), so dropping a frame never breaks it. Only a frame
//! that never fully arrived, or that failed to decode, leaves tiles unknown:
//! every tile of a strip that failed, and the whole reference when a first
//! part is refused. A later frame that skips one of them cannot be shown
//! ([`Error::Stale`]) until a frame codes that tile again.
//!
//! JPEG coding is per 8×8 block, and these JPEGs use raw (unscaled) planes,
//! so a tile decodes to exactly the samples the whole strip would: a frame
//! in tiles shows the same pixels as the same frame sent whole.
//!
//! Each part's bytes (little-endian):
//!
//! ```text
//! u8 flags                  bit 0: a header section follows
//! [u16 n, n bytes]          header: SOI..SOS of the frame's settings, frame size in SOF
//! [u16 strip_rows, u16 tile_width]
//! u16 tiles                 tiles in this strip
//! ceil(tiles/8) bytes       bit i (LSB first): tile i is coded
//! per run of coded tiles:   u32 n, n bytes of entropy-coded data
//! ```
//!
//! Part 0 always carries the header section.

use super::parts::{DecodeThreads, Job};
use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Narrow enough to skip the still areas beside moving detail without
/// breaking motion into too many short JPEG scans.
pub const TILE_WIDTH: usize = 64;

/// Most tiles across one strip a receiver accepts.
const MAX_COLS: usize = 1024;

/// How long a strip waits for the previous frame's same strip before it
/// gives up on the reference (only a bug could make it wait at all long).
const TURN_TIMEOUT: Duration = Duration::from_secs(2);

/// Strips and tiles of a frame in tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileGrid {
    width: usize,
    height: usize,
    strip_rows: usize,
    tile_width: usize,
    strips: usize,
    cols: usize,
}

impl TileGrid {
    fn new(
        width: usize,
        height: usize,
        mcu: (usize, usize),
        strip_rows: usize,
        tile_width: usize,
    ) -> Option<TileGrid> {
        let ok = width > 0
            && height > 0
            && width.is_multiple_of(mcu.0)
            && strip_rows > 0
            && strip_rows.is_multiple_of(mcu.1)
            && tile_width > 0
            && tile_width.is_multiple_of(mcu.0);
        let strips = height.div_ceil(strip_rows.max(1));
        let cols = width.div_ceil(tile_width.max(1));
        (ok && strips <= MAX_PARTS && cols <= MAX_COLS).then_some(TileGrid {
            width,
            height,
            strip_rows,
            tile_width,
            strips,
            cols,
        })
    }

    /// Tiles in the frame, strip by strip.
    pub fn tiles(&self) -> usize {
        self.strips * self.cols
    }

    pub fn strips(&self) -> usize {
        self.strips
    }

    /// Tiles across one strip.
    pub fn cols(&self) -> usize {
        self.cols
    }

    fn strip(&self, k: usize) -> Strip {
        let y = k * self.strip_rows;
        Strip {
            y,
            rows: self.strip_rows.min(self.height - y),
        }
    }

    /// Left edge and width in pixels of tiles `c..c + n`.
    fn span(&self, c: usize, n: usize) -> (usize, usize) {
        let x = c * self.tile_width;
        (x, ((c + n) * self.tile_width).min(self.width) - x)
    }
}

/// How far a tile may stay from the source the receiver's copy of it was
/// coded from and still be skipped.
///
/// A tile is coded again when any sample differs by more than `max`, or the
/// mean difference over any 8×8 block of a plane's samples (each channel of
/// an interleaved plane on its own) exceeds `block_mean`/16: noise of a
/// level or so is skipped, but a fade, a slow gradient or a faint change
/// over an area is caught once it is worth a fraction of a level. A tile
/// skipped while it differs is coded again at its turn in a cycle of
/// `refresh` frames (each tile its own frame of the cycle, so refreshes
/// never bunch), so nothing stays off for longer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tolerance {
    /// Largest difference of any sample; 0 skips bit-identical tiles only.
    pub max: u8,
    /// Largest |mean difference| over an 8×8 block, in 1/16 of a level.
    pub block_mean: u16,
    /// Cycle, in frames, in which a tile skipped with a difference is coded
    /// again; 0 never.
    pub refresh: u32,
}

impl Tolerance {
    /// Skip only tiles that are bit-identical to what the receiver holds.
    pub const EXACT: Tolerance = Tolerance {
        max: 0,
        block_mean: 0,
        refresh: 0,
    };

    /// Skip tiles that differ only by capture noise.
    pub const NOISE: Tolerance = Tolerance {
        max: 2,
        block_mean: 8,
        refresh: 120,
    };

    /// Whether tile `index` is due for a refresh in frame `frame`.
    fn refresh_due(&self, index: usize, frame: u64) -> bool {
        if self.refresh == 0 {
            return false;
        }
        let n = u64::from(self.refresh);
        // Spread tiles over the cycle in a scattered order, so neighbours
        // refresh in different frames.
        let phase = ((index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) % n;
        (frame + phase).is_multiple_of(n)
    }
}

impl Default for Tolerance {
    fn default() -> Tolerance {
        Tolerance::EXACT
    }
}

/// What [`Encoder::encode_tiles`] did with a frame's tiles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TileCounts {
    pub tiles: usize,
    /// Tiles coded.
    pub coded: usize,
    /// Tiles skipped although they differ, within the tolerance.
    pub close: usize,
    /// Tiles coded only because their refresh was due.
    pub refreshed: usize,
}

/// One flag per tile of a frame, strip by strip.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TileMask(Vec<bool>);

impl TileMask {
    pub fn new() -> TileMask {
        TileMask::default()
    }

    /// `len` tiles, all `value`.
    pub fn filled(len: usize, value: bool) -> TileMask {
        TileMask(vec![value; len])
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, i: usize) -> bool {
        self.0.get(i).copied().unwrap_or(false)
    }

    /// Tiles set.
    pub fn count(&self) -> usize {
        self.0.iter().filter(|&&b| b).count()
    }

    /// Sets every tile `other` sets; grows to `other`'s length.
    pub fn add(&mut self, other: &TileMask) {
        if self.0.len() < other.0.len() {
            self.0.resize(other.0.len(), false);
        }
        for (a, &b) in self.0.iter_mut().zip(&other.0) {
            *a |= b;
        }
    }

    pub fn fill(&mut self, len: usize, value: bool) {
        self.0.clear();
        self.0.resize(len, value);
    }
}

/// One strip of a frame from [`Encoder::encode_tiles`], in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileEmit<'a> {
    pub index: u16,
    pub last: bool,
    /// The part for receivers that take tiles.
    pub tiles: &'a [u8],
    /// The same strip as a [`Part`] for receivers that take whole strips,
    /// when the caller asked for them (every tile is then coded).
    pub legacy: Option<&'a [u8]>,
}

/// What a frame in tiles was coded with: a change forces every tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Key {
    quality: u8,
    format: PixelFormat,
    width: u32,
    height: u32,
    grid: TileGrid,
}

/// The encoder's memory between frames in tiles.
#[derive(Debug, Default)]
pub(super) struct EncoderTiles {
    key: Option<Key>,
    /// The frame header for these settings, frame size in its SOF.
    header: Vec<u8>,
    /// Part being assembled.
    part: Vec<u8>,
    /// Whether the lanes' held copies are what the last frame coded.
    held: bool,
    /// Only a small fraction of the last frame needed coding.
    quiet: bool,
    /// Frames coded in tiles, for the refresh cycle.
    frame: u64,
}

/// One strip's tile work, in its lane.
#[derive(Debug, Default)]
pub(super) struct LaneTiles {
    changed: Vec<bool>,
    coded: Vec<bool>,
    /// Count, mask and runs of this strip's part.
    body: Vec<u8>,
    /// Header from this strip's first run (frame size patched in), if any.
    header: Vec<u8>,
    /// Per plane, the strip's rows, of which a tile's columns hold what its
    /// receiver copy was coded from while `own` says so (it was skipped
    /// while it differed from the frame then); other tiles' receiver copies
    /// are of the previous frame.
    held: [Vec<u8>; MAX_PLANES],
    own: Vec<bool>,
    /// Tiles skipped within the tolerance this frame.
    close: Vec<bool>,
    /// Per sample of a tile's row, differences summed over a band of rows
    /// while comparing.
    sums: Vec<i16>,
    counts: TileCounts,
}

/// Bytes per pixel of a packed source.
fn packed_bytes(format: turbojpeg::PixelFormat) -> usize {
    format.size()
}

impl Source<'_> {
    /// The strip's planes, split once for all of its runs (None for packed
    /// pixels, which are read in place).
    fn strip_yuv<'c>(&'c self, strip: Strip, chroma: &'c mut Chroma) -> Option<Yuv<'c>> {
        match self {
            Source::Packed { .. } => None,
            Source::Planes(yuv) => Some(yuv.rows_from(strip.y)),
            Source::Nv12(nv12) => Some(nv12.strip(strip.y, strip.rows, chroma)),
            Source::Packed422(packed) => Some(packed.strip(strip.y, strip.rows, chroma)),
        }
    }

    /// Compresses the `w` columns from `x` of the strip's rows (planes from
    /// [`Self::strip_yuv`]) into the lane's output.
    #[allow(clippy::too_many_arguments)]
    fn compress_region(
        &self,
        compressor: &mut Compressor,
        output: &mut OutputBuf<'static>,
        planar: &mut planar::Encoder,
        yuv: Option<&Yuv<'_>>,
        (x, w): (usize, usize),
        strip: Strip,
        quality: u8,
    ) -> Result<(), Error> {
        planar.bytes.clear();
        match (self, yuv) {
            (
                Source::Packed {
                    data,
                    pitch,
                    format,
                    subsamp,
                    colorspace,
                },
                _,
            ) => {
                compressor.set_quality(quality.into())?;
                compressor.set_subsamp(*subsamp)?;
                compressor.set_colorspace(*colorspace)?;
                let image = Image {
                    pixels: &data[strip.y * pitch + x * packed_bytes(*format)..],
                    width: w,
                    pitch: *pitch,
                    height: strip.rows,
                    format: *format,
                };
                Ok(compressor.compress(image, output)?)
            }
            (_, Some(yuv)) => {
                let down = yuv.subsamp.width();
                let [y_plane, u_plane, v_plane] = yuv.planes;
                let region = Yuv {
                    planes: [&y_plane[x..], &u_plane[x / down..], &v_plane[x / down..]],
                    strides: yuv.strides,
                    subsamp: yuv.subsamp,
                };
                if planar::Encoder::supports(region.subsamp, w) {
                    return planar.compress(&region, w, strip.rows, quality);
                }
                compressor.set_quality(quality.into())?;
                compress_planes(compressor, output, &region, w, strip.rows)
            }
            _ => Err(Error::Codec("no planes for a tile".into())),
        }
    }
}

fn lane_jpeg<'a>(planar: &'a planar::Encoder, output: &'a OutputBuf<'static>) -> &'a [u8] {
    if planar.bytes.is_empty() {
        output
    } else {
        &planar.bytes
    }
}

/// Tiles start on whole MCUs. Count the samples before each edge directly.
/// Scaling rows by the ratio of plane heights would count the first chroma
/// row of the next strip twice on odd-height 4:2:0 frames.
fn plane_span(
    format: PixelFormat,
    plane: usize,
    (x0, x1): (usize, usize),
    (y0, y1): (usize, usize),
) -> ((usize, usize), (usize, usize)) {
    let bytes = |x| crate::format::row_bytes(format, x as u32, plane);
    let rows = |y| crate::format::plane_rows(format, y as u32, plane);
    ((bytes(x0), bytes(x1)), (rows(y0), rows(y1)))
}

/// Whether the pixels in rows `y0..y1`, columns `x0..x1` differ between
/// `a` and `b` (same format and size).
fn region_differs(
    a: &FrameRef<'_>,
    b: &FrameRef<'_>,
    xs: (usize, usize),
    ys: (usize, usize),
) -> bool {
    let format = a.format();
    a.planes()
        .iter()
        .zip(b.planes())
        .enumerate()
        .any(|(p, (pa, pb))| {
            let ((bx0, bx1), (r0, r1)) = plane_span(format, p, xs, ys);
            if bx0 == 0 && bx1 == pa.linesize && bx1 == pb.linesize {
                let span = r0 * bx1..r1 * bx1;
                return pa.data[span.clone()] != pb.data[span];
            }
            (r0..r1).any(|r| {
                pa.data[r * pa.linesize + bx0..r * pa.linesize + bx1]
                    != pb.data[r * pb.linesize + bx0..r * pb.linesize + bx1]
            })
        })
}

/// How a tile compares with the source the receivers' copy of it is a
/// picture of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Likeness {
    Same,
    /// Different, within the tolerance.
    Close,
    Far,
}

/// Channels interleaved in `plane` of `format`, each judged on its own.
fn channels(format: PixelFormat, plane: usize) -> usize {
    match (format, plane) {
        (PixelFormat::Nv12, 1) => 2,
        (PixelFormat::Yuy2 | PixelFormat::Uyvy | PixelFormat::Yvyu | PixelFormat::BgrxJfif, _) => 4,
        _ => 1,
    }
}

/// Plane rows `r0..r1` and byte columns `bx0..bx1` of strip `strip` and
/// pixel columns `xs`.
type Span = ((usize, usize), (usize, usize));

fn strip_span(frame: &FrameRef<'_>, plane: usize, xs: (usize, usize), strip: Strip) -> Span {
    plane_span(frame.format(), plane, xs, (strip.y, strip.y + strip.rows))
}

/// Compares columns `xs` of strip `strip` of `frame` with `reference`.
fn likeness(
    frame: &FrameRef<'_>,
    reference: Against<'_>,
    xs: (usize, usize),
    strip: Strip,
    tolerance: &Tolerance,
    sums: &mut Vec<i16>,
) -> Likeness {
    let mut likeness = Likeness::Same;
    for (p, plane) in frame.planes().iter().enumerate() {
        let ((bx0, bx1), (r0, r1)) = strip_span(frame, p, xs, strip);
        // The reference plane's bytes, row pitch and first row.
        let (theirs, pitch, origin) = match reference {
            Against::Held(held) => {
                let ((_, _), (h0, _)) = strip_span(frame, p, (0, frame.width() as usize), strip);
                let stride = crate::format::row_bytes(frame.format(), frame.width(), p);
                (&held[p][..], stride, h0)
            }
            Against::Frame(previous) => {
                let plane = &previous.planes()[p];
                (plane.data, plane.linesize, 0)
            }
        };
        let len = bx1 - bx0;
        let row = |r: usize| {
            (
                &plane.data[r * plane.linesize + bx0..][..len],
                &theirs[(r - origin) * pitch + bx0..][..len],
            )
        };
        let rows = (r0..r1).map(row);
        let found = match channels(frame.format(), p) {
            1 => plane_likeness::<1>(rows, tolerance, sums),
            2 => plane_likeness::<2>(rows, tolerance, sums),
            _ => plane_likeness::<4>(rows, tolerance, sums),
        };
        match found {
            Likeness::Far => return Likeness::Far,
            Likeness::Close => likeness = Likeness::Close,
            Likeness::Same => {}
        }
    }
    likeness
}

/// What a tile is compared with: the previous frame (which the receiver's
/// copy of the tile was coded from, or is bit-identical to), or the strip's
/// held copy for a tile skipped while it differed.
#[derive(Clone, Copy)]
enum Against<'a> {
    Frame(&'a FrameRef<'a>),
    Held(&'a [Vec<u8>; MAX_PLANES]),
}

/// [`likeness`] for one plane of `C` interleaved channels, row pairs
/// (current, reference) from the top. Differences are summed per sample
/// over each band of 8 rows (so the work vectorizes), then per block.
fn plane_likeness<'a, const C: usize>(
    mut rows: impl Iterator<Item = (&'a [u8], &'a [u8])>,
    tolerance: &Tolerance,
    sums: &mut Vec<i16>,
) -> Likeness {
    // A block is 8 rows of 8 samples of each channel.
    let block = 8 * C;
    let mut likeness = Likeness::Same;
    loop {
        let mut band: i32 = 0;
        let mut differs = false;
        for (now, theirs) in rows.by_ref().take(8) {
            band += 1;
            if now == theirs {
                continue;
            }
            if !differs {
                differs = true;
                sums.clear();
                sums.resize(now.len(), 0);
            }
            let mut worst = 0u16;
            for (sum, (a, b)) in sums.iter_mut().zip(now.iter().zip(theirs)) {
                let d = i16::from(*a) - i16::from(*b);
                *sum += d;
                worst = worst.max(d.unsigned_abs());
            }
            if worst > u16::from(tolerance.max) {
                return Likeness::Far;
            }
        }
        if band == 0 {
            return likeness;
        }
        if differs {
            likeness = Likeness::Close;
            // Every block but a frame's last few rows holds 8 × 8 samples
            // of each channel (tiles are whole MCUs wide).
            let limit = i32::from(tolerance.block_mean) * band * 8;
            for chunk in sums.chunks(block) {
                for c in 0..C {
                    let total: i32 = chunk.iter().skip(c).step_by(C).map(|&v| i32::from(v)).sum();
                    if total.abs() * 16 > limit {
                        return Likeness::Far;
                    }
                }
            }
        }
    }
}

/// Copies columns `xs` of strip `strip` of `frame` into `held` (all of
/// the strip's rows when `xs` spans the frame).
fn hold(frame: &FrameRef<'_>, held: &mut [Vec<u8>; MAX_PLANES], xs: (usize, usize), strip: Strip) {
    // Only ever called with tiles of `frame`'s own grid, so a size change
    // reallocates before any tile is read back.
    for (p, plane) in frame.planes().iter().enumerate() {
        let ((bx0, bx1), (r0, r1)) = strip_span(frame, p, xs, strip);
        let stride = crate::format::row_bytes(frame.format(), frame.width(), p);
        let ((_, _), (h0, h1)) = strip_span(frame, p, (0, frame.width() as usize), strip);
        let held = &mut held[p];
        if held.len() != (h1 - h0) * stride {
            held.clear();
            held.resize((h1 - h0) * stride, 0);
        }
        for r in r0..r1 {
            let at = r * plane.linesize;
            let held_at = (r - h0) * stride;
            held[held_at + bx0..held_at + bx1].copy_from_slice(&plane.data[at + bx0..at + bx1]);
        }
    }
}

fn push_u16(out: &mut Vec<u8>, v: usize) {
    out.extend_from_slice(&(v as u16).to_le_bytes());
}

impl Encoder {
    /// How frames like `frame` are cut into tiles `tile_width` pixels wide
    /// (rounded to whole MCUs; one tile per strip when it is the frame's
    /// width or more), or None when they cannot go as tiles: formats with
    /// alpha, packed RGB and greyscale, widths that are not whole MCUs.
    pub fn tile_grid(frame: &FrameRef<'_>, tile_width: usize) -> Option<TileGrid> {
        let mcu = match frame.format() {
            PixelFormat::Nv12 | PixelFormat::I420 | PixelFormat::BgrxJfif => (16, 16),
            PixelFormat::I422 | PixelFormat::Yuy2 | PixelFormat::Uyvy | PixelFormat::Yvyu => {
                (16, 8)
            }
            PixelFormat::I444 => (8, 8),
            _ => return None,
        };
        let (width, height) = (frame.width() as usize, frame.height() as usize);
        let mut strips = Vec::new();
        strips::plan(width, height, mcu, parts_wanted(), &mut strips);
        let strip_rows = strips.first()?.rows.next_multiple_of(mcu.1);
        let tile_width = tile_width
            .max(1)
            .next_multiple_of(mcu.0)
            .min(width.next_multiple_of(mcu.0));
        TileGrid::new(width, height, mcu, strip_rows, tile_width)
    }

    /// Codes `frame` in tiles (see the [module](self) docs) and calls `emit`
    /// with each strip's part in order as soon as it and those above it are
    /// coded. Tiles beyond `tolerance` of what was last coded for them, due
    /// for a refresh, or that `resend` sets, are coded. `previous` must be
    /// the frame given to the last call; every tile is coded without it, on
    /// the first frame, after [`reset_tiles`](Self::reset_tiles) or a failed
    /// frame, when the quality, format, size or grid changed since the last
    /// frame in tiles, or when `legacy` is given. `legacy` then receives the
    /// whole frame as a standard JPEG, part by part, each also handed to
    /// `emit`. `changed` receives which tiles now hold a picture different
    /// from before (every tile when every tile is coded): a receiver that
    /// missed this frame lacks those.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_tiles(
        &mut self,
        frame: &FrameRef<'_>,
        quality: u8,
        tile_width: usize,
        previous: Option<&FrameRef<'_>>,
        tolerance: &Tolerance,
        resend: Option<&TileMask>,
        changed: &mut TileMask,
        mut legacy: Option<&mut Vec<u8>>,
        emit: &mut dyn FnMut(TileEmit<'_>),
    ) -> Result<TileCounts, Error> {
        // Until this frame is fully coded, the held copies may be part this
        // frame and part the last, and `previous` is not what the receivers
        // hold: a frame that fails, even before it starts, is never
        // compared with.
        let held = std::mem::take(&mut self.tiles.held);
        let grid = Encoder::tile_grid(frame, tile_width).ok_or(Error::UnsupportedCoding)?;
        let Encoder {
            lanes,
            scratch,
            tiles,
            pace,
            ..
        } = self;
        let source = source(frame, quality, scratch)?;
        let key = Key {
            quality,
            format: frame.format(),
            width: frame.width(),
            height: frame.height(),
            grid,
        };
        let previous = previous.filter(|p| {
            p.format() == frame.format()
                && p.width() == frame.width()
                && p.height() == frame.height()
        });
        let compare = held && tiles.key == Some(key) && previous.is_some();
        let previous = previous.filter(|_| compare);
        let all = !compare || legacy.is_some();
        tiles.key = Some(key);
        tiles.frame = tiles.frame.wrapping_add(1);
        let turn = tiles.frame;
        add_lanes(lanes, grid.strips)?;
        let lanes = &lanes[..grid.strips];
        let interval =
            (grid.strip_rows / source.mcu().1 * grid.width.div_ceil(source.mcu().0)) as u16;
        let work = |k: usize| {
            let mut lane = lock(&lanes[k]);
            let started = Instant::now();
            let job = StripJob {
                grid: &grid,
                k,
                quality,
                tolerance,
                resend,
                previous,
                all,
                turn,
            };
            let result = code_strip(&source, &mut lane, frame, &job);
            lane.took = started.elapsed();
            lane.result = result;
        };
        changed.fill(grid.tiles(), true);
        let mut failure = None;
        let mut bytes = 0;
        let mut counts = TileCounts::default();
        if let Some(out) = legacy.as_deref_mut() {
            out.clear();
        }
        // A still frame takes almost no bytes. Its time on the wire would
        // ask for the entire crew just to compare pixels. Start with one
        // helper after a quiet frame and bring in the rest on the first
        // frame with motion, as soon as more than 1/16 needs coding.
        let crew = crew();
        let limit = grid.tiles() / 16;
        let normal = pace.helpers();
        let mut quiet = !all && tiles.quiet && normal > 1;
        let wake = if quiet { 1 } else { normal };
        let mut ready = |k: usize| {
            if failure.is_some() {
                return;
            }
            let mut lane = lock(&lanes[k]);
            if let Err(e) = std::mem::replace(&mut lane.result, Ok(())) {
                failure = Some(e);
                return;
            }
            let lane = &mut *lane;
            let strip = lane.tile.counts;
            counts.tiles += strip.tiles;
            counts.coded += strip.coded;
            if quiet && counts.coded > limit {
                quiet = false;
                if let Some(crew) = &crew {
                    crew.wake_helpers(grid.strips - k, normal - 1);
                }
            }
            counts.close += strip.close;
            counts.refreshed += strip.refreshed;
            for (c, &bit) in lane.tile.changed.iter().enumerate() {
                changed.0[k * grid.cols + c] = bit;
            }
            if !lane.tile.header.is_empty() && tiles.header.is_empty() {
                tiles.header.extend_from_slice(&lane.tile.header);
            }
            let part = &mut tiles.part;
            part.clear();
            if k == 0 {
                // A new header for new settings comes from this frame's runs.
                if !lane.tile.header.is_empty() {
                    tiles.header.clear();
                    tiles.header.extend_from_slice(&lane.tile.header);
                }
                if tiles.header.is_empty() {
                    failure = Some(Error::Codec("no header for a frame in tiles".into()));
                    return;
                }
                part.push(1);
                push_u16(part, tiles.header.len());
                part.extend_from_slice(&tiles.header);
                push_u16(part, grid.strip_rows);
                push_u16(part, grid.tile_width);
            } else {
                part.push(0);
            }
            part.extend_from_slice(&lane.tile.body);
            bytes += part.len();
            let mut legacy_range = None;
            if let Some(out) = legacy.as_deref_mut() {
                let start = out.len();
                let jpeg = lane_jpeg(&lane.planar, &lane.output);
                if !strips::append_part(out, jpeg, k, grid.strips, interval, grid.height) {
                    failure = Some(Error::Codec("could not join JPEG strips".into()));
                    return;
                }
                legacy_range = Some(start..out.len());
            }
            emit(TileEmit {
                index: k as u16,
                last: k + 1 == grid.strips,
                tiles: &part[..],
                legacy: legacy_range.and_then(|r| legacy.as_deref().map(|out| &out[r])),
            });
        };
        match crew.as_ref() {
            Some(crew) if grid.strips > 1 => {
                crew.for_each_in_order_waking(grid.strips, wake, &work, &mut ready);
            }
            _ => (0..grid.strips).for_each(|k| {
                work(k);
                ready(k);
            }),
        }
        if let Some(e) = failure {
            return Err(e);
        }
        let took = lanes.iter().map(|lane| lock(lane).took).sum();
        pace.coded = Some((took, bytes));
        tiles.held = true;
        tiles.quiet = counts.coded <= limit;
        Ok(counts)
    }

    /// Forgets what was coded in tiles, and frees the held copies: the next
    /// frame in tiles codes every tile.
    pub fn reset_tiles(&mut self) {
        self.tiles.held = false;
        self.tiles.frame = 0;
        for lane in &self.lanes {
            let tile = &mut lock(lane).tile;
            if tile.held.iter().any(|plane| plane.capacity() > 0) {
                tile.held = Default::default();
            }
        }
    }
}

/// What to code of one strip of a frame in tiles.
struct StripJob<'a> {
    grid: &'a TileGrid,
    k: usize,
    quality: u8,
    tolerance: &'a Tolerance,
    resend: Option<&'a TileMask>,
    /// The frame last coded in tiles with this grid, to compare with.
    previous: Option<&'a FrameRef<'a>>,
    /// Code every tile, as one run whose JPEG is the strip's standard one.
    all: bool,
    /// The frame's number, for the refresh cycle.
    turn: u64,
}

/// Codes one strip of a frame in tiles into its lane: which tiles changed,
/// and the strip's part body; then holds what was coded.
fn code_strip(
    source: &Source<'_>,
    lane: &mut Lane,
    frame: &FrameRef<'_>,
    job: &StripJob<'_>,
) -> Result<(), Error> {
    let StripJob {
        grid,
        k,
        quality,
        tolerance,
        resend,
        previous,
        all,
        turn,
    } = *job;
    let strip = grid.strip(k);
    let Lane {
        compressor,
        output,
        planar,
        chroma,
        tile,
        ..
    } = lane;
    tile.changed.clear();
    tile.coded.clear();
    tile.close.clear();
    if previous.is_none() {
        tile.own.clear();
    }
    tile.own.resize(grid.cols, false);
    tile.counts = TileCounts {
        tiles: grid.cols,
        ..TileCounts::default()
    };
    // On still backgrounds compare contiguous rows once. When the strip
    // differs we usually find out in the first few bytes.
    let ys = (strip.y, strip.y + strip.rows);
    let unchanged = tolerance.max == 0
        && previous.is_some_and(|p| !region_differs(frame, p, (0, grid.width), ys));
    for c in 0..grid.cols {
        let (x, w) = grid.span(c, 1);
        let index = k * grid.cols + c;
        let likeness = match previous {
            // Exact: no tile is ever held, so the previous frame is what
            // every receiver holds.
            Some(previous) if tolerance.max == 0 => {
                if !unchanged && region_differs(frame, previous, (x, x + w), ys) {
                    Likeness::Far
                } else {
                    Likeness::Same
                }
            }
            Some(previous) => {
                let reference = if tile.own[c] {
                    Against::Held(&tile.held)
                } else {
                    Against::Frame(previous)
                };
                likeness(
                    frame,
                    reference,
                    (x, x + w),
                    strip,
                    tolerance,
                    &mut tile.sums,
                )
            }
            None => Likeness::Far,
        };
        let resent = resend.is_some_and(|r| r.get(index));
        let due = likeness == Likeness::Close && tolerance.refresh_due(index, turn);
        let coded = all || likeness == Likeness::Far || resent || due;
        tile.changed.push(coded && likeness != Likeness::Same);
        tile.coded.push(coded);
        tile.close.push(likeness == Likeness::Close && !coded);
        tile.counts.coded += usize::from(coded);
        tile.counts.close += usize::from(likeness == Likeness::Close && !coded);
        tile.counts.refreshed += usize::from(due && !resent && !all);
    }
    let body = &mut tile.body;
    body.clear();
    push_u16(body, grid.cols);
    let mask_at = body.len();
    body.resize(mask_at + grid.cols.div_ceil(8), 0);
    for (c, &coded) in tile.coded.iter().enumerate() {
        if coded {
            body[mask_at + c / 8] |= 1 << (c % 8);
        }
    }
    tile.header.clear();
    planar.bytes.clear();
    // Nothing to deinterleave on a fully reused NV12 strip. Keep the
    // reference bookkeeping below, including for tiles within tolerance.
    let yuv = if tile.counts.coded == 0 {
        None
    } else {
        source.strip_yuv(strip, chroma)
    };
    let mut c = 0;
    while c < grid.cols {
        if !tile.coded[c] {
            c += 1;
            continue;
        }
        let n = tile.coded[c..].iter().take_while(|&&b| b).count();
        let span = grid.span(c, n);
        source.compress_region(
            compressor,
            output,
            planar,
            yuv.as_ref(),
            span,
            strip,
            quality,
        )?;
        let jpeg = lane_jpeg(planar, output);
        let (header, entropy) = strips::scan(jpeg)
            .ok_or_else(|| Error::Codec("tile is not a single-scan JPEG".into()))?;
        if tile.header.is_empty() {
            tile.header.extend_from_slice(&jpeg[..header.sos.1]);
            let at = header.height_at;
            tile.header[at..at + 2].copy_from_slice(&(grid.height as u16).to_be_bytes());
            tile.header[at + 2..at + 4].copy_from_slice(&(grid.width as u16).to_be_bytes());
        }
        body.extend_from_slice(&(entropy.len() as u32).to_le_bytes());
        body.extend_from_slice(&jpeg[entropy]);
        c += n;
    }
    // What the receiver now holds of each tile: of this frame (the next
    // one's previous) when it was coded or is bit-identical; of the held
    // copy when skipped within the tolerance, taken from the previous frame
    // the first time.
    for c in 0..grid.cols {
        if tile.coded[c] {
            tile.own[c] = false;
        } else if tile.close[c]
            && !tile.own[c]
            && let Some(previous) = previous
        {
            let (x, w) = grid.span(c, 1);
            hold(previous, &mut tile.held, (x, x + w), strip);
            tile.own[c] = true;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- decoding

/// Called once when a frame in tiles is done: with its frame buffer (None
/// when it had none) and the time its decoding took after its last part,
/// or why it cannot be shown.
pub type TileDone = Box<dyn FnOnce(Option<OwnedFrame>, Result<Duration, Error>) + Send>;

/// A parsed part.
struct TilePart<'a> {
    header: Option<(&'a [u8], usize, usize)>,
    coded: Vec<bool>,
    /// Each run: first tile, tile count, entropy range in the part.
    runs: Vec<(usize, usize, std::ops::Range<usize>)>,
}

fn read_u16(b: &[u8], at: &mut usize) -> Option<usize> {
    let v = u16::from_le_bytes([*b.get(*at)?, *b.get(*at + 1)?]);
    *at += 2;
    Some(usize::from(v))
}

fn parse(part: &[u8]) -> Option<TilePart<'_>> {
    let mut at = 1;
    let header = if *part.first()? & 1 != 0 {
        let n = read_u16(part, &mut at)?;
        let bytes = part.get(at..at + n)?;
        at += n;
        let rows = read_u16(part, &mut at)?;
        let tile = read_u16(part, &mut at)?;
        Some((bytes, rows, tile))
    } else {
        None
    };
    let count = read_u16(part, &mut at)?;
    if count == 0 || count > MAX_COLS {
        return None;
    }
    let mask = part.get(at..at + count.div_ceil(8))?;
    at += mask.len();
    let coded: Vec<bool> = (0..count)
        .map(|c| mask[c / 8] & (1 << (c % 8)) != 0)
        .collect();
    let mut runs = Vec::new();
    let mut c = 0;
    while c < count {
        if !coded[c] {
            c += 1;
            continue;
        }
        let n = coded[c..].iter().take_while(|&&b| b).count();
        let len = u32::from_le_bytes(part.get(at..at + 4)?.try_into().ok()?) as usize;
        at += 4;
        let end = at.checked_add(len)?;
        part.get(at..end)?;
        runs.push((c, n, at..end));
        at = end;
        c += n;
    }
    (at == part.len()).then_some(TilePart {
        header,
        coded,
        runs,
    })
}

/// Whether a part of a frame in tiles codes every tile of its strip. A
/// frame whose parts all do decodes without a reference: a session that
/// starts from it needs nothing before it.
pub fn codes_every_tile(part: &[u8]) -> bool {
    parse(part).is_some_and(|p| p.coded.iter().all(|&c| c))
}

/// `(tiles, coded)` for a part of a frame in tiles, without allocating.
/// Returns `None` if the header or tile bitmap is truncated or out of range.
pub fn tile_part_counts(part: &[u8]) -> Option<(usize, usize)> {
    let mut at = 1;
    if *part.first()? & 1 != 0 {
        let n = read_u16(part, &mut at)?;
        part.get(at..at + n)?;
        at += n;
        read_u16(part, &mut at)?;
        read_u16(part, &mut at)?;
    }
    let count = read_u16(part, &mut at)?;
    if count == 0 || count > MAX_COLS {
        return None;
    }
    let mask = part.get(at..at + count.div_ceil(8))?;
    let full_bytes = count / 8;
    let rem_bits = count % 8;
    let mut coded: usize = mask[..full_bytes]
        .iter()
        .map(|b| b.count_ones() as usize)
        .sum();
    if rem_bits > 0 {
        coded += (mask[full_bytes] & ((1u8 << rem_bits) - 1)).count_ones() as usize;
    }
    Some((count, coded))
}

/// A frame header from part 0, ready to be cut down to a run's size.
#[derive(Debug, Clone)]
struct RunHeader {
    bytes: Vec<u8>,
    sof: (usize, usize),
    height_at: usize,
    sos: (usize, usize),
    /// `bytes` with the frame size zeroed: the tables, for comparison.
    tables: Vec<u8>,
}

impl RunHeader {
    fn new(bytes: &[u8]) -> Option<RunHeader> {
        let h = strips::header(bytes)?;
        if h.restart_at.is_some() || h.sos.1 != bytes.len() {
            return None;
        }
        let mut tables = bytes.to_vec();
        tables[h.height_at..h.height_at + 4].fill(0);
        Some(RunHeader {
            bytes: bytes.to_vec(),
            sof: h.sof,
            height_at: h.height_at,
            sos: h.sos,
            tables,
        })
    }

    /// Writes the header (`full`) or just SOI, SOF and SOS for a
    /// `width`×`height` run into `out`.
    fn write(&self, full: bool, (width, height): (usize, usize), out: &mut Vec<u8>) {
        out.clear();
        let sof_at = if full {
            out.extend_from_slice(&self.bytes);
            self.height_at
        } else {
            out.extend_from_slice(&[0xFF, 0xD8]);
            out.extend_from_slice(&self.bytes[self.sof.0..self.sof.1]);
            out.extend_from_slice(&self.bytes[self.sos.0..self.sos.1]);
            2 + self.height_at - self.sof.0
        };
        out[sof_at..sof_at + 2].copy_from_slice(&(height as u16).to_be_bytes());
        out[sof_at + 2..sof_at + 4].copy_from_slice(&(width as u16).to_be_bytes());
    }
}

/// What a reference picture is for: a change starts a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RefKey {
    grid: TileGrid,
    format: PixelFormat,
}

/// One strip of the reference.
struct RefStrip {
    /// The last frame applied to this strip.
    turn: u64,
    /// Whether each tile holds what the sender last coded for it.
    valid: Vec<bool>,
    /// Table generation each tile was coded with.
    tables: Vec<u64>,
    target: Target<'static>,
}

/// A connection's reference picture.
struct Reference {
    key: RefKey,
    subsamp: Subsamp,
    strips: Vec<(Mutex<RefStrip>, Condvar)>,
    /// Owns the pixels the strips' targets point into. Never touched
    /// otherwise, and dropped only after them (fields drop in order).
    _pixels: OwnedFrame,
}

impl Reference {
    fn new(key: RefKey, header: &turbojpeg::DecompressHeader) -> Result<Reference, Error> {
        let mut pixels = OwnedFrame::new();
        let (shape, buffer) = prepare(header, &mut pixels)?;
        let Shape::Planes { subsamp, .. } = shape else {
            return Err(Error::UnsupportedColorspace);
        };
        // SAFETY: the buffer lives in `_pixels` and never moves or grows
        // while this reference exists; each target covers its own strip's
        // rows and is used only under its strip's lock.
        let buffer: &'static mut [u8] = unsafe { &mut *std::ptr::from_mut(buffer) };
        let strips: Vec<Strip> = (0..key.grid.strips).map(|k| key.grid.strip(k)).collect();
        let strips = targets(&shape, buffer, &strips)
            .into_iter()
            .map(|target| {
                let strip = RefStrip {
                    turn: 0,
                    valid: vec![false; key.grid.cols],
                    tables: vec![0; key.grid.cols],
                    target,
                };
                (Mutex::new(strip), Condvar::new())
            })
            .collect();
        Ok(Reference {
            key,
            subsamp,
            strips,
            _pixels: pixels,
        })
    }
}

/// Starts frames in tiles (see the [module](self) docs). Keep one per
/// receiving connection: it holds the connection's reference picture.
pub struct TileDecoder {
    decompressor: Decompressor,
    reference: Option<Arc<Reference>>,
    /// The last frame started on `reference`.
    seq: u64,
    tables: Vec<u8>,
    generation: u64,
    recycle: Option<Recycler>,
}

type Recycler = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

impl fmt::Debug for TileDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TileDecoder").finish_non_exhaustive()
    }
}

impl TileDecoder {
    pub fn new() -> Result<TileDecoder, Error> {
        Ok(TileDecoder {
            decompressor: Decompressor::new()?,
            reference: None,
            seq: 0,
            tables: Vec::new(),
            generation: 0,
            recycle: None,
        })
    }

    /// Like [`new`](Self::new), returning finished part buffers to `recycle`.
    pub fn with_recycler(
        recycle: impl Fn(Vec<u8>) + Send + Sync + 'static,
    ) -> Result<TileDecoder, Error> {
        Ok(TileDecoder {
            recycle: Some(Arc::new(recycle)),
            ..TileDecoder::new()?
        })
    }

    /// Forgets the reference: the next frame must code every tile.
    pub fn reset(&mut self) {
        self.reference = None;
    }

    fn recycle_buf(&self, buf: Vec<u8>) {
        if let Some(recycle) = &self.recycle {
            recycle(buf);
        }
    }

    /// Starts a frame from its first part and applies its first strip at
    /// once on the decode threads. With `frame`, the picture is also
    /// written there for showing; without, only the reference is updated.
    /// `done` is called exactly once; when the part is refused it is called
    /// here, the reference is forgotten (as by [`reset`](Self::reset)) and
    /// this returns None.
    pub fn start(
        &mut self,
        part: Vec<u8>,
        last: bool,
        mut frame: Option<OwnedFrame>,
        done: impl FnOnce(Option<OwnedFrame>, Result<Duration, Error>) + Send + 'static,
    ) -> Option<TileFrame> {
        let mut targets_out = Vec::new();
        let checked = self.begin(&part).and_then(|(run_header, header, grid)| {
            if let Some(out) = frame.as_mut() {
                let (shape, pixels) = prepare(&header, out)?;
                // SAFETY: as in `PartDecoder::start`: the pixels stay put in
                // `inner.frame` until every target is gone, and targets cover
                // disjoint rows.
                let pixels: &'static mut [u8] = unsafe { &mut *std::ptr::from_mut(pixels) };
                let strips: Vec<Strip> = (0..grid.strips).map(|k| grid.strip(k)).collect();
                targets_out = targets(&shape, pixels, &strips);
            }
            Ok((run_header, grid))
        });
        let (run_header, grid) = match checked {
            Ok(checked) => checked,
            Err(e) => {
                // The frame's tiles are unknown now: frames that skip them
                // must not show the reference's older pixels.
                self.reset();
                self.recycle_buf(part);
                done(frame, Err(e));
                return None;
            }
        };
        let reference = self.reference.clone().expect("set by begin");
        self.seq += 1;
        let has_frame = frame.is_some();
        let inner = Arc::new(TileInner {
            reference,
            seq: self.seq,
            generation: self.generation,
            header: run_header,
            frame: Mutex::new(frame),
            has_frame,
            remaining: AtomicUsize::new(grid.strips),
            cancelled: AtomicBool::new(false),
            stale: AtomicBool::new(false),
            recycle: self.recycle.clone(),
            state: Mutex::new(TileState {
                done: Some(Box::new(done)),
                error: None,
                last_added: None,
            }),
        });
        let mut parted = TileFrame {
            inner,
            targets: if has_frame {
                targets_out.into_iter().map(Some).collect()
            } else {
                (0..grid.strips).map(|_| None).collect()
            },
            next: 0,
        };
        parted.submit(0, last, part).ok()?;
        Some(parted)
    }

    /// Checks a first part and readies the reference for its frame.
    fn begin(
        &mut self,
        part: &[u8],
    ) -> Result<(RunHeader, turbojpeg::DecompressHeader, TileGrid), Error> {
        let (header_bytes, strip_rows, tile_width) =
            parse(part).and_then(|p| p.header).ok_or(Error::BadPart)?;
        let run_header = RunHeader::new(header_bytes).ok_or(Error::BadPart)?;
        let header = match self.decompressor.read_header(header_bytes) {
            Ok(header) => header,
            Err(e) => {
                if let Ok(fresh) = Decompressor::new() {
                    self.decompressor = fresh;
                }
                return Err(e.into());
            }
        };
        let (mcu, format) = match header.subsamp {
            Subsamp::Sub2x2 => ((16, 16), PixelFormat::I420),
            Subsamp::Sub2x1 => ((16, 8), PixelFormat::I422),
            Subsamp::None => ((8, 8), PixelFormat::I444),
            _ => return Err(Error::UnsupportedSubsampling),
        };
        if header.colorspace != Colorspace::YCbCr {
            return Err(Error::UnsupportedColorspace);
        }
        let grid = TileGrid::new(header.width, header.height, mcu, strip_rows, tile_width)
            .ok_or(Error::BadPart)?;
        let key = RefKey { grid, format };
        if self.reference.as_ref().is_none_or(|r| r.key != key) {
            self.reference = Some(Arc::new(Reference::new(key, &header)?));
            self.seq = 0;
        }
        if self.tables != run_header.tables {
            self.tables.clone_from(&run_header.tables);
            self.generation += 1;
        }
        Ok((run_header, header, grid))
    }
}

/// A frame in tiles applying as its parts arrive. Dropping it before its
/// last part was added gives it up ([`Error::Abandoned`]); the tiles its
/// missing strips would have coded become unknown.
pub struct TileFrame {
    inner: Arc<TileInner>,
    targets: Vec<Option<Target<'static>>>,
    next: usize,
}

impl fmt::Debug for TileFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TileFrame")
            .field("next", &self.next)
            .finish_non_exhaustive()
    }
}

impl TileFrame {
    /// Adds the next part. A part out of order or malformed gives the
    /// frame up and returns [`Error::BadPart`].
    pub fn add(&mut self, index: u16, last: bool, part: Vec<u8>) -> Result<(), Error> {
        if usize::from(index) != self.next || self.next == 0 {
            self.recycle(part);
            self.give_up();
            return Err(Error::BadPart);
        }
        self.submit(self.next, last, part)
    }

    pub fn is_complete(&self) -> bool {
        self.next == self.inner.reference.key.grid.strips
    }

    /// Stops the frame from being shown. Its strips still update the
    /// reference.
    pub fn canceller(&self) -> TileCanceller {
        TileCanceller(self.inner.clone())
    }

    fn recycle(&self, part: Vec<u8>) {
        if let Some(recycle) = &self.inner.recycle {
            recycle(part);
        }
    }

    fn submit(&mut self, k: usize, last: bool, part: Vec<u8>) -> Result<(), Error> {
        let strips = self.inner.reference.key.grid.strips;
        let cols = self.inner.reference.key.grid.cols;
        let parsed = parse(&part).filter(|p| {
            p.coded.len() == cols && (k == 0) == p.header.is_some() && last == (k + 1 == strips)
        });
        let Some(parsed) = parsed else {
            if k == 0 {
                // Refused at its first part: no caller holds the frame to
                // count it given up, so it ends as the error it is.
                lock(&self.inner.state).error.get_or_insert(Error::BadPart);
            }
            self.recycle(part);
            self.give_up();
            return Err(Error::BadPart);
        };
        let coded = parsed.coded;
        let runs = parsed.runs;
        self.next = k + 1;
        if last {
            lock(&self.inner.state).last_added = Some(Instant::now());
        }
        let target = self.targets.get_mut(k).and_then(Option::take);
        DecodeThreads::submit_job(Job::Tile(TileTask {
            frame: self.inner.clone(),
            k,
            work: Some(TileWork { part, coded, runs }),
            target,
        }));
        Ok(())
    }

    /// Gives up the strips whose parts were not added: they still take
    /// their turn on the reference, marking its tiles there unknown.
    fn give_up(&mut self) {
        self.inner.cancelled.store(true, Ordering::Relaxed);
        self.inner.stale.store(true, Ordering::Relaxed);
        let strips = self.inner.reference.key.grid.strips;
        for k in self.next..strips {
            let target = self.targets.get_mut(k).and_then(Option::take);
            DecodeThreads::submit_job(Job::Tile(TileTask {
                frame: self.inner.clone(),
                k,
                work: None,
                target,
            }));
        }
        self.next = strips;
    }
}

impl Drop for TileFrame {
    fn drop(&mut self) {
        if !self.is_complete() {
            self.give_up();
        }
    }
}

/// Stops a [`TileFrame`] from being shown, e.g. because it is late.
#[derive(Clone)]
pub struct TileCanceller(Arc<TileInner>);

impl fmt::Debug for TileCanceller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TileCanceller").finish_non_exhaustive()
    }
}

impl TileCanceller {
    /// False when the frame was already done.
    pub fn cancel(&self) -> bool {
        let state = lock(&self.0.state);
        if state.done.is_none() {
            return false;
        }
        self.0.cancelled.store(true, Ordering::Relaxed);
        true
    }
}

struct TileState {
    done: Option<TileDone>,
    error: Option<Error>,
    last_added: Option<Instant>,
}

struct TileInner {
    reference: Arc<Reference>,
    seq: u64,
    generation: u64,
    header: RunHeader,
    frame: Mutex<Option<OwnedFrame>>,
    has_frame: bool,
    remaining: AtomicUsize,
    /// Not to be shown (given up or late); strips still apply.
    cancelled: AtomicBool,
    /// Some tile it shows is unknown, or a strip never arrived.
    stale: AtomicBool,
    recycle: Option<Recycler>,
    state: Mutex<TileState>,
}

impl TileInner {
    fn finished(&self) {
        if self.remaining.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let (done, result) = {
            let mut state = lock(&self.state);
            let Some(done) = state.done.take() else {
                return;
            };
            let result = match state.error.take() {
                Some(e) => Err(e),
                None if self.cancelled.load(Ordering::Relaxed) => Err(Error::Abandoned),
                None if self.stale.load(Ordering::Relaxed) => Err(Error::Stale),
                None if !self.has_frame => Err(Error::Abandoned),
                None => Ok(state.last_added.map_or(Duration::ZERO, |at| at.elapsed())),
            };
            (done, result)
        };
        let frame = lock(&self.frame).take();
        done(frame, result);
    }
}

struct TileWork {
    part: Vec<u8>,
    coded: Vec<bool>,
    runs: Vec<(usize, usize, std::ops::Range<usize>)>,
}

/// One strip of a frame in tiles: applied to the reference in turn.
pub(super) struct TileTask {
    frame: Arc<TileInner>,
    k: usize,
    /// None: the strip never arrived.
    work: Option<TileWork>,
    target: Option<Target<'static>>,
}

impl TileTask {
    pub(super) fn reused(&self) -> bool {
        self.work.as_ref().is_some_and(|w| w.runs.is_empty())
    }

    pub(super) fn run(self, lane: &mut Option<DecodeLane>) {
        let TileTask {
            frame,
            k,
            work,
            target,
        } = self;
        let reference = &frame.reference;
        let (mutex, turn) = &reference.strips[k];
        let mut strip = lock(mutex);
        let deadline = Instant::now() + TURN_TIMEOUT;
        while strip.turn + 1 < frame.seq {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // The frame before never came: nothing is known here.
                strip.valid.fill(false);
                frame.stale.store(true, Ordering::Relaxed);
                break;
            }
            strip = turn
                .wait_timeout(strip, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            apply(&frame, k, reference.subsamp, &mut strip, work, lane)
        }))
        .unwrap_or_else(|_| {
            *lane = DecodeLane::new().ok();
            Err(Error::Codec("tile decoder panicked".into()))
        });
        match result {
            Ok(true) => {
                if let Some(mut target) = target
                    && !frame.cancelled.load(Ordering::Relaxed)
                    && !frame.stale.load(Ordering::Relaxed)
                {
                    copy_strip(&strip.target, &mut target);
                }
            }
            Ok(false) => frame.stale.store(true, Ordering::Relaxed),
            Err(e) => {
                // Runs after the one that failed were never decoded, and a
                // failed run may be half written: nothing in the strip is
                // known until the sender codes it again.
                strip.valid.fill(false);
                lock(&frame.state).error.get_or_insert(e);
                frame.stale.store(true, Ordering::Relaxed);
            }
        }
        strip.turn = strip.turn.max(frame.seq);
        drop(strip);
        turn.notify_all();
        frame.finished();
    }
}

/// Applies one strip's work to its reference strip. Ok(false) when the
/// strip cannot be shown: it skips a tile the reference does not know.
fn apply(
    frame: &TileInner,
    k: usize,
    subsamp: Subsamp,
    strip: &mut RefStrip,
    work: Option<TileWork>,
    lane: &mut Option<DecodeLane>,
) -> Result<bool, Error> {
    let Some(TileWork { part, coded, runs }) = work else {
        strip.valid.fill(false);
        return Ok(false);
    };
    let grid = frame.reference.key.grid;
    let recycle = |part| {
        if let Some(recycle) = &frame.recycle {
            recycle(part);
        }
    };
    let mut result = Ok(());
    for (c, n, range) in &runs {
        let Some(lane) = lane.as_mut() else {
            result = Err(Error::Codec("no decoder".into()));
            break;
        };
        let span = grid.span(*c, *n);
        let rows = grid.strip(k).rows;
        if let Err(e) = decode_run(
            lane,
            frame,
            subsamp,
            &mut strip.target,
            span,
            rows,
            &part[range.clone()],
        ) {
            result = Err(e);
            break;
        }
        for t in *c..c + n {
            strip.valid[t] = true;
            strip.tables[t] = frame.generation;
        }
    }
    recycle(part);
    if result.is_err() {
        // A failed decode can leave a handle mid-header.
        *lane = DecodeLane::new().ok();
        return result.map(|()| false);
    }
    Ok(coded
        .iter()
        .enumerate()
        .all(|(t, &c)| c || (strip.valid[t] && strip.tables[t] == frame.generation)))
}

/// Decodes one run's entropy-coded data into columns `x..x + w` of a
/// reference strip.
fn decode_run(
    lane: &mut DecodeLane,
    frame: &TileInner,
    subsamp: Subsamp,
    target: &mut Target<'static>,
    (x, w): (usize, usize),
    strip_rows: usize,
    entropy: &[u8],
) -> Result<(), Error> {
    let Target::Planes {
        runs,
        count,
        strides,
        rows,
    } = target
    else {
        return Err(Error::UnsupportedColorspace);
    };
    let down = subsamp.width();
    let mut pointers = [std::ptr::null_mut::<u8>(); 3];
    for p in 0..*count {
        let (offset, width) = if p == 0 { (x, w) } else { (x / down, w / down) };
        // Every row the decoder writes must lie in this strip's run.
        let need = (rows[p] - 1) * strides[p] + offset + width;
        if runs[p].len() < need || offset + width > strides[p] {
            return Err(Error::Codec("tile outside its strip".into()));
        }
        pointers[p] = runs[p][offset..].as_mut_ptr();
    }
    let header = &frame.header;
    let write = |full: bool, out: &mut Vec<u8>| header.write(full, (w, strip_rows), out);
    // SAFETY: each pointer starts `offset` bytes into its plane's run, which
    // holds `rows[p]` rows `strides[p]` apart with room for the tile's
    // `width` bytes after `offset` on each (checked above). The run's width
    // is whole MCUs, so whole blocks are exactly `width` bytes.
    let outcome = unsafe {
        lane.planar.decode_into(
            &header.tables,
            &write,
            entropy,
            *count,
            pointers,
            *strides,
            *rows,
        )
    };
    match outcome {
        planar::DecodeOutcome::Ok => Ok(()),
        planar::DecodeOutcome::Err(e) => Err(e),
        planar::DecodeOutcome::Fallback => Err(Error::UnsupportedSubsampling),
    }
}

/// Copies a reference strip's rows into the same strip of a frame laid out
/// alike.
fn copy_strip(from: &Target<'static>, to: &mut Target<'static>) {
    if let (Target::Planes { runs: a, count, .. }, Target::Planes { runs: b, .. }) = (from, to) {
        for p in 0..*count {
            let n = a[p].len().min(b[p].len());
            b[p][..n].copy_from_slice(&a[p][..n]);
        }
    }
}

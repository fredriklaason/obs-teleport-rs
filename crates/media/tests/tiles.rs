//! Frames in tiles: `Encoder::encode_tiles` codes only the tiles that
//! changed, `TileDecoder` keeps a reference and shows whole pictures.

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::{decoded_samples, painted};
use media::jpeg::{
    Decoder, Encoder, Error, TileCounts, TileDecoder, TileFrame, TileMask, Tolerance,
};
use media::{OwnedFrame, PixelFormat};

const QUALITY: u8 = 90;
const WAIT: Duration = Duration::from_secs(10);
const TILE: usize = 64;

/// Frame `t` of a scene: a gradient with a small square that moves right
/// and a clock-like patch that changes every frame.
fn scene(format: PixelFormat, width: u32, height: u32, t: usize) -> common::Source {
    painted(format, width, height, &move |x, y| {
        let (sx, sy) = (40 + 24 * t, 70);
        if (sx..sx + 20).contains(&x) && (sy..sy + 20).contains(&y) {
            return [250, 30, 30];
        }
        if x >= width as usize - 32 && y < 16 {
            return [(t * 37) as u8, 200, 100];
        }
        let v = ((x * 3 + y * 2) % 256) as u8;
        [v, 255 - v, (x % 128) as u8]
    })
}

/// A part as emitted: (index, last, bytes).
type OwnedPart = (u16, bool, Vec<u8>);

struct Coded {
    tiles: Vec<OwnedPart>,
    legacy: Vec<u8>,
    changed: TileMask,
    counts: TileCounts,
}

/// An encoder and the frame it last coded in tiles, which the next frame
/// is compared with (as the sender keeps it).
struct Tiled {
    encoder: Encoder,
    last: Option<common::Source>,
}

impl Tiled {
    fn new() -> Tiled {
        Tiled {
            encoder: Encoder::new().unwrap(),
            last: None,
        }
    }
}

fn copy(source: &common::Source) -> common::Source {
    common::Source {
        format: source.format,
        width: source.width,
        height: source.height,
        planes: source.planes.clone(),
        linesizes: source.linesizes.clone(),
    }
}

fn code(
    encoder: &mut Tiled,
    frame: &common::Source,
    resend: Option<&TileMask>,
    legacy: bool,
) -> Coded {
    code_within(encoder, frame, &Tolerance::EXACT, resend, legacy)
}

fn code_within(
    encoder: &mut Tiled,
    frame: &common::Source,
    tolerance: &Tolerance,
    resend: Option<&TileMask>,
    legacy: bool,
) -> Coded {
    code_at(encoder, frame, QUALITY, tolerance, resend, legacy)
}

fn code_at(
    encoder: &mut Tiled,
    frame: &common::Source,
    quality: u8,
    tolerance: &Tolerance,
    resend: Option<&TileMask>,
    legacy: bool,
) -> Coded {
    let mut tiles = Vec::new();
    let mut whole = Vec::new();
    let mut changed = TileMask::new();
    let previous = encoder.last.as_ref().map(common::Source::frame);
    let counts = encoder
        .encoder
        .encode_tiles(
            &frame.frame(),
            quality,
            TILE,
            previous.as_ref(),
            tolerance,
            resend,
            &mut changed,
            legacy.then_some(&mut whole),
            &mut |t| tiles.push((t.index, t.last, t.tiles.to_vec())),
        )
        .unwrap();
    encoder.last = Some(copy(frame));
    Coded {
        tiles,
        legacy: whole,
        changed,
        counts,
    }
}

type Outcome = (Option<OwnedFrame>, Result<Duration, Error>);

/// Feeds every part; returns the frame (kept alive until done) and its outcome.
fn feed(
    decoder: &mut TileDecoder,
    parts: &[OwnedPart],
    buffer: Option<OwnedFrame>,
) -> (Option<TileFrame>, mpsc::Receiver<Outcome>) {
    let (tx, rx) = mpsc::channel();
    let first = &parts[0];
    let mut frame = decoder.start(first.2.clone(), first.1, buffer, move |f, r| {
        tx.send((f, r)).unwrap();
    });
    if let Some(frame) = frame.as_mut() {
        for p in &parts[1..] {
            frame.add(p.0, p.1, p.2.clone()).unwrap();
        }
    }
    (frame, rx)
}

fn show(decoder: &mut TileDecoder, parts: &[OwnedPart]) -> Result<Vec<u8>, Error> {
    let (_frame, rx) = feed(decoder, parts, Some(OwnedFrame::new()));
    let (frame, result) = rx.recv_timeout(WAIT).unwrap();
    result.map(|_| decoded_samples(&frame.unwrap()))
}

/// The pixels of `source` sent whole the ordinary way.
fn whole(source: &common::Source) -> Vec<u8> {
    let mut jpeg = Vec::new();
    Encoder::new()
        .unwrap()
        .encode(&source.frame(), QUALITY, &mut jpeg)
        .unwrap();
    let mut out = OwnedFrame::new();
    Decoder::new().unwrap().decode(&jpeg, &mut out).unwrap();
    decoded_samples(&out)
}

/// A frame that codes some tiles but not all: the case tiles exist for.
fn assert_partial(coded: &Coded, format: PixelFormat) {
    let count = coded.changed.count();
    assert!(
        count > 0 && count < coded.changed.len(),
        "{format:?}: {count} of {} tiles changed",
        coded.changed.len()
    );
}

const FORMATS: [PixelFormat; 7] = [
    PixelFormat::Nv12,
    PixelFormat::I420,
    PixelFormat::I422,
    PixelFormat::I444,
    PixelFormat::Yuy2,
    PixelFormat::Uyvy,
    PixelFormat::BgrxJfif,
];

#[test]
fn a_still_strip_ignores_padding_but_sees_the_last_chroma_byte_when_motion_resumes() {
    let mut encoder = Tiled::new();
    let mut decoder = TileDecoder::new().unwrap();
    // Both the last strip and the last tile are short. Neither input
    // allocates any padding after the final row.
    let frame = |padding| common::gradient(PixelFormat::Nv12, 336, 241, padding);
    let mut source = frame(0);
    let reference = whole(&source);
    for (i, still) in [&source, &frame(13), &frame(17), &source, &source]
        .into_iter()
        .enumerate()
    {
        let coded = code(&mut encoder, still, None, false);
        assert_eq!(
            coded.counts.coded,
            if i == 0 { coded.counts.tiles } else { 0 }
        );
        assert!(show(&mut decoder, &coded.tiles).unwrap() == reference);
    }

    *source.planes[1].last_mut().unwrap() ^= 255;
    let coded = code(&mut encoder, &source, None, false);
    assert_eq!(coded.counts.coded, 1);
    assert!(coded.changed.get(coded.counts.tiles - 1));
    let changed = show(&mut decoder, &coded.tiles).unwrap();
    assert!(changed != reference && changed == whole(&source));

    for y in &mut source.planes[0] {
        *y = 255 - *y;
    }
    let coded = code(&mut encoder, &source, None, false);
    assert_eq!(coded.counts.coded, coded.counts.tiles);
    assert!(show(&mut decoder, &coded.tiles).unwrap() == whole(&source));
}

#[test]
fn tiles_show_exactly_the_pixels_of_whole_frames_and_send_far_less() {
    for format in FORMATS {
        for (width, height) in [(640, 360), (320, 241)] {
            let mut encoder = Tiled::new();
            let mut decoder = TileDecoder::new().unwrap();
            for t in 0..6 {
                let source = scene(format, width, height, t);
                let coded = code(&mut encoder, &source, None, false);
                let shown = show(&mut decoder, &coded.tiles).unwrap();
                assert!(
                    shown == whole(&source),
                    "{format:?} {width}x{height} frame {t}"
                );
                let bytes: usize = coded.tiles.iter().map(|p| p.2.len()).sum();
                if t == 0 {
                    assert_eq!(coded.changed.count(), coded.changed.len());
                } else {
                    assert_partial(&coded, format);
                    let share = coded.changed.count() as f64 / coded.changed.len() as f64;
                    assert!(
                        share < 0.5,
                        "{format:?} frame {t}: {share} of tiles changed"
                    );
                    assert!(bytes < 40_000, "{format:?} frame {t}: {bytes} bytes");
                }
            }
        }
    }
}

#[test]
fn a_static_frame_sends_headers_only() {
    let mut encoder = Tiled::new();
    let mut decoder = TileDecoder::new().unwrap();
    let source = scene(PixelFormat::Nv12, 640, 360, 0);
    let first = code(&mut encoder, &source, None, false);
    show(&mut decoder, &first.tiles).unwrap();
    let again = code(&mut encoder, &source, None, false);
    assert_eq!(again.changed.count(), 0);
    let bytes: usize = again.tiles.iter().map(|p| p.2.len()).sum();
    let header = again.tiles[0].2.len();
    assert!(bytes - header < 8 * again.tiles.len(), "{bytes} bytes");
    assert_eq!(show(&mut decoder, &again.tiles).unwrap(), whole(&source));
}

#[test]
fn queued_still_strips_finish_across_receivers_and_motion_resumes() {
    let mut encoder = Tiled::new();
    let mut decoders = std::array::from_fn::<_, 3, _>(|_| TileDecoder::new().unwrap());
    let source = scene(PixelFormat::Nv12, 640, 360, 0);
    let next = scene(PixelFormat::Nv12, 640, 360, 1);
    let first = code(&mut encoder, &source, None, false);
    let still = code(&mut encoder, &source, None, false);
    let moving = code(&mut encoder, &next, None, false);
    assert_eq!(still.changed.count(), 0);
    assert!(moving.changed.count() > 0);
    let picture = whole(&source);
    let changed = whole(&next);
    let mut pending = Vec::new();
    for frame in [&first, &still, &still, &still, &moving] {
        for decoder in &mut decoders {
            let (_, rx) = feed(decoder, &frame.tiles, Some(OwnedFrame::new()));
            pending.push(rx);
        }
    }
    for (i, rx) in pending.into_iter().enumerate() {
        let (output, result) = rx.recv_timeout(WAIT).unwrap();
        result.unwrap();
        let want = if i < 4 * decoders.len() {
            &picture
        } else {
            &changed
        };
        assert_eq!(&decoded_samples(&output.unwrap()), want);
    }
}

#[test]
fn with_legacy_receivers_every_tile_is_coded_and_the_parts_match_encode_parts() {
    for format in FORMATS {
        let source = scene(format, 640, 360, 3);
        let previous = scene(format, 640, 360, 2);
        let mut expected = Vec::new();
        Encoder::new()
            .unwrap()
            .encode_parts(&source.frame(), QUALITY, &mut expected, &mut |_| {})
            .unwrap();
        let mut encoder = Tiled::new();
        code(&mut encoder, &previous, None, false);
        let coded = code(&mut encoder, &source, None, true);
        assert!(coded.legacy == expected, "{format:?}");
        let mut decoder = TileDecoder::new().unwrap();
        assert!(show(&mut decoder, &coded.tiles).unwrap() == whole(&source));
        // Changed still reports only what changed.
        assert!(coded.changed.count() < coded.changed.len());
    }
}

#[test]
fn a_frame_not_shown_still_updates_the_reference() {
    let format = PixelFormat::Nv12;
    let mut encoder = Tiled::new();
    let mut decoder = TileDecoder::new().unwrap();
    let frames: Vec<_> = (0..3).map(|t| scene(format, 640, 360, t)).collect();
    show(
        &mut decoder,
        &code(&mut encoder, &frames[0], None, false).tiles,
    )
    .unwrap();
    let skipped = code(&mut encoder, &frames[1], None, false);
    assert_partial(&skipped, format);
    let (_frame, rx) = feed(&mut decoder, &skipped.tiles, None);
    let (buffer, result) = rx.recv_timeout(WAIT).unwrap();
    assert!(buffer.is_none() && result == Err(Error::Abandoned));
    let next = code(&mut encoder, &frames[2], None, false);
    assert_partial(&next, format);
    assert_eq!(show(&mut decoder, &next.tiles).unwrap(), whole(&frames[2]));
}

#[test]
fn a_cancelled_frame_is_not_shown_but_the_next_one_is_right() {
    let format = PixelFormat::I420;
    let mut encoder = Tiled::new();
    let mut decoder = TileDecoder::new().unwrap();
    let frames: Vec<_> = (0..3).map(|t| scene(format, 640, 360, t)).collect();
    show(
        &mut decoder,
        &code(&mut encoder, &frames[0], None, false).tiles,
    )
    .unwrap();
    let late = code(&mut encoder, &frames[1], None, false);
    assert_partial(&late, format);
    let (frame, rx) = feed(&mut decoder, &late.tiles, Some(OwnedFrame::new()));
    let cancelled = frame.as_ref().unwrap().canceller().cancel();
    let (_, result) = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(result.is_err(), cancelled);
    let next = code(&mut encoder, &frames[2], None, false);
    assert_partial(&next, format);
    assert_eq!(show(&mut decoder, &next.tiles).unwrap(), whole(&frames[2]));
}

#[test]
fn an_abandoned_frame_leaves_its_tiles_stale_until_they_are_resent() {
    let format = PixelFormat::Nv12;
    let mut encoder = Tiled::new();
    let mut decoder = TileDecoder::new().unwrap();
    let frames: Vec<_> = (0..4).map(|t| scene(format, 640, 360, t)).collect();
    show(
        &mut decoder,
        &code(&mut encoder, &frames[0], None, false).tiles,
    )
    .unwrap();
    // Frame 1 arrives without its later parts.
    let lost = code(&mut encoder, &frames[1], None, false);
    assert!(lost.tiles.len() > 2);
    let (frame, rx) = feed(&mut decoder, &lost.tiles[..1], Some(OwnedFrame::new()));
    drop(frame);
    assert_eq!(rx.recv_timeout(WAIT).unwrap().1, Err(Error::Abandoned));
    // Frame 2 skips tiles the receiver no longer knows.
    let stale = code(&mut encoder, &frames[2], None, false);
    assert_eq!(show(&mut decoder, &stale.tiles), Err(Error::Stale));
    // The sender resends what the receiver missed: every tile.
    let all = TileMask::filled(stale.changed.len(), true);
    let resent = code(&mut encoder, &frames[3], Some(&all), false);
    assert_eq!(
        show(&mut decoder, &resent.tiles).unwrap(),
        whole(&frames[3])
    );
}

#[test]
fn a_new_quality_or_size_codes_every_tile() {
    let mut encoder = Tiled::new();
    let a = scene(PixelFormat::Nv12, 640, 360, 0);
    code(&mut encoder, &a, None, false);
    let mut changed = TileMask::new();
    let mut parts = Vec::new();
    encoder
        .encoder
        .encode_tiles(
            &a.frame(),
            80,
            TILE,
            Some(&a.frame()),
            &Tolerance::EXACT,
            None,
            &mut changed,
            None,
            &mut |t| parts.push((t.index, t.last, t.tiles.to_vec())),
        )
        .unwrap();
    // The picture did not change, yet every tile went, and every tile
    // counts as changed: a receiver that missed this frame holds tiles
    // coded at the old quality.
    assert_eq!(changed.count(), changed.len());
    let mut decoder = TileDecoder::new().unwrap();
    let shown = show(&mut decoder, &parts).unwrap();
    let mut jpeg = Vec::new();
    Encoder::new()
        .unwrap()
        .encode(&a.frame(), 80, &mut jpeg)
        .unwrap();
    let mut out = OwnedFrame::new();
    Decoder::new().unwrap().decode(&jpeg, &mut out).unwrap();
    assert_eq!(shown, decoded_samples(&out));
    // A new size starts a new reference.
    let b = scene(PixelFormat::Nv12, 320, 240, 0);
    let coded = code(&mut encoder, &b, None, false);
    assert_eq!(coded.changed.count(), coded.changed.len());
    assert_eq!(show(&mut decoder, &coded.tiles).unwrap(), whole(&b));
}

#[test]
fn formats_with_alpha_or_rgb_cannot_go_as_tiles() {
    for format in [
        PixelFormat::Bgra,
        PixelFormat::Rgba,
        PixelFormat::Bgrx,
        PixelFormat::I40a,
    ] {
        let source = scene(format, 64, 64, 0);
        assert!(
            Encoder::tile_grid(&source.frame(), TILE).is_none(),
            "{format:?}"
        );
    }
}

#[test]
fn a_malformed_part_is_refused() {
    let mut decoder = TileDecoder::new().unwrap();
    let (tx, rx) = mpsc::channel();
    let frame = decoder.start(
        vec![1, 2, 3],
        false,
        Some(OwnedFrame::new()),
        move |f, r| {
            tx.send((f, r)).unwrap();
        },
    );
    assert!(frame.is_none());
    assert_eq!(rx.recv_timeout(WAIT).unwrap().1, Err(Error::BadPart));
    // Truncate a real part 1.
    let mut encoder = Tiled::new();
    let coded = code(
        &mut encoder,
        &scene(PixelFormat::Nv12, 640, 360, 0),
        None,
        false,
    );
    let (frame, rx) = feed(&mut decoder, &coded.tiles[..1], Some(OwnedFrame::new()));
    let mut frame = frame.unwrap();
    let (index, last, mut bytes) = coded.tiles[1].clone();
    bytes.truncate(bytes.len() - 3);
    assert_eq!(frame.add(index, last, bytes), Err(Error::BadPart));
    drop(frame);
    assert!(rx.recv_timeout(WAIT).unwrap().1.is_err());
    // A first part marked last of a frame of several strips.
    let (tx, rx) = mpsc::channel();
    let frame = decoder.start(
        coded.tiles[0].2.clone(),
        true,
        Some(OwnedFrame::new()),
        move |f, r| {
            tx.send((f, r)).unwrap();
        },
    );
    assert!(frame.is_none());
    assert_eq!(rx.recv_timeout(WAIT).unwrap().1, Err(Error::BadPart));
}

#[test]
fn a_link_rate_changes_how_fast_tiles_are_coded_not_what_they_are() {
    let mut paced = Tiled::new();
    let mut plain = Tiled::new();
    let rates = [None, Some(1_000_000), Some(940_000_000), Some(1), None];
    for (t, rate) in rates.into_iter().cycle().take(10).enumerate() {
        // Every second frame repeats the one before: a frame with nothing
        // to code must set the pace for a full one after it.
        let frame = scene(PixelFormat::Nv12, 1280, 720, t / 2);
        paced.encoder.set_link_rate(rate);
        let a = code(&mut paced, &frame, None, false);
        let b = code(&mut plain, &frame, None, false);
        assert_eq!(a.tiles, b.tiles, "frame {t} at {rate:?}");
        assert_eq!(a.changed.count(), b.changed.count());
    }
}

#[test]
fn a_link_rate_changes_how_fast_tolerant_tiles_are_coded_not_what_they_are() {
    let tolerance = Tolerance {
        refresh: 4,
        ..Tolerance::NOISE
    };
    let mut paced = Tiled::new();
    let mut plain = Tiled::new();
    let rates = [None, Some(1_000_000), Some(940_000_000), Some(1), None];
    let mut held = 0;
    for (t, rate) in rates.into_iter().cycle().take(12).enumerate() {
        // Every second frame repeats the one before under fresh noise: the
        // tiles that only flicker are skipped, held and refreshed.
        let frame = nudged(&scene(PixelFormat::Nv12, 1280, 720, t / 2), &noise(t));
        paced.encoder.set_link_rate(rate);
        let a = code_within(&mut paced, &frame, &tolerance, None, false);
        let b = code_within(&mut plain, &frame, &tolerance, None, false);
        assert_eq!(a.tiles, b.tiles, "frame {t} at {rate:?}");
        assert_eq!(a.changed, b.changed);
        assert_eq!(a.counts, b.counts);
        held += a.counts.close;
    }
    assert!(held > 0, "no tile was skipped within the tolerance");
}

/// Rebuilds a tile part with run `run`'s entropy-coded data replaced.
fn replace_run(part: &[u8], run: usize, data: &[u8]) -> Vec<u8> {
    let u16_at = |at: usize| usize::from(u16::from_le_bytes([part[at], part[at + 1]]));
    let mut at = 1;
    if part[0] & 1 != 0 {
        at += 2 + u16_at(1) + 4;
    }
    let count = u16_at(at);
    at += 2 + count.div_ceil(8);
    let mut out = part[..at].to_vec();
    let mut i = 0;
    while at < part.len() {
        let len = u32::from_le_bytes(part[at..at + 4].try_into().unwrap()) as usize;
        let body = &part[at + 4..at + 4 + len];
        let body = if i == run { data } else { body };
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        at += 4 + len;
        i += 1;
    }
    assert!(i > run, "only {i} runs");
    out
}

/// A run of a strip fails to decode: the runs after it in the strip are
/// never decoded, so the reference still holds the frame before for their
/// tiles. A later frame that skips those tiles must not show them as if
/// they were current.
#[test]
fn a_run_that_fails_to_decode_leaves_no_tile_after_it_shown_stale() {
    for format in FORMATS {
        run_fails_to_decode(format);
    }
}

fn run_fails_to_decode(format: PixelFormat) {
    let (width, height) = (384u32, 64u32);
    // Tile columns (64 px) 0, 2 and 4 in the first 16 rows: three runs in
    // strip 0. `version` per column.
    let frame = |v: [usize; 6]| {
        painted(format, width, height, &move |x, y| {
            let col = x / TILE;
            if y < 16 && v[col] > 0 {
                return [(v[col] * 70) as u8, 40, 200];
            }
            [((x + y) % 256) as u8, 128, 60]
        })
    };
    let a = frame([0; 6]);
    let b = frame([1, 0, 1, 0, 1, 0]);
    let c = frame([1, 0, 2, 0, 1, 0]);
    let mut encoder = Tiled::new();
    let mut decoder = TileDecoder::new().unwrap();
    show(&mut decoder, &code(&mut encoder, &a, None, false).tiles).unwrap();
    let mut coded_b = code(&mut encoder, &b, None, false).tiles;
    // Run 1 (column 2) carries a stray SOI: libjpeg fails it.
    coded_b[0].2 = replace_run(&coded_b[0].2, 1, &[0xFF, 0xD8]);
    assert!(show(&mut decoder, &coded_b).is_err());
    // C codes column 2 again (it changed) and skips 0 and 4, which the
    // sender believes the receiver holds from B.
    let coded_c = code(&mut encoder, &c, None, false);
    match show(&mut decoder, &coded_c.tiles) {
        Err(Error::Stale) => {}
        Ok(shown) => assert!(
            shown == whole(&c),
            "{format:?}: frame C shown with column 4 as it was in frame A"
        ),
        Err(e) => panic!("{e}"),
    }
}

/// Frames whose first 64 rows hold, per 64-pixel column, version `v[col]`
/// of a colour over a gradient.
fn columns(format: PixelFormat, v: [usize; 6]) -> common::Source {
    painted(format, 384, 64, &move |x, y| {
        let col = x / TILE;
        if v[col] > 0 {
            return [(v[col] * 70) as u8, 40, 200];
        }
        [((x + y) % 256) as u8, 128, 60]
    })
}

/// A frame whose first part is refused (here its header is broken) is
/// lost whole: the tiles it coded are unknown, so a later frame that skips
/// them is not shown until the sender codes every tile again.
#[test]
fn a_frame_whose_first_part_is_refused_leaves_no_tile_shown_stale() {
    for format in FORMATS {
        first_part_refused(format);
    }
}

fn first_part_refused(format: PixelFormat) {
    let a = columns(format, [0; 6]);
    let b = columns(format, [1, 1, 0, 0, 0, 0]);
    let c = columns(format, [1, 1, 0, 1, 0, 0]);
    let d = columns(format, [2, 1, 0, 1, 0, 2]);
    let mut encoder = Tiled::new();
    let mut decoder = TileDecoder::new().unwrap();
    show(&mut decoder, &code(&mut encoder, &a, None, false).tiles).unwrap();
    let mut coded_b = code(&mut encoder, &b, None, false).tiles;
    // The header's SOI (after the flags byte and its length) is broken.
    assert_eq!(coded_b[0].2[3..5], [0xFF, 0xD8]);
    coded_b[0].2[4] = 0;
    let (frame, rx) = feed(&mut decoder, &coded_b[..1], Some(OwnedFrame::new()));
    assert!(frame.is_none());
    let (buffer, result) = rx.recv_timeout(WAIT).unwrap();
    assert!(buffer.is_some() && result == Err(Error::BadPart));
    // C skips columns 0 and 1, which the sender believes B delivered.
    let coded_c = code(&mut encoder, &c, None, false);
    assert_eq!(show(&mut decoder, &coded_c.tiles), Err(Error::Stale));
    // After the resync every frame is right again.
    let all = TileMask::filled(coded_c.changed.len(), true);
    let coded_d = code(&mut encoder, &d, Some(&all), false);
    assert!(show(&mut decoder, &coded_d.tiles).unwrap() == whole(&d));
    let coded_c = code(&mut encoder, &c, None, false);
    assert!(show(&mut decoder, &coded_c.tiles).unwrap() == whole(&c));
}

/// A flat-ish picture whose samples all stay clear of 0 and 255.
fn calm(format: PixelFormat) -> common::Source {
    painted(format, 640, 360, &|x, y| {
        [(60 + (x + y) % 100) as u8, 120, (90 + x % 40) as u8]
    })
}

/// `source` with every sample moved by `delta(plane, index)`.
fn nudged(source: &common::Source, delta: &dyn Fn(usize, usize) -> i16) -> common::Source {
    let planes = source
        .planes
        .iter()
        .enumerate()
        .map(|(p, data)| {
            data.iter()
                .enumerate()
                .map(|(i, &v)| (i16::from(v) + delta(p, i)).clamp(0, 255) as u8)
                .collect()
        })
        .collect();
    common::Source {
        format: source.format,
        width: source.width,
        height: source.height,
        planes,
        linesizes: source.linesizes.clone(),
    }
}

/// -1, 0 or +1, scattered over samples and frames.
fn noise(t: usize) -> impl Fn(usize, usize) -> i16 {
    move |p, i| {
        let h = (i as u64 ^ ((p as u64) << 40) ^ ((t as u64) << 48))
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (h >> 61) as i16 % 3 - 1
    }
}

const NO_REFRESH: Tolerance = Tolerance {
    refresh: 0,
    ..Tolerance::NOISE
};

#[test]
fn capture_noise_is_skipped_within_the_tolerance_and_coded_without_one() {
    for format in [
        PixelFormat::Nv12,
        PixelFormat::I420,
        PixelFormat::I444,
        PixelFormat::Yuy2,
    ] {
        let base = calm(format);
        let mut exact = Tiled::new();
        let mut tolerant = Tiled::new();
        let mut decoder = TileDecoder::new().unwrap();
        code(&mut exact, &base, None, false);
        let first = code_within(&mut tolerant, &base, &NO_REFRESH, None, false);
        show(&mut decoder, &first.tiles).unwrap();
        for t in 1..4 {
            let noisy = nudged(&base, &noise(t));
            let coded = code(&mut exact, &noisy, None, false);
            assert_eq!(coded.changed.count(), coded.changed.len(), "{format:?}");
            let coded = code_within(&mut tolerant, &noisy, &NO_REFRESH, None, false);
            assert_eq!(coded.changed.count(), 0, "{format:?} frame {t}");
            // The receiver keeps showing what it holds: the first frame.
            assert!(show(&mut decoder, &coded.tiles).unwrap() == whole(&base));
        }
    }
}

#[test]
fn a_fade_is_coded_once_any_block_drifts_by_more_than_half_a_level() {
    let base = calm(PixelFormat::Nv12);
    let mut encoder = Tiled::new();
    let mut decoder = TileDecoder::new().unwrap();
    show(
        &mut decoder,
        &code_within(&mut encoder, &base, &NO_REFRESH, None, false).tiles,
    )
    .unwrap();
    // Step s raises s samples in every 8 by one level: every 8×8 block's
    // mean rises by s/8.
    for s in 1..=8 {
        let faded = nudged(&base, &|_, i| i16::from((i * 7) % 8 < s));
        let coded = code_within(&mut encoder, &faded, &NO_REFRESH, None, false);
        let shown = show(&mut decoder, &coded.tiles).unwrap();
        if s <= 4 {
            assert_eq!(coded.changed.count(), 0, "step {s}");
            assert!(shown == whole(&base), "step {s}");
        } else if s == 5 {
            assert_eq!(coded.changed.count(), coded.changed.len(), "step {s}");
            assert!(shown == whole(&faded), "step {s}");
        }
    }
    // A whole level at once, and more than two in one sample: coded at once.
    for delta in [&|_: usize, _: usize| 1_i16, &|_: usize, i: usize| {
        if i == 1000 { 3 } else { 0 }
    }] as [&dyn Fn(usize, usize) -> i16; 2]
    {
        let base = calm(PixelFormat::Nv12);
        let mut encoder = Tiled::new();
        code_within(&mut encoder, &base, &NO_REFRESH, None, false);
        let coded = code_within(
            &mut encoder,
            &nudged(&base, delta),
            &NO_REFRESH,
            None,
            false,
        );
        assert!(coded.changed.count() > 0);
    }
}

#[test]
fn tiles_held_with_a_difference_are_refreshed_once_per_cycle_spread_over_it() {
    let tolerance = Tolerance {
        refresh: 10,
        ..Tolerance::NOISE
    };
    let base = calm(PixelFormat::Nv12);
    let mut encoder = Tiled::new();
    let mut decoder = TileDecoder::new().unwrap();
    let first = code_within(&mut encoder, &base, &tolerance, None, false);
    show(&mut decoder, &first.tiles).unwrap();
    let tiles = first.changed.len();
    let mut per_frame = Vec::new();
    for t in 1..=30 {
        let noisy = nudged(&base, &noise(t));
        let coded = code_within(&mut encoder, &noisy, &tolerance, None, false);
        // Only refreshed tiles change what the receiver holds.
        per_frame.push(coded.changed.count());
        show(&mut decoder, &coded.tiles).unwrap();
    }
    for cycle in per_frame.chunks(10) {
        assert_eq!(cycle.iter().sum::<usize>(), tiles, "{per_frame:?}");
    }
    let most = per_frame.iter().max().unwrap();
    assert!(
        *most <= tiles / 4,
        "{most} of {tiles} in one frame: {per_frame:?}"
    );
}

#[test]
fn a_reset_codes_every_tile_again() {
    let base = calm(PixelFormat::I420);
    let mut encoder = Tiled::new();
    code_within(&mut encoder, &base, &NO_REFRESH, None, false);
    assert_eq!(
        code_within(&mut encoder, &base, &NO_REFRESH, None, false)
            .changed
            .count(),
        0
    );
    let noisy = nudged(&base, &noise(1));
    assert_eq!(
        code_within(&mut encoder, &noisy, &NO_REFRESH, None, false)
            .counts
            .close,
        encoder_tiles(&base)
    );
    encoder.encoder.reset_tiles();
    let coded = code_within(&mut encoder, &base, &NO_REFRESH, None, false);
    assert_eq!(coded.changed.count(), coded.changed.len());
    // Tiles are held again after a reset, and judged against what they
    // hold.
    let mut decoder = TileDecoder::new().unwrap();
    show(&mut decoder, &coded.tiles).unwrap();
    for t in 1..4 {
        let coded = code_within(
            &mut encoder,
            &nudged(&base, &noise(t)),
            &NO_REFRESH,
            None,
            false,
        );
        assert_eq!(coded.counts.close, coded.counts.tiles, "frame {t}");
        assert!(show(&mut decoder, &coded.tiles).unwrap() == whole(&base));
    }
}

/// A tile skipped within the tolerance keeps a copy of what receivers
/// hold. Every way of coding it again must drop that copy: afterwards the
/// receivers hold the frame that coded it, and the next frame is judged
/// against that, not against the copy.
#[test]
fn every_way_of_coding_tiles_again_drops_their_held_copies() {
    // Base, then a frame a third of a level above it (skipped, held), then
    // one a third of a level below it: within the tolerance of the base,
    // but not of the frame above.
    let base = calm(PixelFormat::Nv12);
    let up = nudged(&base, &|_, i| i16::from(i % 8 < 3));
    let down = nudged(&base, &|_, i| -i16::from(i % 8 < 3));
    // Each way codes `up` again and says at what quality it left the
    // encoder.
    type Again = fn(&mut Tiled, &common::Source) -> (Coded, u8);
    let ways: [(&str, Again); 5] = [
        ("resend", |encoder, frame| {
            let all = TileMask::filled(encoder_tiles(frame), true);
            let coded = code_within(encoder, frame, &NO_REFRESH, Some(&all), false);
            (coded, QUALITY)
        }),
        ("legacy", |encoder, frame| {
            let coded = code_within(encoder, frame, &NO_REFRESH, None, true);
            (coded, QUALITY)
        }),
        ("reset", |encoder, frame| {
            encoder.encoder.reset_tiles();
            let coded = code_within(encoder, frame, &NO_REFRESH, None, false);
            (coded, QUALITY)
        }),
        ("failed frame", |encoder, frame| {
            // A frame the encoder refuses; the next codes every tile.
            let refused = scene(PixelFormat::Bgra, 640, 360, 0);
            let previous = encoder.last.as_ref().map(common::Source::frame);
            let result = encoder.encoder.encode_tiles(
                &refused.frame(),
                QUALITY,
                TILE,
                previous.as_ref(),
                &NO_REFRESH,
                None,
                &mut TileMask::new(),
                None,
                &mut |_| {},
            );
            assert!(result.is_err());
            let coded = code_within(encoder, frame, &NO_REFRESH, None, false);
            (coded, QUALITY)
        }),
        ("quality", |encoder, frame| {
            let quality = QUALITY - 10;
            let coded = code_at(encoder, frame, quality, &NO_REFRESH, None, false);
            (coded, quality)
        }),
    ];
    for (way, again) in ways {
        let mut encoder = Tiled::new();
        let mut decoder = TileDecoder::new().unwrap();
        let first = code_within(&mut encoder, &base, &NO_REFRESH, None, false);
        show(&mut decoder, &first.tiles).unwrap();
        let held = code_within(&mut encoder, &up, &NO_REFRESH, None, false);
        assert_eq!(held.counts.close, held.counts.tiles, "{way}");
        assert!(show(&mut decoder, &held.tiles).unwrap() == whole(&base));
        let (coded, quality) = again(&mut encoder, &up);
        assert_eq!(coded.counts.coded, coded.counts.tiles, "{way}");
        let shown = show(&mut decoder, &coded.tiles).unwrap();
        let next = code_at(&mut encoder, &down, quality, &NO_REFRESH, None, false);
        assert_eq!(next.changed.count(), next.changed.len(), "{way}");
        let shown_next = show(&mut decoder, &next.tiles).unwrap();
        if quality == QUALITY {
            assert!(shown == whole(&up), "{way}");
            assert!(shown_next == whole(&down), "{way}");
        }
    }
}

fn encoder_tiles(frame: &common::Source) -> usize {
    Encoder::tile_grid(&frame.frame(), TILE).unwrap().tiles()
}

#[test]
fn tile_part_counts_matches_encoded_tiles_and_rejects_malformed() {
    let base = scene(PixelFormat::Nv12, 1280, 720, 0);
    let mut partial = scene(PixelFormat::Nv12, 1280, 720, 0);
    // Change a single 128x16 region in the top-left corner.
    let stride = partial.planes[0].len() / 720;
    for row in 0..16 {
        for x in 0..128 {
            partial.planes[0][row * stride + x] ^= 0x55;
        }
    }

    let mut encoder = Tiled::new();
    let full = code(&mut encoder, &base, None, false);
    let (mut total, mut coded) = (0, 0);
    for (_, _, part) in &full.tiles {
        let (t, c) = media::jpeg::tile_part_counts(part).expect("valid full tile part");
        total += t;
        coded += c;
    }
    assert_eq!((total, coded), (full.counts.tiles, full.counts.coded));
    assert_eq!(total, coded);

    let sparse = code(&mut encoder, &partial, None, false);
    let (mut total, mut coded) = (0, 0);
    for (_, _, part) in &sparse.tiles {
        let (t, c) = media::jpeg::tile_part_counts(part).expect("valid sparse tile part");
        total += t;
        coded += c;
    }
    assert_eq!((total, coded), (sparse.counts.tiles, sparse.counts.coded));
    assert!(coded > 0 && coded < total);

    // Non-multiple-of-8 tile count (10 tiles = 2 bitmap bytes): upper 6 unused
    // bits of byte 1 must be ignored.
    let synthetic = [0u8, 10, 0, 0b0000_0101, 0b1111_1101];
    assert_eq!(media::jpeg::tile_part_counts(&synthetic), Some((10, 3)));

    // Truncated / empty / zero-count parts return None.
    assert_eq!(media::jpeg::tile_part_counts(&[]), None);
    assert_eq!(media::jpeg::tile_part_counts(&[0, 0, 0]), None);
    assert_eq!(media::jpeg::tile_part_counts(&[0, 10, 0, 0xff]), None);
    assert_eq!(media::jpeg::tile_part_counts(&[1, 5, 0, 1, 2]), None);
}

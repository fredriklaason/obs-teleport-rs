//! Frames in tiles: `Encoder::encode_tiles` codes only the tiles that
//! changed, `TileDecoder` keeps a reference and shows whole pictures.

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::{decoded_samples, painted};
use media::jpeg::{Decoder, Encoder, Error, TileDecoder, TileFrame, TileMask};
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
}

fn code(
    encoder: &mut Encoder,
    frame: &common::Source,
    previous: Option<&common::Source>,
    resend: Option<&TileMask>,
    legacy: bool,
) -> Coded {
    let mut tiles = Vec::new();
    let mut whole = Vec::new();
    let mut changed = TileMask::new();
    let prev = previous.map(|p| p.frame());
    encoder
        .encode_tiles(
            &frame.frame(),
            QUALITY,
            TILE,
            prev.as_ref(),
            resend,
            &mut changed,
            legacy.then_some(&mut whole),
            &mut |t| tiles.push((t.index, t.last, t.tiles.to_vec())),
        )
        .unwrap();
    Coded {
        tiles,
        legacy: whole,
        changed,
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
fn tiles_show_exactly_the_pixels_of_whole_frames_and_send_far_less() {
    for format in FORMATS {
        for (width, height) in [(640, 360), (320, 241)] {
            let mut encoder = Encoder::new().unwrap();
            let mut decoder = TileDecoder::new().unwrap();
            let mut previous = None;
            for t in 0..6 {
                let source = scene(format, width, height, t);
                let coded = code(&mut encoder, &source, previous.as_ref(), None, false);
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
                previous = Some(source);
            }
        }
    }
}

#[test]
fn a_static_frame_sends_headers_only() {
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = TileDecoder::new().unwrap();
    let source = scene(PixelFormat::Nv12, 640, 360, 0);
    let first = code(&mut encoder, &source, None, None, false);
    show(&mut decoder, &first.tiles).unwrap();
    let again = code(&mut encoder, &source, Some(&source), None, false);
    assert_eq!(again.changed.count(), 0);
    let bytes: usize = again.tiles.iter().map(|p| p.2.len()).sum();
    let header = again.tiles[0].2.len();
    assert!(bytes - header < 8 * again.tiles.len(), "{bytes} bytes");
    assert_eq!(show(&mut decoder, &again.tiles).unwrap(), whole(&source));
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
        let mut encoder = Encoder::new().unwrap();
        let coded = code(&mut encoder, &source, Some(&previous), None, true);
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
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = TileDecoder::new().unwrap();
    let frames: Vec<_> = (0..3).map(|t| scene(format, 640, 360, t)).collect();
    show(
        &mut decoder,
        &code(&mut encoder, &frames[0], None, None, false).tiles,
    )
    .unwrap();
    let skipped = code(&mut encoder, &frames[1], Some(&frames[0]), None, false);
    assert_partial(&skipped, format);
    let (_frame, rx) = feed(&mut decoder, &skipped.tiles, None);
    let (buffer, result) = rx.recv_timeout(WAIT).unwrap();
    assert!(buffer.is_none() && result == Err(Error::Abandoned));
    let next = code(&mut encoder, &frames[2], Some(&frames[1]), None, false);
    assert_partial(&next, format);
    assert_eq!(show(&mut decoder, &next.tiles).unwrap(), whole(&frames[2]));
}

#[test]
fn a_cancelled_frame_is_not_shown_but_the_next_one_is_right() {
    let format = PixelFormat::I420;
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = TileDecoder::new().unwrap();
    let frames: Vec<_> = (0..3).map(|t| scene(format, 640, 360, t)).collect();
    show(
        &mut decoder,
        &code(&mut encoder, &frames[0], None, None, false).tiles,
    )
    .unwrap();
    let late = code(&mut encoder, &frames[1], Some(&frames[0]), None, false);
    assert_partial(&late, format);
    let (frame, rx) = feed(&mut decoder, &late.tiles, Some(OwnedFrame::new()));
    let cancelled = frame.as_ref().unwrap().canceller().cancel();
    let (_, result) = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(result.is_err(), cancelled);
    let next = code(&mut encoder, &frames[2], Some(&frames[1]), None, false);
    assert_partial(&next, format);
    assert_eq!(show(&mut decoder, &next.tiles).unwrap(), whole(&frames[2]));
}

#[test]
fn an_abandoned_frame_leaves_its_tiles_stale_until_they_are_resent() {
    let format = PixelFormat::Nv12;
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = TileDecoder::new().unwrap();
    let frames: Vec<_> = (0..4).map(|t| scene(format, 640, 360, t)).collect();
    show(
        &mut decoder,
        &code(&mut encoder, &frames[0], None, None, false).tiles,
    )
    .unwrap();
    // Frame 1 arrives without its later parts.
    let lost = code(&mut encoder, &frames[1], Some(&frames[0]), None, false);
    assert!(lost.tiles.len() > 2);
    let (frame, rx) = feed(&mut decoder, &lost.tiles[..1], Some(OwnedFrame::new()));
    drop(frame);
    assert_eq!(rx.recv_timeout(WAIT).unwrap().1, Err(Error::Abandoned));
    // Frame 2 skips tiles the receiver no longer knows.
    let stale = code(&mut encoder, &frames[2], Some(&frames[1]), None, false);
    assert_eq!(show(&mut decoder, &stale.tiles), Err(Error::Stale));
    // The sender resends what the receiver missed: every tile.
    let all = TileMask::filled(stale.changed.len(), true);
    let resent = code(
        &mut encoder,
        &frames[3],
        Some(&frames[2]),
        Some(&all),
        false,
    );
    assert_eq!(
        show(&mut decoder, &resent.tiles).unwrap(),
        whole(&frames[3])
    );
}

#[test]
fn a_new_quality_or_size_codes_every_tile() {
    let mut encoder = Encoder::new().unwrap();
    let a = scene(PixelFormat::Nv12, 640, 360, 0);
    code(&mut encoder, &a, None, None, false);
    let mut changed = TileMask::new();
    let mut parts = Vec::new();
    encoder
        .encode_tiles(
            &a.frame(),
            80,
            TILE,
            Some(&a.frame()),
            None,
            &mut changed,
            None,
            &mut |t| parts.push((t.index, t.last, t.tiles.to_vec())),
        )
        .unwrap();
    // Nothing changed, yet every tile went: the quality did.
    assert_eq!(changed.count(), 0);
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
    let coded = code(&mut encoder, &b, Some(&a), None, false);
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
    let mut encoder = Encoder::new().unwrap();
    let coded = code(
        &mut encoder,
        &scene(PixelFormat::Nv12, 640, 360, 0),
        None,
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
    let mut paced = Encoder::new().unwrap();
    let mut plain = Encoder::new().unwrap();
    let mut previous = None;
    let rates = [None, Some(1_000_000), Some(940_000_000), Some(1), None];
    for (t, rate) in rates.into_iter().cycle().take(10).enumerate() {
        // Every second frame repeats the one before: a frame with nothing
        // to code must set the pace for a full one after it.
        let frame = scene(PixelFormat::Nv12, 1280, 720, t / 2);
        paced.set_link_rate(rate);
        let a = code(&mut paced, &frame, previous.as_ref(), None, false);
        let b = code(&mut plain, &frame, previous.as_ref(), None, false);
        assert_eq!(a.tiles, b.tiles, "frame {t} at {rate:?}");
        assert_eq!(a.changed.count(), b.changed.count());
        previous = Some(frame);
    }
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
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = TileDecoder::new().unwrap();
    show(
        &mut decoder,
        &code(&mut encoder, &a, None, None, false).tiles,
    )
    .unwrap();
    let mut coded_b = code(&mut encoder, &b, Some(&a), None, false).tiles;
    // Run 1 (column 2) carries a stray SOI: libjpeg fails it.
    coded_b[0].2 = replace_run(&coded_b[0].2, 1, &[0xFF, 0xD8]);
    assert!(show(&mut decoder, &coded_b).is_err());
    // C codes column 2 again (it changed) and skips 0 and 4, which the
    // sender believes the receiver holds from B.
    let coded_c = code(&mut encoder, &c, Some(&b), None, false);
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
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = TileDecoder::new().unwrap();
    show(
        &mut decoder,
        &code(&mut encoder, &a, None, None, false).tiles,
    )
    .unwrap();
    let mut coded_b = code(&mut encoder, &b, Some(&a), None, false).tiles;
    // The header's SOI (after the flags byte and its length) is broken.
    assert_eq!(coded_b[0].2[3..5], [0xFF, 0xD8]);
    coded_b[0].2[4] = 0;
    let (frame, rx) = feed(&mut decoder, &coded_b[..1], Some(OwnedFrame::new()));
    assert!(frame.is_none());
    let (buffer, result) = rx.recv_timeout(WAIT).unwrap();
    assert!(buffer.is_some() && result == Err(Error::BadPart));
    // C skips columns 0 and 1, which the sender believes B delivered.
    let coded_c = code(&mut encoder, &c, Some(&b), None, false);
    assert_eq!(show(&mut decoder, &coded_c.tiles), Err(Error::Stale));
    // After the resync every frame is right again.
    let all = TileMask::filled(coded_c.changed.len(), true);
    let coded_d = code(&mut encoder, &d, Some(&c), Some(&all), false);
    assert!(show(&mut decoder, &coded_d.tiles).unwrap() == whole(&d));
    let coded_c = code(&mut encoder, &c, Some(&d), None, false);
    assert!(show(&mut decoder, &coded_c.tiles).unwrap() == whole(&c));
}

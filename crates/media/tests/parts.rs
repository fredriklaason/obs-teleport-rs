//! Frames that travel in parts: `Encoder::encode_parts` hands out a strip at
//! a time, `PartDecoder` decodes each as it arrives.

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::{decoded_samples, gradient};
use media::jpeg::{Decoder, Encoder, Error, PartDecoder};
use media::{OwnedFrame, PixelFormat};

const QUALITY: u8 = 90;
const WAIT: Duration = Duration::from_secs(10);

/// A part as `encode_parts` emitted it: (index, last, bytes).
type OwnedPart = (u16, bool, Vec<u8>);

/// Each part, as `encode_parts` emitted them, and the whole JPEG it left in
/// `out`.
fn parts_of(format: PixelFormat, width: u32, height: u32) -> (Vec<OwnedPart>, Vec<u8>) {
    let source = gradient(format, width, height, 0);
    let mut parts = Vec::new();
    let mut whole = Vec::new();
    Encoder::new()
        .unwrap()
        .encode_parts(&source.frame(), QUALITY, &mut whole, &mut |part| {
            parts.push((part.index, part.last, part.data.to_vec()))
        })
        .unwrap();
    (parts, whole)
}

type Outcome = (OwnedFrame, Result<Duration, Error>);

/// Starts a frame from `first` and returns where its outcome will arrive.
fn start(
    decoder: &mut PartDecoder,
    first: &OwnedPart,
) -> (Option<media::jpeg::PartedFrame>, mpsc::Receiver<Outcome>) {
    let (tx, rx) = mpsc::channel();
    let frame = decoder.start(first.2.clone(), first.1, OwnedFrame::new(), move |f, r| {
        tx.send((f, r)).unwrap();
    });
    (frame, rx)
}

#[test]
fn parts_in_order_are_the_whole_jpeg_and_decode_to_the_same_image() {
    let mut decoder = PartDecoder::new().unwrap();
    let mut whole_decoder = Decoder::new().unwrap();
    for (width, height) in [(640, 360), (641, 361)] {
        for format in PixelFormat::ALL.into_iter().filter(|f| f.bits() == 8) {
            let (parts, whole) = parts_of(format, width, height);
            let indices: Vec<u16> = parts.iter().map(|p| p.0).collect();
            assert_eq!(indices, (0..parts.len() as u16).collect::<Vec<_>>());
            assert!(
                parts
                    .iter()
                    .map(|p| p.1)
                    .eq((0..parts.len()).map(|k| k + 1 == parts.len())),
                "{format:?}: only the last part is marked last"
            );
            let joined: Vec<u8> = parts.iter().flat_map(|p| p.2.iter().copied()).collect();
            assert_eq!(joined, whole, "{format:?}: parts are not the JPEG");

            let mut expected = OwnedFrame::new();
            whole_decoder.decode(&whole, &mut expected).unwrap();

            let (frame, outcome) = start(&mut decoder, &parts[0]);
            let mut frame = frame.expect("first part accepted");
            for (index, last, data) in &parts[1..] {
                frame.add(*index, *last, data.clone()).unwrap();
            }
            assert!(frame.is_complete());
            let (decoded, result) = outcome.recv_timeout(WAIT).unwrap();
            result.unwrap();
            assert_eq!(decoded.format(), expected.format(), "{format:?}");
            assert_eq!(
                decoded_samples(&decoded),
                decoded_samples(&expected),
                "{format:?} {width}x{height}: differs from a whole decode"
            );
        }
    }
}

#[test]
fn a_frame_too_small_to_cut_is_one_part() {
    let (parts, whole) = parts_of(PixelFormat::I420, 16, 16);
    assert_eq!(parts, vec![(0, true, whole)]);

    let mut decoder = PartDecoder::new().unwrap();
    let (frame, outcome) = start(&mut decoder, &parts[0]);
    assert!(frame.unwrap().is_complete());
    let (decoded, result) = outcome.recv_timeout(WAIT).unwrap();
    result.unwrap();
    assert_eq!((decoded.width(), decoded.height()), (16, 16));
}

/// A 640×360 I420 frame in parts, at least three of them.
fn three_or_more_parts() -> Vec<OwnedPart> {
    let (parts, _) = parts_of(PixelFormat::I420, 640, 360);
    if parts.len() < 3 {
        // One core: frames are coded whole.
        assert_eq!(std::thread::available_parallelism().unwrap().get(), 1);
    }
    parts
}

#[test]
fn a_skipped_part_gives_the_frame_up_and_returns_it() {
    let parts = three_or_more_parts();
    if parts.len() < 3 {
        return;
    }
    let mut decoder = PartDecoder::new().unwrap();
    let (frame, outcome) = start(&mut decoder, &parts[0]);
    let mut frame = frame.unwrap();
    let (index, last, data) = &parts[2];
    assert_eq!(frame.add(*index, *last, data.clone()), Err(Error::BadPart));
    let (_, result) = outcome.recv_timeout(WAIT).unwrap();
    assert_eq!(result, Err(Error::Abandoned));
}

#[test]
fn a_part_framed_as_another_strip_is_refused() {
    let parts = three_or_more_parts();
    if parts.len() < 3 {
        return;
    }
    let mut decoder = PartDecoder::new().unwrap();
    let (frame, outcome) = start(&mut decoder, &parts[0]);
    // Part 2's bytes (restart marker 1) offered as part 1 (marker 0).
    let (_, last, data) = &parts[2];
    assert_eq!(
        frame.unwrap().add(1, *last, data.clone()),
        Err(Error::BadPart)
    );
    assert_eq!(outcome.recv_timeout(WAIT).unwrap().1, Err(Error::Abandoned));
}

#[test]
fn dropping_a_frame_before_its_last_part_gives_it_up() {
    let parts = three_or_more_parts();
    if parts.len() < 3 {
        return;
    }
    let mut decoder = PartDecoder::new().unwrap();
    let (frame, outcome) = start(&mut decoder, &parts[0]);
    let mut frame = frame.unwrap();
    let (index, last, data) = &parts[1];
    frame.add(*index, *last, data.clone()).unwrap();
    drop(frame);
    assert_eq!(outcome.recv_timeout(WAIT).unwrap().1, Err(Error::Abandoned));
}

#[test]
fn a_cancelled_frame_is_given_up_and_a_done_one_cannot_be() {
    let parts = three_or_more_parts();
    let mut decoder = PartDecoder::new().unwrap();

    let (frame, outcome) = start(&mut decoder, &parts[0]);
    let mut frame = frame.unwrap();
    assert!(frame.canceller().cancel());
    for (index, last, data) in &parts[1..] {
        frame.add(*index, *last, data.clone()).unwrap();
    }
    assert_eq!(outcome.recv_timeout(WAIT).unwrap().1, Err(Error::Abandoned));

    let (frame, outcome) = start(&mut decoder, &parts[0]);
    let mut frame = frame.unwrap();
    for (index, last, data) in &parts[1..] {
        frame.add(*index, *last, data.clone()).unwrap();
    }
    outcome.recv_timeout(WAIT).unwrap().1.unwrap();
    assert!(!frame.canceller().cancel());
}

#[test]
fn a_first_part_that_is_not_a_jpeg_is_refused_and_the_next_frame_decodes() {
    let mut decoder = PartDecoder::new().unwrap();
    let (frame, outcome) = start(&mut decoder, &(0, false, b"not a jpeg".to_vec()));
    assert!(frame.is_none());
    assert!(outcome.recv_timeout(WAIT).unwrap().1.is_err());

    let parts = three_or_more_parts();
    let (frame, outcome) = start(&mut decoder, &parts[0]);
    let mut frame = frame.unwrap();
    for (index, last, data) in &parts[1..] {
        frame.add(*index, *last, data.clone()).unwrap();
    }
    outcome.recv_timeout(WAIT).unwrap().1.unwrap();
}

#[test]
fn streaming_reuses_one_strip_and_preserves_every_wire_byte() {
    for (width, height) in [(16, 16), (641, 361)] {
        let source = gradient(PixelFormat::I420, width, height, 0);
        let (expected, _) = parts_of(PixelFormat::I420, width, height);
        let mut scratch = vec![0; 31];
        let mut actual = Vec::new();
        Encoder::new()
            .unwrap()
            .stream_parts(&source.frame(), QUALITY, &mut scratch, &mut |part| {
                actual.push((part.index, part.last, part.data.to_vec()));
            })
            .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(scratch, expected.last().unwrap().2);
    }
}

#[test]
fn a_link_rate_changes_how_fast_parts_are_coded_not_what_they_are() {
    let mut paced = Encoder::new().unwrap();
    let (mut whole, mut out) = (Vec::new(), Vec::new());
    for (i, rate) in [None, Some(1_000_000), Some(940_000_000), Some(1), None]
        .into_iter()
        .enumerate()
    {
        let source = gradient(PixelFormat::Nv12, 1280, 720, i * 16);
        paced.set_link_rate(rate);
        // Twice per rate: the first frame teaches the encoder what a frame
        // costs, the second is coded at the pace that implies.
        for _ in 0..2 {
            let mut parts = Vec::new();
            paced
                .encode_parts(&source.frame(), QUALITY, &mut out, &mut |part| {
                    parts.push((part.index, part.last, part.data.to_vec()))
                })
                .unwrap();
            let mut fresh = Vec::new();
            Encoder::new()
                .unwrap()
                .encode_parts(&source.frame(), QUALITY, &mut whole, &mut |part| {
                    fresh.push((part.index, part.last, part.data.to_vec()))
                })
                .unwrap();
            assert_eq!(parts, fresh, "rate {rate:?}");
            assert_eq!(out, whole);
        }
    }
}

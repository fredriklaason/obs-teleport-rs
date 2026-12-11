//! A separate test process so shutdown never races unrelated codec tests.
mod common;

use media::{OwnedFrame, PixelFormat, jpeg};
use std::sync::mpsc;

#[test]
fn jpeg_workers_finish_pending_frames_and_can_restart() {
    for _ in 0..2 {
        let image = common::gradient(PixelFormat::I420, 640, 360, 0);
        let mut parts = Vec::new();
        jpeg::Encoder::new()
            .unwrap()
            .encode_parts(&image.frame(), 90, &mut Vec::new(), &mut |p| {
                parts.push((p.index, p.last, p.data.to_vec()));
            })
            .unwrap();
        let mut parts = parts.into_iter();
        let (_, last, first) = parts.next().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut frame = jpeg::PartDecoder::new()
            .unwrap()
            .start(first, last, OwnedFrame::default(), move |_, result| {
                tx.send(result).unwrap()
            })
            .unwrap();
        for (index, last, data) in parts {
            frame.add(index, last, data).unwrap();
        }
        jpeg::shutdown();
        rx.try_recv().unwrap().unwrap();
        jpeg::shutdown();
    }
}

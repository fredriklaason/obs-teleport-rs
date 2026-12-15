//! The field log as OBS's log gets it: a sender and a receiver over
//! localhost for a little over a minute, every engine log line printed.
//!
//! `cargo test -p engine --test field_log -- --ignored --nocapture`

use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::media::{FrameRef, PixelFormat, Plane};
use engine::proto::{self, Codec, ColorInfo};
use engine::{
    AudioFrame, Discovery, FrameSink, Receiver, ReceiverConfig, Sender, SenderConfig, Status,
    Target,
};

struct Stderr;

impl log::Log for Stderr {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("[{}] {}", record.level(), record.args());
        }
    }
    fn flush(&self) {}
}

struct Sink;

impl FrameSink for Sink {
    fn video(&self, _: &FrameRef<'_>, _: u64, _: &ColorInfo, _: proto::Transfer) {}
    fn audio(&self, _: &AudioFrame<'_>) {}
    fn clear(&self) {}
    fn status(&self, _: &Status) {}
}

#[test]
#[ignore]
fn print_a_minute_of_field_log() {
    log::set_logger(&Stderr).unwrap();
    log::set_max_level(log::LevelFilter::Info);

    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = Sender::start(
        SenderConfig {
            id: "field-log-sender".into(),
            name: "field log".into(),
            port: 0,
            bind: None,
            pairing: None,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 0,
            tile_tolerance: Default::default(),
        },
        &discovery,
        |_| {},
    )
    .unwrap();
    let receiver = Receiver::start(
        ReceiverConfig {
            id: "field-log-receiver".into(),
            name: "field log receiver".into(),
            target: Target::Manual(format!("127.0.0.1:{}", sender.port())),
            bind: None,
            pairing: None,
            video: true,
            audio: engine::AudioWanted::None,
            hold: Duration::from_secs(5),
        },
        Arc::new(Sink),
        discovery.clone(),
    )
    .unwrap();

    // 1280×720 at 60 fps, a gradient that moves so each frame differs.
    let (w, h) = (1280usize, 720usize);
    let uv = vec![128u8; (w / 2) * (h / 2)];
    let interval = Duration::from_nanos(16_666_667);
    let start = Instant::now();
    let mut n = 0u32;
    while start.elapsed() < Duration::from_secs(62) {
        let y: Vec<u8> = (0..w * h)
            .map(|i| ((i % w + i / w + n as usize) % 256) as u8)
            .collect();
        let planes = [
            Plane {
                data: &y,
                linesize: w,
            },
            Plane {
                data: &uv,
                linesize: w / 2,
            },
            Plane {
                data: &uv,
                linesize: w / 2,
            },
        ];
        let frame = FrameRef::new(PixelFormat::I420, w as u32, h as u32, &planes).unwrap();
        sender.push_video(
            &frame,
            engine::clock::now(),
            &ColorInfo {
                matrix: [0.5; 16],
                range_min: [0.0; 3],
                range_max: [1.0; 3],
                full_range: true,
            },
        );
        n += 1;
        let next = start + interval * n;
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    drop(receiver);
    std::thread::sleep(Duration::from_millis(500));
    drop(sender);
}

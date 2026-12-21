//! Sender → TCP on localhost → receiver, with a recording sink in place of OBS.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use engine::media::{FrameRef, OwnedFrame, PixelFormat, Plane};
use engine::proto::{self, ByeReason, Codec, ColorInfo, Hello, Message};
use engine::{
    AudioFrame, Discovery, FrameSink, PairingCode, Receiver, ReceiverConfig, Sender, SenderConfig,
    Status, Target,
};

const WAIT: Duration = Duration::from_secs(10);

/// These tests run several at a time, on as many threads as the machine has
/// cores: three on CI's macOS machines, four on its others. Some keep the
/// cores busy, to make an end fall behind, and some judge how the engine
/// keeps time. Side by side, the first starve the second: beside
/// a_receiver_of_tiles_that_cannot_keep_up_drops_frames_and_stays_current,
/// which takes three cores for a second, the receiver of
/// a_connection_left_behind_by_a_failover_does_not_lower_the_quality dropped
/// frames and its sender lowered the quality for it, in a third of the runs
/// on CI's macOS machines.
///
/// So a test of the first kind holds this alone ([`busy_cores`]) and one of
/// the second holds it with others of its kind ([`steady_cores`]): neither
/// starts while one of the other kind runs.
static CORES: RwLock<()> = RwLock::new(());

/// For a test that, run alone, keeps more than one core busy, or one for a
/// second or more. Held from its first line to its end.
fn busy_cores() -> RwLockWriteGuard<'static, ()> {
    // A test that failed holding it is no reason for the next to fail.
    CORES.write().unwrap_or_else(PoisonError::into_inner)
}

/// For a test that judges how an end keeps time, or what the sender makes
/// of a receiver's reports. Held from its first line to its end.
fn steady_cores() -> RwLockReadGuard<'static, ()> {
    CORES.read().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, PartialEq)]
enum Event {
    Video {
        timestamp_ns: u64,
        width: u32,
        height: u32,
        luma: u8,
        /// The luma at the end of the first row.
        end_luma: u8,
        format: PixelFormat,
        full_range: bool,
        /// The first and last alpha samples, for formats with alpha.
        alpha: Option<(u8, u8)>,
    },
    Audio {
        timestamp_ns: u64,
        sample_rate: u32,
        channels: u16,
        frames: u32,
        data: Vec<u8>,
    },
    AudioTiming(proto::AudioTiming),
    Clear,
    Status(Status),
}

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<Event>>,
    changed: Condvar,
}

impl Recorder {
    fn push(&self, event: Event) {
        // Poison-tolerant: a failed assertion in `wait_for` must not make the
        // receiver's `clear` during unwinding panic again and abort the run.
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
        self.changed.notify_all();
    }

    fn wait_for(&self, what: &str, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
        let deadline = Instant::now() + WAIT;
        let mut events = self.events.lock().unwrap();
        while !done(&events) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}: {events:?}");
            events = self.changed.wait_timeout(events, left).unwrap().0;
        }
        events.clone()
    }

    fn videos(events: &[Event]) -> Vec<(u64, u8)> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Video {
                    timestamp_ns, luma, ..
                } => Some((*timestamp_ns, *luma)),
                _ => None,
            })
            .collect()
    }
}

impl FrameSink for Recorder {
    fn video(
        &self,
        frame: &FrameRef<'_>,
        timestamp_ns: u64,
        color: &ColorInfo,
        _transfer: proto::Transfer,
    ) {
        let luma = frame.planes()[0].data[0];
        let end_luma = frame.planes()[0].data[frame.width() as usize - 1];
        let alpha = (frame.format() == PixelFormat::I40a).then(|| {
            let plane = &frame.planes()[3];
            let last = (frame.height() as usize - 1) * plane.linesize + frame.width() as usize - 1;
            (plane.data[0], plane.data[last])
        });
        self.push(Event::Video {
            timestamp_ns,
            width: frame.width(),
            height: frame.height(),
            luma,
            end_luma,
            format: frame.format(),
            full_range: color.full_range,
            alpha,
        });
    }
    fn audio(&self, audio: &AudioFrame<'_>) {
        self.push(Event::Audio {
            timestamp_ns: audio.timestamp_ns,
            sample_rate: audio.sample_rate,
            channels: audio.channels,
            frames: audio.frames,
            data: audio.data.to_vec(),
        });
    }
    fn audio_timing(&self, timing: proto::AudioTiming) {
        self.push(Event::AudioTiming(timing));
    }
    fn clear(&self) {
        self.push(Event::Clear);
    }
    fn status(&self, status: &Status) {
        self.push(Event::Status(status.clone()));
    }
}

fn color() -> ColorInfo {
    ColorInfo {
        matrix: [0.5; 16],
        range_min: [0.0; 3],
        range_max: [1.0; 3],
        full_range: true,
    }
}

fn sender(discovery: &Discovery, name: &str) -> Sender {
    paired_sender(discovery, name, None)
}

fn paired_sender(discovery: &Discovery, name: &str, pairing: Option<PairingCode>) -> Sender {
    Sender::start(
        SenderConfig {
            id: format!("test-sender-{name}"),
            name: name.into(),
            port: 0,
            bind: None,
            pairing,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 0b11,
            tile_tolerance: Default::default(),
        },
        discovery,
        |_| {},
    )
    .expect("sender starts")
}

/// The audio track test receivers play.
const AUDIO_TRACK: u8 = 0;
/// How long test receivers hold their last frame: long enough that no
/// test sees a clear unless it asks for one.
const HOLD: Duration = Duration::from_secs(60);

fn receiver(discovery: &Arc<Discovery>, port: u16, sink: Arc<Recorder>) -> Receiver {
    paired_receiver(discovery, port, sink, None)
}

fn paired_receiver(
    discovery: &Arc<Discovery>,
    port: u16,
    sink: Arc<Recorder>,
    pairing: Option<PairingCode>,
) -> Receiver {
    Receiver::start(
        ReceiverConfig {
            id: "test-receiver".into(),
            name: "test receiver".into(),
            target: Target::Manual(format!("127.0.0.1:{port}")),
            bind: None,
            pairing,
            video: true,
            audio: engine::AudioWanted::Track(AUDIO_TRACK),
            hold: HOLD,
        },
        sink,
        discovery.clone(),
    )
    .expect("receiver starts")
}

/// Waits until the sender counts `sinks.len()` receivers and every receiver
/// has synced its clock (it reports Connected only then).
fn wait_connected(sender: &Sender, sinks: &[&Recorder]) {
    let deadline = Instant::now() + WAIT;
    while sender.receiver_count() < sinks.len() {
        assert!(Instant::now() < deadline, "receivers never connected");
        std::thread::sleep(Duration::from_millis(10));
    }
    for sink in sinks {
        sink.wait_for("Connected", |e| {
            e.iter()
                .any(|e| matches!(e, Event::Status(Status::Connected { .. })))
        });
    }
}

/// Waits until a just-connected receiver's estimate of the sender's clock
/// is within half a millisecond of the truth: zero, in one process.
/// `started` is when the receiver started. The estimate starts from the
/// clock exchange made while connecting, off by up to half its round trip,
/// which a loaded machine can stall for milliseconds on one leg. It then
/// moves toward the fastest exchange at 20 ms a second (`proto::clock`), so
/// this waits for an exchange under 1 ms in the receiver's reports and for
/// the time that move takes.
fn wait_clock_settled(sender: &Sender, started: Instant) {
    let connected = Instant::now();
    // The first exchange's round trip plus the fastest's, at most: the
    // first was made while connecting.
    let round_trips = connected - started + Duration::from_millis(1);
    let deadline = connected + WAIT;
    while !sender
        .receivers()
        .first()
        .and_then(|r| r.report)
        .is_some_and(|r| r.rtt_min_us <= 1_000)
    {
        assert!(Instant::now() < deadline, "no clock exchange under 1 ms");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Their estimates differ by at most half of that, and moving half of it
    // at 20 ms a second takes 25 times as long.
    let settled = connected + round_trips * 25;
    std::thread::sleep(settled.saturating_duration_since(Instant::now()));
}

const MS: u64 = 1_000_000;

/// A flat grey 64×48 I420 frame whose luma encodes `n`.
fn push_frame(sender: &Sender, n: u8, timestamp_ns: u64) {
    let (w, h) = (64usize, 48usize);
    let y = vec![n; w * h];
    let uv = vec![128u8; (w / 2) * (h / 2)];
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
    sender.push_video(&frame, timestamp_ns, &color());
}

#[test]
fn queued_frames_keep_their_own_colour_range() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "colour change");
    let sink = Arc::new(Recorder::default());
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    let uv = vec![128; 640 * 180];
    let dark = vec![40; 640 * 360];
    let bright = vec![200; 640 * 360];
    for _ in 0..12 {
        // Queue the next format while the previous frame is encoding.
        for (y, full_range) in [(&dark, false), (&bright, true)] {
            let frame = FrameRef::new(
                PixelFormat::Nv12,
                640,
                360,
                &[
                    Plane {
                        data: y,
                        linesize: 640,
                    },
                    Plane {
                        data: &uv,
                        linesize: 640,
                    },
                ],
            )
            .unwrap();
            sender.push_video(
                &frame,
                engine::clock::now(),
                &ColorInfo {
                    full_range,
                    ..color()
                },
            );
        }
        std::thread::sleep(Duration::from_millis(12));
    }
    let events = sink.wait_for("both brightnesses", |events| {
        let shown = Recorder::videos(events);
        shown.iter().any(|&(_, y)| y < 100) && shown.iter().any(|&(_, y)| y > 100)
    });
    for e in events {
        if let Event::Video {
            luma, full_range, ..
        } = e
        {
            assert_eq!(luma > 100, full_range, "wrong colour range on luma {luma}");
        }
    }
}

#[test]
fn frames_arrive_in_capture_order_with_their_timestamps() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "order");
    let sink = Arc::new(Recorder::default());
    let started = Instant::now();
    let receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    wait_clock_settled(&sender, started);

    // Realistic capture times, from now on; the receiver maps them through
    // its estimate of the clock offset, now within half a millisecond of
    // zero. A fixed time would be in the past once the process is a few
    // seconds old, and a receiver behind under load drops late frames.
    let start = engine::clock::now();
    let timestamp = |i: u64| start + i * 16_666_667;
    for i in 0..40u8 {
        push_frame(&sender, 50 + i * 4, timestamp(u64::from(i)));
        std::thread::sleep(Duration::from_millis(2));
    }
    // A runner with few cores has a small encoder pool, which drops frames by
    // design, and at 500 frames a second a receiver may finish a frame after
    // the next one and drop it rather than show it late. The ones shown
    // must still be in order and intact.
    let sent = 40 - sender.dropped_frames() as usize;
    assert!(sent > 0, "every frame was dropped");
    let events = sink.wait_for("most frames not dropped", |e| {
        Recorder::videos(e).len() * 4 >= sent * 3
    });
    // Let the rest arrive, if they will.
    let mut shown = Recorder::videos(&events).len();
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let now = Recorder::videos(&sink.wait_for("nothing", |_| true)).len();
        if now == shown || now >= sent {
            break;
        }
        shown = now;
    }
    let videos = Recorder::videos(&sink.wait_for("nothing", |_| true));
    assert!(videos.len() <= sent, "more frames than sent: {videos:?}");
    let receiver_dropped = receiver.stats().map_or(0, |s| s.dropped_frames) as usize;
    assert!(
        videos.len() == sent || receiver_dropped > 0,
        "{} of {sent} frames shown, none counted dropped",
        videos.len()
    );
    assert!(
        videos.windows(2).all(|w| w[0].0 < w[1].0),
        "out of order: {videos:?}"
    );
    for (timestamp_ns, luma) in &videos {
        let i = (timestamp_ns + 8 * MS - start) / 16_666_667;
        assert!(
            timestamp_ns.abs_diff(timestamp(i)) < MS,
            "frame {i}: timestamp {timestamp_ns} not within 1 ms of {}",
            timestamp(i)
        );
        let want = 50 + i as i32 * 4;
        assert!(
            (i32::from(*luma) - want).abs() <= 2,
            "frame {i}: luma {luma}, want {want}"
        );
    }
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Video {
            width: 64,
            height: 48,
            ..
        }
    )));
}

#[test]
fn audio_arrives_unchanged() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "audio");
    let sink = Arc::new(Recorder::default());
    let started = Instant::now();
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    wait_clock_settled(&sender, started);

    let left: Vec<f32> = (0..480).map(|i| i as f32 / 480.0).collect();
    let right: Vec<f32> = (0..480).map(|i| -(i as f32) / 480.0).collect();
    sender.push_audio(0, &[&left, &right], 480, 48_000, 7_000_000_000);

    let events = sink.wait_for("audio", |e| {
        e.iter().any(|e| matches!(e, Event::Audio { .. }))
    });
    let audio = events
        .iter()
        .find_map(|e| match e {
            Event::Audio {
                timestamp_ns,
                sample_rate: 48_000,
                channels,
                frames,
                data,
            } => Some((*timestamp_ns, *channels, *frames, data.clone())),
            _ => None,
        })
        .unwrap();
    let expected: Vec<u8> = left
        .iter()
        .chain(&right)
        .flat_map(|s| s.to_le_bytes())
        .collect();
    assert!(
        audio.0.abs_diff(7_000_000_000) < MS,
        "timestamp {}",
        audio.0
    );
    assert_eq!((audio.1, audio.2, &audio.3), (2, 480, &expected));
}

#[test]
fn live_audio_device_changes_preserve_silence_rate_channels_and_packet_size() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "device-switch");
    let sink = Arc::new(Recorder::default());
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    let mut stamp = engine::clock::now();
    for (i, (rate, frames, channels, level)) in [
        (48000, 1024, 2, 0.25f32),
        (44100, 441, 1, 0.0),
        (44100, 882, 1, -0.5),
        (96000, 2048, 2, 0.75),
        (48000, 256, 2, 0.0),
        (48000, 800, 2, -0.25),
    ]
    .into_iter()
    .enumerate()
    {
        let left = vec![level; frames];
        let right = vec![-level; frames];
        let planes = &[left.as_slice(), right.as_slice()][..channels];
        sender.push_audio(0, planes, frames as u32, rate, stamp);
        stamp += frames as u64 * 1_000_000_000 / u64::from(rate);
        let events = sink.wait_for("next audio format", |e| {
            e.iter()
                .filter(|e| matches!(e, Event::Audio { .. }))
                .count()
                > i
        });
        let Some(Event::Audio {
            sample_rate,
            channels: count,
            frames: size,
            data,
            ..
        }) = events
            .iter()
            .filter(|e| matches!(e, Event::Audio { .. }))
            .nth(i)
        else {
            unreachable!()
        };
        assert_eq!(
            (*sample_rate, *count, *size),
            (rate, channels as u16, frames as u32)
        );
        assert!(
            data.iter().copied().eq(planes
                .iter()
                .flat_map(|p| p.iter().flat_map(|x| x.to_le_bytes())))
        );
    }
}

#[test]
fn every_receiver_gets_every_frame() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "fanout");
    let sinks: Vec<Arc<Recorder>> = (0..2).map(|_| Arc::new(Recorder::default())).collect();
    let _receivers: Vec<Receiver> = sinks
        .iter()
        .map(|s| receiver(&discovery, sender.port(), s.clone()))
        .collect();
    wait_connected(&sender, &[&sinks[0], &sinks[1]]);

    // One frame at a time, so a small encoder pool never drops one.
    for i in 0..10usize {
        push_frame(&sender, 100, 5_000_000_000 + i as u64 * 16 * MS);
        for sink in &sinks {
            sink.wait_for("the frame", |e| Recorder::videos(e).len() > i);
        }
    }
    for sink in &sinks {
        let events = sink.wait_for("10 frames", |e| Recorder::videos(e).len() >= 10);
        assert_eq!(Recorder::videos(&events).len(), 10);
    }
}

/// A flat grey 64×48 frame filled in place, as Faster Frame Capture fills
/// one: packed BGRX whose every channel is `n`, so its JFIF luma is `n`.
fn fill_owned(frame: &mut OwnedFrame, n: u8) {
    let (pixels, linesize) = frame
        .packed_mut(PixelFormat::BgrxJfif, 64, 48)
        .expect("a packed format");
    assert!(linesize >= 64 * 4);
    pixels.fill(n);
}

#[test]
fn frames_pushed_without_a_copy_arrive_and_the_caller_gets_a_spare() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "owned");
    let mut frame = OwnedFrame::new();

    // No receiver takes video yet: the frame stays with the caller.
    fill_owned(&mut frame, 30);
    sender.push_owned_video(&mut frame, 5_000_000_000, &color());
    assert!(frame.as_frame_ref().is_some(), "an untaken frame was lost");

    let sink = Arc::new(Recorder::default());
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    // One frame at a time, so a small encoder pool never drops one.
    for i in 0..10usize {
        fill_owned(&mut frame, 40 + i as u8 * 10);
        let before = frame.plane(0).map(|p| p.data.as_ptr());
        sender.push_owned_video(&mut frame, 5_000_000_000 + i as u64 * 16 * MS, &color());
        assert_ne!(
            frame.plane(0).map(|p| p.data.as_ptr()),
            before,
            "frame {i} was not taken"
        );
        sink.wait_for("the frame", |e| Recorder::videos(e).len() > i);
    }
    let videos = Recorder::videos(&sink.wait_for("10 frames", |e| Recorder::videos(e).len() >= 10));
    for (i, (_, luma)) in videos.iter().enumerate() {
        let want = 40 + i as i32 * 10;
        assert!(
            (i32::from(*luma) - want).abs() <= 2,
            "frame {i}: luma {luma}, want {want}"
        );
    }
}

/// A `width`×`height` frame of noise: slow to code when large.
fn noise_frame(width: u32, height: u32) -> OwnedFrame {
    let mut state = 0x9E37_79B9u32;
    let mut frame = OwnedFrame::new();
    let (pixels, _) = frame
        .packed_mut(PixelFormat::BgrxJfif, width, height)
        .expect("a packed format");
    for chunk in pixels.chunks_mut(4) {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    frame
}

/// Pushes `frames` back to back; returns how many the sender dropped.
fn burst(sender: &Sender, frames: &mut [OwnedFrame]) -> u64 {
    let before = sender.dropped_frames();
    let start = engine::clock::now();
    for (i, frame) in frames.iter_mut().enumerate() {
        sender.push_owned_video(frame, start + i as u64 * 16_666_667, &color());
    }
    sender.dropped_frames() - before
}

/// Pushes twelve frames back to back, one that takes long to code and
/// eleven small ones behind it, and returns how many the sender dropped: 8
/// where it holds four. That takes all twelve to be pushed before the
/// first is coded, and pushing wakes the encoder: a busy machine may set
/// the pushing thread aside for it (CI's Windows runner coded each of
/// twelve frames before the next was pushed). A burst that took a
/// millisecond or more is tried again once the frames it left in flight
/// have arrived on `stream`. None when five in a row went like that: the
/// machine cannot show the limit.
fn dropped_in_a_burst(sender: &Sender, stream: &mut TcpStream) -> Option<u64> {
    for _ in 0..5 {
        let mut frames = vec![noise_frame(3840, 2160)];
        frames.extend((0..11).map(|_| noise_frame(64, 64)));
        let started = Instant::now();
        let dropped = burst(sender, &mut frames);
        if started.elapsed() < Duration::from_millis(1) {
            return Some(dropped);
        }
        let taken = frames.len() - dropped as usize;
        assert_eq!(read_video(stream, taken, WAIT).len(), taken);
        // The encoder returns a frame to the pool after its last part.
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// The sender holds four frames (one coding, three waiting) and drops new
/// ones beyond that; it keeps one more only while it codes frames in tiles,
/// for the frame the next is compared with.
#[test]
fn a_burst_of_frames_fills_four_frames_and_one_more_only_for_tiles() {
    let _cores = busy_cores();
    let discovery = Arc::new(Discovery::new().unwrap());
    let strips = sender(&discovery, "frames-in-flight");
    let mut codecs = released_receiver_codecs();
    codecs.push(Codec::JpegStrips);
    let mut stream = hand_receiver(&strips, codecs);
    // Once a frame went out, the receiver surely counts as taking video.
    let mut first = [noise_frame(1920, 1080)];
    assert_eq!(burst(&strips, &mut first), 0);
    assert_eq!(read_video(&mut stream, 1, WAIT).len(), 1);
    assert_eq!(dropped_in_a_burst(&strips, &mut stream).unwrap_or(8), 8);

    let discovery = Arc::new(Discovery::new().unwrap());
    let tiled = sender(&discovery, "frames-in-flight-tiles");
    let mut tiles = hand_receiver(&tiled, tile_codecs());
    let mut first = [noise_frame(1920, 1080)];
    assert_eq!(burst(&tiled, &mut first), 0);
    read_tiles(&mut tiles, 1);
    // The encoder holds the first frame now, and takes four more.
    assert_eq!(dropped_in_a_burst(&tiled, &mut tiles).unwrap_or(8), 8);
}

fn held_receiver(
    discovery: &Arc<Discovery>,
    port: u16,
    sink: Arc<Recorder>,
    hold: Duration,
) -> Receiver {
    Receiver::start(
        ReceiverConfig {
            id: "held".into(),
            name: "held receiver".into(),
            target: Target::Manual(format!("127.0.0.1:{port}")),
            bind: None,
            pairing: None,
            video: true,
            audio: engine::AudioWanted::Track(AUDIO_TRACK),
            hold,
        },
        sink,
        discovery.clone(),
    )
    .expect("receiver starts")
}

/// A sender on a fixed port, so a restarted one is found where the old
/// one was.
fn sender_on(discovery: &Discovery, name: &str, port: u16) -> Sender {
    Sender::start(
        SenderConfig {
            id: format!("test-sender-{name}"),
            name: name.into(),
            port,
            bind: None,
            pairing: None,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 0,
            tile_tolerance: Default::default(),
        },
        discovery,
        |_| {},
    )
    .expect("sender starts")
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn clears(events: &[Event]) -> usize {
    events.iter().filter(|e| **e == Event::Clear).count()
}

fn disconnected(events: &[Event]) -> bool {
    events
        .iter()
        .any(|e| matches!(e, Event::Status(Status::Disconnected(_))))
}

#[test]
fn stopping_the_sender_with_no_hold_blanks_the_receiver_and_both_stop_promptly() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "stop");
    let sink = Arc::new(Recorder::default());
    let receiver = held_receiver(&discovery, sender.port(), sink.clone(), Duration::ZERO);
    wait_connected(&sender, &[&sink]);
    push_frame(&sender, 100, 5_000_000_000);
    sink.wait_for("a frame", |e| !Recorder::videos(e).is_empty());

    let started = Instant::now();
    drop(sender);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "sender drop took {:?}",
        started.elapsed()
    );

    sink.wait_for("clear and disconnected", |e| {
        e.contains(&Event::Clear) && disconnected(e)
    });

    let started = Instant::now();
    drop(receiver);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "receiver drop took {:?}",
        started.elapsed()
    );
}

#[test]
fn a_sender_back_within_the_hold_replaces_the_frame_without_a_blank() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let port = free_port();
    let sender = sender_on(&discovery, "back", port);
    let sink = Arc::new(Recorder::default());
    let _receiver = held_receiver(&discovery, port, sink.clone(), Duration::from_secs(5));
    wait_connected(&sender, &[&sink]);
    push_frame(&sender, 100, 5_000_000_000);
    sink.wait_for("a frame", |e| !Recorder::videos(e).is_empty());

    drop(sender);
    sink.wait_for("disconnected", disconnected);
    // A sender restarting for a new setting takes a moment to come back.
    std::thread::sleep(Duration::from_millis(600));
    let restarted = Instant::now();
    let sender = sender_on(&discovery, "back", port);
    while sender.receiver_count() == 0 {
        assert!(restarted.elapsed() < WAIT, "never reconnected");
        std::thread::sleep(Duration::from_millis(10));
    }
    let reconnected = restarted.elapsed();
    // Retried every 200 ms after a streamed connection, not every second.
    assert!(
        reconnected < Duration::from_millis(800),
        "reconnected after {reconnected:?}"
    );
    std::thread::sleep(Duration::from_millis(200));
    push_frame(&sender, 200, 6_000_000_000);
    let events = sink.wait_for("the new sender's frame", |e| {
        Recorder::videos(e).iter().any(|&(_, luma)| luma == 200)
    });
    assert_eq!(clears(&events), 0, "blanked: {events:?}");
}

#[test]
fn a_sender_gone_longer_than_the_hold_is_cleared_once() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "gone");
    let sink = Arc::new(Recorder::default());
    let hold = Duration::from_millis(400);
    let _receiver = held_receiver(&discovery, sender.port(), sink.clone(), hold);
    wait_connected(&sender, &[&sink]);
    push_frame(&sender, 100, 5_000_000_000);
    sink.wait_for("a frame", |e| !Recorder::videos(e).is_empty());

    drop(sender);
    sink.wait_for("disconnected", disconnected);
    let gone = Instant::now();
    assert_eq!(clears(&sink.wait_for("nothing", |_| true)), 0);
    sink.wait_for("clear", |e| clears(e) > 0);
    let held = gone.elapsed();
    assert!(
        held >= hold - Duration::from_millis(50) && held < hold + Duration::from_millis(400),
        "cleared after {held:?}"
    );
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(clears(&sink.wait_for("nothing", |_| true)), 1);
}

#[test]
fn dropping_a_receiver_keeps_its_picture() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "keep");
    let sink = Arc::new(Recorder::default());
    let receiver = held_receiver(&discovery, sender.port(), sink.clone(), Duration::ZERO);
    wait_connected(&sender, &[&sink]);
    push_frame(&sender, 100, 5_000_000_000);
    let before = clears(&sink.wait_for("a frame", |e| !Recorder::videos(e).is_empty()));
    drop(receiver);
    // Even with no hold, which cleared once before the first frame.
    assert_eq!(clears(&sink.wait_for("nothing", |_| true)), before);
}

#[test]
fn a_receiver_that_never_connects_clears_after_its_hold() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sink = Arc::new(Recorder::default());
    let _receiver = held_receiver(
        &discovery,
        free_port(),
        sink.clone(),
        Duration::from_millis(300),
    );
    sink.wait_for("clear", |e| clears(e) == 1);
}

#[test]
fn a_receiver_with_no_sender_stops_promptly() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sink = Arc::new(Recorder::default());
    let receiver = Receiver::start(
        ReceiverConfig {
            id: "lonely".into(),
            name: "lonely".into(),
            target: Target::Discovered {
                id: "no-such-sender".into(),
                remembered: None,
            },
            bind: None,
            pairing: None,
            video: true,
            audio: engine::AudioWanted::Track(AUDIO_TRACK),
            hold: HOLD,
        },
        sink.clone(),
        discovery,
    )
    .unwrap();
    sink.wait_for("searching", |e| {
        e.contains(&Event::Status(Status::Searching))
    });

    let started = Instant::now();
    drop(receiver);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "receiver drop took {:?}",
        started.elapsed()
    );
}

#[test]
fn a_receiver_speaking_another_protocol_is_refused() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "mismatch");
    let mut stream = TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    proto::write_message(
        &mut stream,
        &Message::Hello(Hello {
            protocol: proto::PROTOCOL_VERSION + 1,
            plugin_version: "future".into(),
            id: "future".into(),
            name: "future".into(),
            codecs: vec![Codec::Jpeg],
            auth: proto::announce::Auth::Open,
        }),
    )
    .unwrap();
    stream.flush().unwrap();

    match proto::read_message(&mut stream).unwrap() {
        Some(Message::Bye(bye)) => assert_eq!(bye.reason, ByeReason::ProtocolMismatch),
        other => panic!("expected Bye, got {other:?}"),
    }
    assert_eq!(sender.receiver_count(), 0);
}

#[test]
fn a_receiver_stuck_in_the_handshake_does_not_delay_sender_shutdown() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "stuck");
    let mut stream = TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    // A Hello header trickled one byte at a time, each inside the read
    // timeout, so the handshake never completes or times out by itself.
    let trickle = std::thread::spawn(move || {
        for _ in 0..8 {
            if stream.write_all(&[1]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    std::thread::sleep(Duration::from_millis(1200));

    let started = Instant::now();
    drop(sender);
    let _ = trickle.join();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "sender drop took {:?}",
        started.elapsed()
    );
}

#[test]
fn a_manual_address_that_is_not_an_ip_is_reported() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sink = Arc::new(Recorder::default());
    let _receiver = Receiver::start(
        ReceiverConfig {
            id: "named".into(),
            name: "named".into(),
            target: Target::Manual("studio.example:7000".into()),
            bind: None,
            pairing: None,
            video: true,
            audio: engine::AudioWanted::Track(AUDIO_TRACK),
            hold: HOLD,
        },
        sink.clone(),
        discovery,
    )
    .unwrap();
    sink.wait_for("an address error", |e| {
        e.iter().any(
            |e| matches!(e, Event::Status(Status::Disconnected(r)) if r.contains("IP address")),
        )
    });
}

#[test]
fn the_receiver_reports_latency_and_rates_and_the_sender_lists_it() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "stats");
    let sink = Arc::new(Recorder::default());
    let receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    assert_eq!(receiver.stats(), None, "no stats before the first frame");

    for i in 0..10usize {
        // Captured now, so latency is what the pipeline adds.
        push_frame(&sender, 100, engine::clock::now());
        sink.wait_for("the frame", |e| Recorder::videos(e).len() > i);
    }

    let stats = receiver.stats().expect("stats after frames");
    assert!(stats.fps_out >= 1.0, "{stats:?}");
    assert!(stats.fps_in >= 1.0, "{stats:?}");
    assert!(stats.latency_p50_ms < 1_000.0, "{stats:?}");
    assert!(stats.rtt_ms.is_some(), "{stats:?}");
    assert!(!stats.summary().is_empty());

    let receivers = sender.receivers();
    assert_eq!(receivers.len(), 1);
    assert_eq!(receivers[0].name, "test receiver");

    // Reports go out between pings, twice a second, and count the frames
    // since the one before and their transit: frames keep coming, so
    // whichever report is the latest has some.
    let deadline = Instant::now() + WAIT;
    let report = loop {
        push_frame(&sender, 100, engine::clock::now());
        let report = sender.receivers()[0].report;
        if let Some(report) = report.filter(|r| r.frames > 0 && r.rtt_min_us > 0) {
            break report;
        }
        assert!(
            Instant::now() < deadline,
            "no report with frames: {report:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(report.rtt_min_us <= report.rtt_us, "{report:?}");
    // Not that the transit is above zero: in one process it is less than
    // the clock estimate may be off by, and then reads as 0.
    assert!(report.transit_p90_us < 1_000_000, "{report:?}");
    assert!(
        report.transit_floor_us <= report.transit_p50_us,
        "{report:?}"
    );
    assert_eq!(report.dropped, 0, "{report:?}");
}

#[test]
fn a_sender_bound_to_one_address_is_unreachable_on_others() {
    let Some(lan) = engine::interfaces().into_iter().find(|i| i.ip.is_ipv4()) else {
        eprintln!("no non-loopback IPv4 interface; skipping");
        return;
    };
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = Sender::start(
        SenderConfig {
            id: "bound".into(),
            name: "bound".into(),
            port: 0,
            bind: Some("127.0.0.1".parse().unwrap()),
            pairing: None,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 0b11,
            tile_tolerance: Default::default(),
        },
        &discovery,
        |_| {},
    )
    .unwrap();
    let port = sender.port();
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok());
    let other = std::net::SocketAddr::new(lan.ip, port);
    assert!(
        TcpStream::connect_timeout(&other, Duration::from_secs(1)).is_err(),
        "reachable on {} ({})",
        lan.ip,
        lan.name
    );
}

/// macOS gives ports out in order, and gave a sender that bound `[::]:0` the
/// next one whatever listened there over IPv4: with other programs'
/// listeners on the next ports the sender shared a port with one of them,
/// which got its IPv4 receivers. This tests the sender only where ports
/// come in order; elsewhere the listeners are not where its port will be.
#[test]
fn an_automatic_port_is_not_one_another_program_listens_on() {
    let next = free_port();
    let others: Vec<std::net::TcpListener> = (1..=64)
        .filter_map(|i| std::net::TcpListener::bind(("127.0.0.1", next.checked_add(i)?)).ok())
        .collect();
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "auto-port");
    assert!(
        others
            .iter()
            .all(|other| other.local_addr().unwrap().port() != sender.port()),
        "the sender shares port {} with another listener",
        sender.port()
    );
    // What that is for: a receiver over IPv4 reaches the sender, not them.
    hand_receiver(&sender, released_receiver_codecs());
}

#[test]
fn a_receiver_connects_from_the_address_it_is_bound_to() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "from");
    let sink = Arc::new(Recorder::default());
    let _receiver = Receiver::start(
        ReceiverConfig {
            id: "from".into(),
            name: "from".into(),
            target: Target::Manual(format!("127.0.0.1:{}", sender.port())),
            bind: Some("127.0.0.1".parse().unwrap()),
            pairing: None,
            video: true,
            audio: engine::AudioWanted::Track(AUDIO_TRACK),
            hold: HOLD,
        },
        sink.clone(),
        discovery.clone(),
    )
    .unwrap();
    wait_connected(&sender, &[&sink]);
    let receivers = sender.receivers();
    assert_eq!(receivers[0].addr.ip().to_string(), "127.0.0.1");
}

#[test]
fn a_receiver_reaches_the_sender_over_ipv6() {
    if std::net::TcpListener::bind("[::1]:0").is_err() {
        eprintln!("no IPv6 loopback; skipping");
        return;
    }
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "six");
    let sink = Arc::new(Recorder::default());
    let _receiver = Receiver::start(
        ReceiverConfig {
            id: "six".into(),
            name: "six".into(),
            target: Target::Manual(format!("[::1]:{}", sender.port())),
            bind: None,
            pairing: None,
            video: true,
            audio: engine::AudioWanted::Track(AUDIO_TRACK),
            hold: HOLD,
        },
        sink.clone(),
        discovery.clone(),
    )
    .unwrap();
    wait_connected(&sender, &[&sink]);
    assert_eq!(sender.receivers()[0].addr.ip().to_string(), "::1");
    push_frame(&sender, 100, engine::clock::now());
    sink.wait_for("the frame", |e| !Recorder::videos(e).is_empty());
}

fn code() -> PairingCode {
    PairingCode::generate().unwrap()
}

#[test]
fn a_paired_receiver_gets_encrypted_frames() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let pairing = code();
    let sender = paired_sender(&discovery, "paired", Some(pairing));
    let sink = Arc::new(Recorder::default());
    let _receiver = paired_receiver(&discovery, sender.port(), sink.clone(), Some(pairing));
    wait_connected(&sender, &[&sink]);
    // Each end knows the version of the other.
    let ours = engine::Version::ours();
    assert!(ours.is_some());
    assert_eq!(sender.receivers()[0].version, ours);
    let events = sink.wait_for("nothing", |_| true);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Status(Status::Connected { version, .. }) if *version == ours
    )));
    sink.wait_for("an encrypted connection", |e| {
        e.iter().any(|e| {
            matches!(
                e,
                Event::Status(Status::Connected {
                    encrypted: true,
                    ..
                })
            )
        })
    });
    push_frame(&sender, 100, engine::clock::now());
    sink.wait_for("the frame", |e| !Recorder::videos(e).is_empty());
}

#[test]
fn a_receiver_without_the_code_is_asked_for_it_and_never_connects() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = paired_sender(&discovery, "needs-code", Some(code()));
    let sink = Arc::new(Recorder::default());
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    sink.wait_for("a pairing prompt", |e| {
        e.iter().any(|e| {
            matches!(
                e,
                Event::Status(Status::PairingRequired {
                    rejected: false,
                    ..
                })
            )
        })
    });
    assert_eq!(sender.receiver_count(), 0);
}

#[test]
fn a_wrong_code_is_reported_as_rejected() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = paired_sender(&discovery, "wrong-code", Some(code()));
    let sink = Arc::new(Recorder::default());
    let _receiver = paired_receiver(&discovery, sender.port(), sink.clone(), Some(code()));
    sink.wait_for("a rejection", |e| {
        e.iter().any(|e| {
            matches!(
                e,
                Event::Status(Status::PairingRequired { rejected: true, .. })
            )
        })
    });
    assert_eq!(sender.receiver_count(), 0);
}

#[test]
fn a_paired_receiver_refuses_an_unencrypted_sender() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "downgraded");
    let sink = Arc::new(Recorder::default());
    let _receiver = paired_receiver(&discovery, sender.port(), sink.clone(), Some(code()));
    let events = sink.wait_for("a refusal", |e| {
        e.iter().any(|e| {
            matches!(e, Event::Status(Status::Disconnected(reason)) if reason.contains("unencrypted"))
        })
    });
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::Status(Status::Connected { .. }))),
        "connected to an unencrypted sender"
    );
}

#[test]
fn a_peer_counts_as_a_receiver_only_after_its_first_ping() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "ping-first");
    let mut stream = TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    proto::write_message(
        &mut stream,
        &Message::Hello(Hello {
            protocol: proto::PROTOCOL_VERSION,
            plugin_version: "test".into(),
            id: "raw".into(),
            name: "raw".into(),
            codecs: vec![Codec::Jpeg],
            auth: proto::announce::Auth::Open,
        }),
    )
    .unwrap();
    assert!(matches!(
        proto::read_message(&mut stream).unwrap(),
        Some(Message::Hello(_))
    ));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(sender.receiver_count(), 0, "registered before its Ping");

    proto::write_message(&mut stream, &Message::Ping(proto::Ping { t1: 1 })).unwrap();
    let deadline = Instant::now() + WAIT;
    while sender.receiver_count() == 0 {
        assert!(Instant::now() < deadline, "never registered after its Ping");
        std::thread::sleep(Duration::from_millis(10));
    }
    let answer = loop {
        match proto::read_message(&mut stream).unwrap() {
            Some(Message::Pong(pong)) => break pong,
            Some(_) => {}
            None => panic!("closed before answering the first Ping"),
        }
    };
    assert_eq!(answer.t1, 1);
}

/// Whether a read gave up waiting: `WouldBlock` on Unix, `TimedOut` on
/// Windows.
fn gave_up_waiting(e: &proto::ReadError) -> bool {
    matches!(
        e,
        proto::ReadError::Io(e) if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )
    )
}

/// A receiver pings twice a second, so a sender that has heard nothing from
/// one for five seconds ends its connection: the receiver hung, or the path
/// to it carries nothing. No sooner, and on every system: a sender on
/// Windows did after two seconds (the handshake's read timeout stayed on
/// the handle it read from), one elsewhere only once its writes backed up.
#[test]
fn a_sender_ends_the_connection_of_a_receiver_silent_for_five_seconds_and_keeps_one_that_pings() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "silent-receiver");
    // Taken before its only Ping: the five seconds start no earlier.
    let connecting = Instant::now();
    let mut silent = hand_receiver(&sender, vec![Codec::Jpeg]);
    let mut pinging = hand_receiver(&sender, vec![Codec::Jpeg]);
    let _pinger = Pinger::new(&pinging);
    let deadline = Instant::now() + WAIT;
    while sender.receiver_count() < 2 {
        assert!(Instant::now() < deadline, "the second never registered");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Nothing is pushed, so the sender's writes never back up: only what
    // it reads can end the connection. Its stats arrive every second
    // meanwhile, so the clock is read with each message too.
    let ended = loop {
        let read = proto::read_message(&mut silent);
        let waited = connecting.elapsed();
        match read {
            Ok(Some(_)) if waited < WAIT => {}
            Ok(None) => break waited,
            Err(e) if !gave_up_waiting(&e) => break waited,
            _ => panic!("the sender kept a receiver it had not heard from for {waited:?}"),
        }
    };
    eprintln!("the sender ended the silent receiver's connection after {ended:?}");
    assert!(
        ended >= Duration::from_millis(4900),
        "ended after {ended:?}, sooner than the 5 s a receiver may be silent"
    );
    assert_eq!(sender.receiver_count(), 1, "only the silent receiver goes");

    // The one that pings is past its five seconds too, and still answered.
    std::thread::sleep(Duration::from_millis(600));
    pinging
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut pongs = 0;
    loop {
        match proto::read_message(&mut pinging) {
            Ok(Some(Message::Pong(_))) => pongs += 1,
            Ok(Some(_)) => {}
            Ok(None) => panic!("the sender closed the connection of a receiver that pings"),
            Err(e) if gave_up_waiting(&e) => break,
            Err(e) => panic!("the connection of a receiver that pings ended: {e:?}"),
        }
    }
    assert!(pongs >= 8, "{pongs} pongs in more than five seconds");
    assert_eq!(sender.receiver_count(), 1);
}

/// A sender answers every ping, so a receiver that has had nothing from its
/// sender for five seconds gives the connection up and looks again. No
/// sooner: a receiver on Windows did after two seconds, for the same reason
/// as the sender above.
#[test]
fn a_receiver_gives_up_a_sender_silent_for_five_seconds_and_no_sooner() {
    let sink = Arc::new(Recorder::default());
    // Taken before the hand sender's last word, its first Pong: the five
    // seconds start no earlier.
    let connecting = Instant::now();
    // It says nothing more and leaves the connection open.
    let (stream, receiver, _) = hand_sender(&sink);
    let events = sink.wait_for("the receiver to give up", disconnected);
    let gave_up = connecting.elapsed();
    eprintln!("the receiver gave up its silent sender after {gave_up:?}");
    let why = events
        .iter()
        .find_map(|e| match e {
            Event::Status(Status::Disconnected(why)) => Some(why.clone()),
            _ => None,
        })
        .unwrap();
    assert!(why.contains("stopped answering"), "gave up because: {why}");
    assert!(
        gave_up >= Duration::from_millis(4900),
        "gave up after {gave_up:?}, sooner than the 5 s a sender may be silent"
    );
    drop(receiver);
    drop(stream);
}

/// (keyframe, access unit) pairs from fixtures/media (see its README): frame
/// `n` has luma `16 + 20n`, keyframes at 0 and 5.
fn fixture_packets(name: &str) -> Vec<(bool, Vec<u8>)> {
    let path = format!("{}/../../fixtures/media/{name}", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(path).unwrap();
    let mut out = Vec::new();
    let mut rest = &bytes[..];
    while !rest.is_empty() {
        let len = u32::from_le_bytes(rest[1..5].try_into().unwrap()) as usize;
        out.push((rest[0] == 1, rest[5..5 + len].to_vec()));
        rest = &rest[5 + len..];
    }
    out
}

fn hevc_available() -> bool {
    match engine::media::video::decoding_available() {
        Ok(()) => true,
        Err(_) if std::env::var_os("TELEPORT_REQUIRE_FFMPEG").is_some() => {
            panic!("FFmpeg 7 is required here")
        }
        Err(why) => {
            eprintln!("skipping: {why}");
            false
        }
    }
}

fn hevc_sender(discovery: &Discovery, name: &str) -> Sender {
    Sender::start(
        SenderConfig {
            id: format!("test-sender-{name}"),
            name: name.into(),
            port: 0,
            bind: None,
            pairing: None,
            codec: Codec::Hevc,
            quality: 90,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 0,
            tile_tolerance: Default::default(),
        },
        discovery,
        |_| {},
    )
    .expect("sender starts")
}

fn hevc_info() -> proto::VideoInfo {
    proto::VideoInfo {
        width: 128,
        height: 96,
        color: ColorInfo {
            matrix: [0.0; 16],
            range_min: [0.0; 3],
            range_max: [1.0; 3],
            full_range: false,
        },
        transfer: proto::Transfer::Sdr,
        extradata: Vec::new(),
    }
}

fn frame_number(luma: u8) -> usize {
    (usize::from(luma) + 10 - 16) / 20
}

#[test]
fn hevc_packets_arrive_decoded_in_order() {
    if !hevc_available() {
        return;
    }
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = hevc_sender(&discovery, "hevc");
    let sink = Arc::new(Recorder::default());
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    for (n, (key, packet)) in fixture_packets("hevc.packets").into_iter().enumerate() {
        sender.push_packet(&hevc_info(), &packet, key, engine::clock::now());
        sink.wait_for("the frame", |e| Recorder::videos(e).len() > n);
    }
    let lumas: Vec<usize> = Recorder::videos(&sink.wait_for("all", |_| true))
        .iter()
        .map(|&(_, luma)| frame_number(luma))
        .collect();
    assert_eq!(lumas, (0..10).collect::<Vec<_>>());
}

/// The HEVC parameter sets (VPS, SPS, PPS) of an Annex-B access unit, as an
/// access unit of their own: it decodes to no picture.
fn hevc_parameter_sets(access_unit: &[u8]) -> Vec<u8> {
    let mut starts = Vec::new();
    for i in 0..access_unit.len().saturating_sub(3) {
        if access_unit[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
        }
    }
    let mut out = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts
            .get(n + 1)
            .map_or(access_unit.len(), |&next| next - 3);
        let nal = &access_unit[start..end];
        if (32..=34).contains(&((nal[0] >> 1) & 0x3f)) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    assert!(!out.is_empty(), "the keyframe carries parameter sets");
    out
}

#[test]
fn a_packet_without_a_picture_is_not_counted_dropped() {
    if !hevc_available() {
        return;
    }
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = hevc_sender(&discovery, "no-picture");
    let sink = Arc::new(Recorder::default());
    let receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    let packets = fixture_packets("hevc.packets");
    let (key, first) = &packets[0];
    sender.push_packet(&hevc_info(), first, *key, engine::clock::now());
    sink.wait_for("the first frame", |e| !Recorder::videos(e).is_empty());
    // Parameter sets repeated mid-stream, as some encoders send them.
    let parameter_sets = hevc_parameter_sets(first);
    sender.push_packet(&hevc_info(), &parameter_sets, false, engine::clock::now());
    for (n, (key, packet)) in packets.iter().enumerate().skip(1) {
        sender.push_packet(&hevc_info(), packet, *key, engine::clock::now());
        sink.wait_for("the frame", |e| Recorder::videos(e).len() > n);
    }
    let dropped = receiver.stats().map_or(0, |s| s.dropped_frames);
    assert_eq!(dropped, 0, "every picture was shown");
}

#[test]
fn hevc_padding_is_absent_from_live_packets_and_late_join_replay() {
    let discovery = Discovery::new().unwrap();
    let sender = hevc_sender(&discovery, "hevc-filler");
    let mut live = hand_receiver(&sender, released_receiver_codecs());
    let key = [0, 0, 0, 1, 0x28, 1, 0xaf, 0x80];
    let slice = [0, 0, 1, 0x02, 1, 0xd0, 0x80];
    let mut padded = slice.to_vec();
    padded.extend_from_slice(&[0, 0, 1, 0x4c, 1, 255, 255, 128]);
    let t = engine::clock::now();
    sender.push_packet(&hevc_info(), &key, true, t);
    sender.push_packet(&hevc_info(), &padded, false, t + 16 * MS);
    let read = |stream: &mut TcpStream, replay: bool| {
        for (timestamp, keyframe, payload) in [
            (t, true, key.as_slice()),
            (t + 16 * MS, false, slice.as_slice()),
        ] {
            loop {
                match proto::read_message(stream).unwrap() {
                    Some(Message::Video(frame)) => {
                        assert_eq!(frame.timestamp_ns, timestamp);
                        assert_eq!(frame.keyframe, keyframe);
                        assert_eq!(frame.catch_up, replay);
                        assert_eq!(frame.data, payload);
                        break;
                    }
                    Some(_) => (),
                    None => panic!("missing video packet"),
                }
            }
        }
    };
    read(&mut live, false);
    let mut late = hand_receiver(&sender, released_receiver_codecs());
    read(&mut late, true);
}

#[test]
fn a_late_joiner_decodes_the_cached_group_and_shows_only_live_frames() {
    if !hevc_available() {
        return;
    }
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = hevc_sender(&discovery, "late");
    let packets = fixture_packets("hevc.packets");
    // Frames 0..=6 go out before anyone listens; the cache holds 5 and 6.
    for (key, packet) in &packets[..7] {
        sender.push_packet(&hevc_info(), packet, *key, engine::clock::now());
    }
    let sink = Arc::new(Recorder::default());
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    for (n, (key, packet)) in packets[7..].iter().enumerate() {
        sender.push_packet(&hevc_info(), packet, *key, engine::clock::now());
        sink.wait_for("a live frame", |e| Recorder::videos(e).len() > n);
    }
    let shown: Vec<usize> = Recorder::videos(&sink.wait_for("all", |_| true))
        .iter()
        .map(|&(_, luma)| frame_number(luma))
        .collect();
    assert_eq!(
        shown,
        [7, 8, 9],
        "P-frames after the cached keyframe decode; catch-up stays hidden"
    );
}

#[test]
fn a_receiver_that_cannot_decode_the_senders_codec_is_refused() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = hevc_sender(&discovery, "refuse");
    let mut stream = TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    proto::write_message(
        &mut stream,
        &Message::Hello(Hello {
            protocol: proto::PROTOCOL_VERSION,
            plugin_version: "test".into(),
            id: "jpeg-only".into(),
            name: "jpeg-only".into(),
            codecs: vec![Codec::Jpeg],
            auth: proto::announce::Auth::Open,
        }),
    )
    .unwrap();
    match proto::read_message(&mut stream).unwrap() {
        Some(Message::Bye(bye)) => assert_eq!(bye.reason, ByeReason::NoCommonCodec),
        other => panic!("expected Bye, got {other:?}"),
    }
}

fn track_receiver(
    discovery: &Arc<Discovery>,
    port: u16,
    sink: Arc<Recorder>,
    audio_track: u8,
) -> Receiver {
    Receiver::start(
        ReceiverConfig {
            id: format!("track-{audio_track}"),
            name: format!("track {audio_track}"),
            target: Target::Manual(format!("127.0.0.1:{port}")),
            bind: None,
            pairing: None,
            video: true,
            audio: engine::AudioWanted::Track(audio_track),
            hold: HOLD,
        },
        sink,
        discovery.clone(),
    )
    .expect("receiver starts")
}

/// The first sample of every audio packet the sink got.
fn first_samples(events: &[Event]) -> Vec<f32> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Audio { data, .. } => Some(f32::from_le_bytes(data[..4].try_into().unwrap())),
            _ => None,
        })
        .collect()
}

#[test]
fn a_receiver_plays_the_track_it_chose_or_the_senders_first() {
    let discovery = Arc::new(Discovery::new().unwrap());
    // Sends tracks 1 and 2 (indexes 0 and 1); track 3 is not sent.
    let sender = sender(&discovery, "tracks");
    let second = Arc::new(Recorder::default());
    let missing = Arc::new(Recorder::default());
    let _second = track_receiver(&discovery, sender.port(), second.clone(), 1);
    let _missing = track_receiver(&discovery, sender.port(), missing.clone(), 2);
    wait_connected(&sender, &[&second, &missing]);

    let now = engine::clock::now();
    for track in [0u8, 1, 2] {
        let samples = [f32::from(track) + 0.5; 4];
        sender.push_audio(track, &[&samples], 4, 48_000, now);
    }
    sender.push_audio(0, &[&[9.0; 4]], 4, 48_000, now + MS);
    let heard_second = first_samples(&second.wait_for("track 2's audio", |e| {
        e.iter()
            .filter(|e| matches!(e, Event::Audio { .. }))
            .count()
            >= 1
    }));
    let heard_missing = first_samples(&missing.wait_for("track 1's audio", |e| {
        e.iter()
            .filter(|e| matches!(e, Event::Audio { .. }))
            .count()
            >= 2
    }));
    assert_eq!(heard_second, [1.5], "the chosen track only");
    assert_eq!(
        heard_missing,
        [0.5, 9.0],
        "falls back to the lowest track sent"
    );
}

#[test]
fn playing_track_prefers_the_chosen_track_and_falls_back_to_the_lowest() {
    assert_eq!(engine::playing_track(1, 0b011), Some(1));
    assert_eq!(engine::playing_track(4, 0b110), Some(1));
    assert_eq!(engine::playing_track(9, 0b100), Some(2));
    assert_eq!(engine::playing_track(0, 0), None);
}

#[test]
fn transparency_arrives_and_opaque_frames_carry_none() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "alpha");
    let sink = Arc::new(Recorder::default());
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);

    let (w, h) = (64usize, 48usize);
    let y = vec![120u8; w * h];
    let uv = vec![128u8; (w / 2) * (h / 2)];
    // Transparent at the top left, opaque at the bottom right.
    let a: Vec<u8> = (0..h)
        .flat_map(|row| (0..w).map(move |x| (255 * (x + row) / (w + h - 2)) as u8))
        .collect();
    let opaque = vec![255u8; w * h];
    for alpha in [&a, &opaque] {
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
            Plane {
                data: alpha,
                linesize: w,
            },
        ];
        let frame = FrameRef::new(PixelFormat::I40a, w as u32, h as u32, &planes).unwrap();
        sender.push_video(&frame, engine::clock::now(), &color());
    }
    let events = sink.wait_for("two frames", |e| Recorder::videos(e).len() >= 2);
    let frames: Vec<(PixelFormat, Option<(u8, u8)>)> = events
        .iter()
        .filter_map(|e| match e {
            Event::Video { format, alpha, .. } => Some((*format, *alpha)),
            _ => None,
        })
        .collect();
    let (format, Some((first, last))) = frames[0] else {
        panic!("first frame lost its alpha: {frames:?}");
    };
    assert_eq!(format, PixelFormat::I40a);
    assert!(first < 8 && last > 247, "alpha {first}..{last}");
    assert_eq!(
        frames[1],
        (PixelFormat::I420, None),
        "an opaque frame sends no alpha"
    );
}

// ---- Frames in parts (proto::VideoPart) ----

/// The codecs a 1.1.x receiver lists in its Hello.
fn released_receiver_codecs() -> Vec<Codec> {
    vec![Codec::Hevc, Codec::H264, Codec::Jpeg]
}

/// A receiver written by hand that lists `codecs`, connected and counted by
/// the sender.
fn hand_receiver(sender: &Sender, codecs: Vec<Codec>) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    proto::write_message(
        &mut stream,
        &Message::Hello(Hello {
            protocol: proto::PROTOCOL_VERSION,
            plugin_version: "hand".into(),
            id: "hand".into(),
            name: "hand".into(),
            codecs,
            auth: proto::announce::Auth::Open,
        }),
    )
    .unwrap();
    assert!(matches!(
        proto::read_message(&mut stream).unwrap(),
        Some(Message::Hello(_))
    ));
    proto::write_message(&mut stream, &Message::Ping(proto::Ping { t1: 1 })).unwrap();
    let deadline = Instant::now() + WAIT;
    while sender.receiver_count() == 0 {
        assert!(Instant::now() < deadline, "never registered");
        std::thread::sleep(Duration::from_millis(10));
    }
    stream
}

/// How a frame reached a hand receiver.
#[derive(Debug)]
enum Arrival {
    Whole(Vec<u8>),
    /// Each part's index and last flag, and the parts joined.
    Parts(Vec<(u16, bool)>, Vec<u8>),
}

/// Reads video from `stream` until `frames` frames are complete or nothing
/// arrives for `quiet`, by timestamp, in arrival order.
fn read_video(stream: &mut TcpStream, frames: usize, quiet: Duration) -> Vec<(u64, Arrival)> {
    stream.set_read_timeout(Some(quiet)).unwrap();
    let mut arrived: Vec<(u64, Arrival)> = Vec::new();
    let complete = |a: &[(u64, Arrival)]| {
        a.iter()
            .filter(|(_, a)| match a {
                Arrival::Whole(_) => true,
                Arrival::Parts(parts, _) => parts.last().is_some_and(|p| p.1),
            })
            .count()
    };
    while complete(&arrived) < frames {
        match proto::read_message(stream) {
            Ok(Some(Message::Video(video))) => {
                arrived.push((video.timestamp_ns, Arrival::Whole(video.data)))
            }
            Ok(Some(Message::VideoPart(part))) => match arrived.last_mut() {
                Some((t, Arrival::Parts(parts, data))) if *t == part.timestamp_ns => {
                    parts.push((part.index, part.last));
                    data.extend(part.data);
                }
                _ => arrived.push((
                    part.timestamp_ns,
                    Arrival::Parts(vec![(part.index, part.last)], part.data),
                )),
            },
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    arrived
}

/// The luma at the first pixel of a JPEG.
fn first_luma(jpeg: &[u8]) -> u8 {
    let mut frame = engine::media::OwnedFrame::new();
    engine::media::jpeg::Decoder::new()
        .unwrap()
        .decode(jpeg, &mut frame)
        .unwrap();
    frame.plane(0).unwrap().data[0]
}

fn several_cores() -> bool {
    std::thread::available_parallelism().map_or(1, |n| n.get()) > 1
}

#[test]
fn a_receiver_that_takes_parts_gets_each_frame_in_parts_that_join_into_its_jpeg() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "parts");
    let mut codecs = released_receiver_codecs();
    codecs.push(Codec::JpegStrips);
    let mut stream = hand_receiver(&sender, codecs);

    for i in 0..5u8 {
        push_frame(&sender, 40 + 40 * i, engine::clock::now());
        std::thread::sleep(Duration::from_millis(20));
    }
    let arrived = read_video(&mut stream, 5, WAIT);
    assert_eq!(arrived.len(), 5, "{arrived:?}");
    for (i, (_, arrival)) in arrived.iter().enumerate() {
        let Arrival::Parts(parts, jpeg) = arrival else {
            panic!("frame {i} arrived whole");
        };
        let count = parts.len() as u16;
        let expected: Vec<_> = (0..count).map(|k| (k, k + 1 == count)).collect();
        assert_eq!(parts, &expected, "frame {i}: parts out of order");
        if several_cores() {
            assert!(count > 1, "frame {i} was not cut");
        }
        let luma = i32::from(first_luma(jpeg));
        assert!(
            (luma - (40 + 40 * i as i32)).abs() <= 2,
            "frame {i}: luma {luma}"
        );
    }
}

#[test]
fn a_receiver_as_released_gets_whole_frames() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "whole");
    let mut stream = hand_receiver(&sender, released_receiver_codecs());

    for i in 0..5u8 {
        push_frame(&sender, 40 + 40 * i, engine::clock::now());
        std::thread::sleep(Duration::from_millis(20));
    }
    let arrived = read_video(&mut stream, 5, WAIT);
    assert_eq!(arrived.len(), 5, "{arrived:?}");
    for (i, (_, arrival)) in arrived.iter().enumerate() {
        let Arrival::Whole(jpeg) = arrival else {
            panic!("frame {i} arrived in parts");
        };
        let luma = i32::from(first_luma(jpeg));
        assert!(
            (luma - (40 + 40 * i as i32)).abs() <= 2,
            "frame {i}: luma {luma}"
        );
    }
}

/// A 960×540 I420 frame of noise, so it codes large (about 1 MB): `seed`
/// varies it.
fn push_noise(sender: &Sender, seed: u32, timestamp_ns: u64) {
    let (w, h) = (960usize, 540usize);
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    let y: Vec<u8> = (0..w * h)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let uv = vec![128u8; (w / 2) * (h / 2)];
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
    sender.push_video(&frame, timestamp_ns, &color());
}

#[test]
fn a_receiver_that_falls_behind_loses_whole_frames_never_parts_of_one() {
    let _cores = busy_cores();
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "lagging-parts");
    let mut codecs = released_receiver_codecs();
    codecs.push(Codec::JpegStrips);
    let mut stream = hand_receiver(&sender, codecs);

    // Not reading: socket buffers fill (several MB on Linux), then the
    // sender's queue, until it spans more than its limit of media (500 ms,
    // 30 frames) and the sender drops video. That must happen within its
    // 2 s write timeout, so stop at the first drop: Windows' small socket
    // buffers would otherwise reach that timeout and disconnect the receiver.
    let start = engine::clock::now();
    let dropped = || sender.receivers().first().map_or(0, |r| r.dropped_frames);
    for i in 0..240u32 {
        push_noise(&sender, i, start + u64::from(i) * 16_666_667);
        std::thread::sleep(Duration::from_millis(6));
        if dropped() > 0 {
            break;
        }
    }
    assert!(dropped() > 0, "the receiver never fell behind");
    let arrived = read_video(&mut stream, usize::MAX, Duration::from_millis(500));
    assert!(!arrived.is_empty());
    for (timestamp_ns, arrival) in &arrived {
        let Arrival::Parts(parts, _) = arrival else {
            panic!("a frame arrived whole");
        };
        let count = parts.len() as u16;
        let expected: Vec<_> = (0..count).map(|k| (k, k + 1 == count)).collect();
        assert_eq!(
            parts, &expected,
            "frame at {timestamp_ns} arrived in pieces"
        );
    }
}

// ---- Frames in tiles (Codec::JpegTiles) ----

/// A tile part's tiles and how many of them it codes.
fn tiles_coded(part: &[u8]) -> (usize, usize) {
    let u16_at = |at: usize| usize::from(u16::from_le_bytes([part[at], part[at + 1]]));
    let mut at = 1;
    if part[0] & 1 != 0 {
        at += 2 + u16_at(1) + 4;
    }
    let tiles = u16_at(at);
    let mask = &part[at + 2..at + 2 + tiles.div_ceil(8)];
    let coded = mask.iter().map(|b| b.count_ones() as usize).sum();
    (tiles, coded)
}

/// Reads frames in tiles from `stream` until `frames` are complete: per
/// frame, its tiles, the tiles it codes and its bytes.
fn read_tiles(stream: &mut TcpStream, frames: usize) -> Vec<(usize, usize, usize)> {
    let mut arrived = Vec::new();
    let mut frame = (0, 0, 0);
    while arrived.len() < frames {
        match proto::read_message(stream) {
            Ok(Some(Message::VideoPart(part))) => {
                assert!(part.tiles, "a part not in tiles");
                let (tiles, coded) = tiles_coded(&part.data);
                frame = (frame.0 + tiles, frame.1 + coded, frame.2 + part.data.len());
                if part.last {
                    arrived.push(std::mem::take(&mut frame));
                }
            }
            Ok(Some(Message::Video(_))) => panic!("a frame arrived whole"),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => panic!("stream ended after {arrived:?}"),
        }
    }
    arrived
}

fn tile_codecs() -> Vec<Codec> {
    let mut codecs = released_receiver_codecs();
    codecs.extend([Codec::JpegStrips, Codec::JpegTiles]);
    codecs
}

#[test]
fn a_receiver_that_takes_tiles_gets_only_what_changed_and_everything_after_a_resync() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "tiles");
    let mut stream = hand_receiver(&sender, tile_codecs());

    let start = engine::clock::now();
    let push = |n: u32, seed: u32| push_noise(&sender, seed, start + u64::from(n) * 16_666_667);
    push(0, 1);
    let first = read_tiles(&mut stream, 1)[0];
    assert_eq!(first.0, first.1, "the first frame codes every tile");
    push(1, 1);
    let still = read_tiles(&mut stream, 1)[0];
    assert_eq!(still.1, 0, "a frame like the last codes no tile");
    assert!(still.2 < first.2 / 50, "{still:?} against {first:?}");

    proto::write_message(&mut stream, &Message::TileResync).unwrap();
    // The sender reads the request on another thread.
    std::thread::sleep(Duration::from_millis(200));
    push(2, 1);
    let resent = read_tiles(&mut stream, 1)[0];
    assert_eq!(resent.0, resent.1, "a resync codes every tile");
    push(3, 1);
    assert_eq!(read_tiles(&mut stream, 1)[0].1, 0);
}

#[test]
fn beside_receivers_of_strips_or_whole_frames_one_that_takes_tiles_gets_every_tile() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "tiles-and-others");
    let mut tiles = hand_receiver(&sender, tile_codecs());
    let mut codecs = released_receiver_codecs();
    codecs.push(Codec::JpegStrips);
    let mut strips = TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    let mut whole = TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    for (stream, codecs) in [
        (&mut strips, codecs),
        (&mut whole, released_receiver_codecs()),
    ] {
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let hello = Hello {
            protocol: proto::PROTOCOL_VERSION,
            plugin_version: "hand".into(),
            id: "hand".into(),
            name: "hand".into(),
            codecs,
            auth: proto::announce::Auth::Open,
        };
        proto::write_message(stream, &Message::Hello(hello)).unwrap();
        assert!(matches!(
            proto::read_message(stream).unwrap(),
            Some(Message::Hello(_))
        ));
        proto::write_message(stream, &Message::Ping(proto::Ping { t1: 1 })).unwrap();
    }
    let deadline = Instant::now() + WAIT;
    while sender.receiver_count() < 3 {
        assert!(Instant::now() < deadline, "never registered");
        std::thread::sleep(Duration::from_millis(10));
    }

    for i in 0..3u8 {
        // The same picture twice, then another.
        push_frame(&sender, 60 + 60 * (i / 2), engine::clock::now());
        std::thread::sleep(Duration::from_millis(20));
    }
    // One coding serves every receiver: the tiles one gets every tile.
    let frames = read_tiles(&mut tiles, 3);
    assert!(frames.iter().all(|f| f.0 == f.1), "{frames:?}");
    for (name, stream) in [("strips", &mut strips), ("whole", &mut whole)] {
        let arrived = read_video(stream, 3, WAIT);
        assert_eq!(arrived.len(), 3, "{name}: {arrived:?}");
        for (i, (_, arrival)) in arrived.iter().enumerate() {
            let jpeg = match arrival {
                Arrival::Parts(_, jpeg) if name == "strips" => jpeg,
                Arrival::Whole(jpeg) if name == "whole" => jpeg,
                _ => panic!("{name}: frame {i} arrived as {arrival:?}"),
            };
            let luma = i32::from(first_luma(jpeg));
            let want = 60 + 60 * (i as i32 / 2);
            assert!((luma - want).abs() <= 2, "{name}: frame {i}: luma {luma}");
        }
    }
}

/// A peer that lists tiles but takes no video holds no reference, and must
/// not make the sender code every tile for the receivers that do.
#[test]
fn a_peer_that_lists_tiles_but_takes_no_video_does_not_force_every_tile() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "tiles-and-audio-only");
    let mut stream = hand_receiver(&sender, tile_codecs());
    let _audio = subscribed_hand_receiver_listing(
        &sender,
        proto::Subscribe {
            video: false,
            tracks: 1,
        },
        tile_codecs(),
    );
    let start = engine::clock::now();
    for n in 0..3u32 {
        push_noise(&sender, 1, start + u64::from(n) * 16_666_667);
        let frame = read_tiles(&mut stream, 1)[0];
        if n == 0 {
            assert_eq!(frame.0, frame.1, "the first frame codes every tile");
        } else {
            assert_eq!(frame.1, 0, "frame {n} like the last codes {frame:?}");
        }
    }
}

/// Frame `i` of a 960×544 I420 scene: four flat 128-pixel columns on the
/// left as in frame `columns` (column `c` changes every `c + 1` frames,
/// its luma is [`column_luma`]), and noise to the right that changes every
/// frame, so each frame codes large.
fn push_columns(sender: &Sender, i: usize, columns: usize, timestamp_ns: u64) {
    let (w, h) = (960usize, 544usize);
    let mut state = (i as u32).wrapping_mul(2_654_435_761) | 1;
    let mut y = vec![0u8; w * h];
    for row in y.chunks_mut(w) {
        for (x, s) in row.iter_mut().enumerate() {
            *s = if x < 512 {
                column_luma(x / 128, columns)
            } else {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            };
        }
    }
    let uv = vec![128u8; (w / 2) * (h / 2)];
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
    sender.push_video(&frame, timestamp_ns, &color());
}

/// The luma of flat column `c` in frame `i` of [`push_columns`].
fn column_luma(c: usize, i: usize) -> u8 {
    40 + 12 * ((i / (c + 1)) % 16) as u8
}

/// Decodes a frame in tiles with `decoder`; its luma plane and row length.
fn decode_tiles(
    decoder: &mut engine::media::jpeg::TileDecoder,
    parts: Vec<proto::VideoPart>,
) -> Result<(Vec<u8>, usize), engine::media::jpeg::Error> {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut parts = parts.into_iter();
    let first = parts.next().unwrap();
    let frame = decoder.start(
        first.data,
        first.last,
        Some(OwnedFrame::new()),
        move |f, r| {
            let _ = tx.send((f, r));
        },
    );
    if let Some(mut frame) = frame {
        for part in parts {
            frame.add(part.index, part.last, part.data).unwrap();
        }
    }
    let (frame, result) = rx.recv_timeout(WAIT).unwrap();
    result?;
    let frame = frame.unwrap();
    let plane = frame.plane(0).unwrap();
    Ok((plane.data.to_vec(), plane.linesize))
}

/// The sender's queue drops frames for a receiver of tiles that falls
/// behind: the frames it then takes code the tiles it missed, so each
/// decodes from its reference to the picture pushed.
#[test]
fn after_the_sender_drops_frames_in_tiles_the_next_codes_what_was_missed() {
    let _cores = busy_cores();
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "tiles-dropped");
    let mut stream = hand_receiver(&sender, tile_codecs());
    // Not reading, as in a_receiver_that_falls_behind_loses_whole_frames_never_parts_of_one.
    let start = engine::clock::now();
    let stamp = |i: usize| start + i as u64 * 16_666_667;
    let dropped = || sender.receivers().first().map_or(0, |r| r.dropped_frames);
    let mut pushed = 0;
    while pushed < 240 && dropped() == 0 {
        push_columns(&sender, pushed, pushed, stamp(pushed));
        pushed += 1;
        std::thread::sleep(Duration::from_millis(6));
    }
    assert!(dropped() > 0, "the receiver never fell behind");
    // The frames after the drop keep the columns of the last frame pushed,
    // dropped as the receiver lagged: they change nothing there, so only
    // the receiver's mask makes them code what it missed.
    let held = pushed - 1;
    let columns = |i: usize| i.min(held);
    let mut decoder = engine::media::jpeg::TileDecoder::new().unwrap();
    let mut checked = Vec::new();
    // Reads the next frame, or None after `quiet` without one.
    let read_frame = |stream: &mut TcpStream, quiet: Duration| {
        stream.set_read_timeout(Some(quiet)).unwrap();
        let mut parts = Vec::new();
        loop {
            match proto::read_message(stream) {
                Ok(Some(Message::VideoPart(part))) => {
                    assert!(part.tiles);
                    let last = part.last;
                    parts.push(part);
                    if last {
                        return Some(parts);
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    assert!(parts.is_empty(), "a frame ended without its last part");
                    return None;
                }
            }
        }
    };
    let mut check = |frame: Vec<proto::VideoPart>, checked: &mut Vec<usize>| {
        let i = ((frame[0].timestamp_ns - start + MS) / 16_666_667) as usize;
        let (luma, linesize) =
            decode_tiles(&mut decoder, frame).unwrap_or_else(|e| panic!("frame {i}: {e}"));
        for c in 0..4 {
            let shown = luma[100 * linesize + c * 128 + 64];
            let want = column_luma(c, columns(i));
            assert!(
                shown.abs_diff(want) <= 2,
                "frame {i}: column {c} shows {shown}, pushed {want}"
            );
        }
        checked.push(i);
    };
    // What the sender queued, then frames after the drop, one at a time.
    while let Some(frame) = read_frame(&mut stream, Duration::from_millis(300)) {
        check(frame, &mut checked);
    }
    for _ in 0..10 {
        push_columns(&sender, pushed, held, stamp(pushed));
        pushed += 1;
        let frame = read_frame(&mut stream, WAIT).expect("a frame after the drop");
        check(frame, &mut checked);
    }
    let skipped = checked.windows(2).filter(|w| w[1] > w[0] + 1).count();
    assert!(skipped > 0, "no frame was dropped between {checked:?}");
    assert!(checked.len() > 10, "{checked:?}");
}

/// A 256×64 I420 frame whose left half has luma `left` and right half
/// `right`. Each half spans whole tiles.
fn push_halves(sender: &Sender, left: u8, right: u8, timestamp_ns: u64) {
    let (w, h) = (256usize, 64usize);
    let y: Vec<u8> = (0..w * h)
        .map(|i| if i % w < w / 2 { left } else { right })
        .collect();
    let uv = vec![128u8; (w / 2) * (h / 2)];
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
    sender.push_video(&frame, timestamp_ns, &color());
}

#[test]
fn a_receiver_that_takes_tiles_shows_the_unchanged_tiles_it_holds() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "tiles-shown");
    let sink = Arc::new(Recorder::default());
    let started = Instant::now();
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);
    wait_clock_settled(&sender, started);

    let start = engine::clock::now();
    let frames = 8u8;
    for i in 0..frames {
        // The left half stays. The right half changes every frame.
        push_halves(&sender, 50, 40 + 20 * i, start + u64::from(i) * 16_666_667);
        std::thread::sleep(Duration::from_millis(30));
    }
    let events = sink.wait_for("the last frame", |events| {
        events.iter().any(|e| matches!(e, Event::Video { end_luma, .. } if end_luma.abs_diff(40 + 20 * (frames - 1)) <= 2))
    });
    let shown: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Video {
                timestamp_ns,
                luma,
                end_luma,
                ..
            } => Some((*timestamp_ns, *luma, *end_luma)),
            _ => None,
        })
        .collect();
    assert!(shown.len() > 1, "{shown:?}");
    for &(timestamp_ns, left, right) in &shown {
        let i = ((timestamp_ns + 8 * MS - start) / 16_666_667) as u8;
        assert!(left.abs_diff(50) <= 2, "frame {i}: left {left}");
        assert!(right.abs_diff(40 + 20 * i) <= 2, "frame {i}: right {right}");
    }
}

// ---- Frames in tiles skipped within a tolerance ----

/// A 960×544 I420 picture: a fixed busy background, `noise` (−1, 0 or +1
/// in every sample, varying with it) and, when `square` is Some, a bright
/// 48 px square at that x. Every frame differs from the last, but only the
/// square's tiles by more than the tolerance.
fn push_noisy(sender: &Sender, noise: u32, square: Option<usize>, timestamp_ns: u64) {
    let (w, h) = (960usize, 544usize);
    let hash = |i: usize, salt: u32| {
        let mut x = (i as u64 ^ (u64::from(salt) << 40)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x ^= x >> 29;
        x.wrapping_mul(0xBF58_476D_1CE4_E5B9) >> 40
    };
    let y: Vec<u8> = (0..w * h)
        .map(|i| {
            let (x, row) = (i % w, i / w);
            if square.is_some_and(|s| (s..s + 48).contains(&x) && (200..248).contains(&row)) {
                return 230;
            }
            let base = 40 + (hash(i, 7) % 150) as i32;
            (base + (hash(i, noise) % 3) as i32 - 1) as u8
        })
        .collect();
    let uv: Vec<u8> = (0..(w / 2) * (h / 2))
        .map(|i| (120 + (hash(i, 3) % 16) as i32 + (hash(i, noise ^ 99) % 3) as i32 - 1) as u8)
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
    sender.push_video(&frame, timestamp_ns, &color());
}

/// A frame a [`TileModel`] read: timestamp, tiles, tiles coded, and its
/// luma or why it could not be shown.
type ModelFrame = (u64, usize, usize, Result<Vec<u8>, String>);

/// A hand receiver that decodes frames in tiles itself, as the engine's
/// receiver does, into its own reference.
struct TileModel {
    stream: TcpStream,
    decoder: engine::media::jpeg::TileDecoder,
    /// Each complete frame: its timestamp, its tiles and those coded, and
    /// its luma (or why it could not be shown).
    frames: Vec<ModelFrame>,
    _pinger: Pinger,
}

/// Pings the sender twice a second until dropped, as a receiver does. A
/// sender ends a connection it has heard nothing from for five seconds, so
/// a receiver that only reads loses its connection in a test longer than
/// that.
struct Pinger {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Pinger {
    fn new(stream: &TcpStream) -> Pinger {
        let mut stream = stream.try_clone().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut last = Instant::now();
                while !stop.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(20));
                    if last.elapsed() < Duration::from_millis(500) {
                        continue;
                    }
                    last = Instant::now();
                    let ping = Message::Ping(proto::Ping { t1: 1 });
                    if proto::write_message(&mut stream, &ping).is_err() {
                        break;
                    }
                }
            })
        };
        Pinger {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Pinger {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl TileModel {
    fn new(stream: TcpStream) -> TileModel {
        TileModel {
            _pinger: Pinger::new(&stream),
            stream,
            decoder: engine::media::jpeg::TileDecoder::new().unwrap(),
            frames: Vec::new(),
        }
    }

    /// Reads and decodes until `frames` more frames are complete, or none
    /// comes for `quiet`.
    fn read(&mut self, frames: usize, quiet: Duration) {
        use std::sync::mpsc;
        self.stream.set_read_timeout(Some(quiet)).unwrap();
        let goal = self.frames.len().saturating_add(frames);
        let mut current: Option<(u64, usize, usize, engine::media::jpeg::TileFrame)> = None;
        let (tx, rx) = mpsc::channel();
        // Other messages (stats, pings) come all along: only video counts.
        let mut last_video = Instant::now();
        while self.frames.len() < goal {
            let part = match proto::read_message(&mut self.stream) {
                Ok(Some(Message::VideoPart(part))) => part,
                Ok(Some(Message::Video(_))) => panic!("a frame arrived whole"),
                Ok(Some(_)) if last_video.elapsed() < quiet => continue,
                Ok(Some(_)) | Ok(None) | Err(_) => break,
            };
            last_video = Instant::now();
            assert!(part.tiles, "a part not in tiles");
            let (tiles, coded) = tiles_coded(&part.data);
            let (ts, last) = (part.timestamp_ns, part.last);
            if part.index == 0 {
                assert!(current.is_none(), "a frame began inside another");
                let tx = tx.clone();
                let started = self.decoder.start(
                    part.data,
                    part.last,
                    Some(OwnedFrame::new()),
                    move |frame, result| {
                        let luma = result.map(|_| {
                            let frame = frame.unwrap();
                            let plane = frame.plane(0).unwrap();
                            let w = frame.width() as usize;
                            (0..frame.height() as usize)
                                .flat_map(|r| plane.data[r * plane.linesize..][..w].to_vec())
                                .collect()
                        });
                        tx.send((ts, luma.map_err(|e| e.to_string()))).unwrap();
                    },
                );
                match started {
                    Some(frame) => current = Some((ts, tiles, coded, frame)),
                    None => {
                        let (_, result) = rx.recv_timeout(WAIT).unwrap();
                        self.frames.push((ts, tiles, coded, result));
                        continue;
                    }
                }
            } else {
                let (t, n, c, frame) = current.as_mut().expect("a part without its frame");
                assert_eq!(*t, ts, "parts of two frames interleaved");
                *n += tiles;
                *c += coded;
                frame.add(part.index, part.last, part.data).unwrap();
            }
            if last {
                let (ts, tiles, coded, frame) = current.take().unwrap();
                drop(frame);
                let (done, result) = rx.recv_timeout(WAIT).unwrap();
                assert_eq!(done, ts);
                self.frames.push((ts, tiles, coded, result));
            }
        }
    }

    /// The luma of the frame stamped `ts`, which must have been shown.
    fn shown(&self, ts: u64) -> &[u8] {
        let (_, _, _, result) = self
            .frames
            .iter()
            .find(|f| f.0 == ts)
            .expect("frame never came");
        result.as_ref().expect("frame not shown")
    }
}

fn tolerant_sender(discovery: &Discovery, name: &str, adaptive_quality: bool) -> Sender {
    let _ = discovery;
    Sender::listen(
        SenderConfig {
            id: own(name),
            name: name.into(),
            port: 0,
            bind: None,
            pairing: None,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality,
            has_video: true,
            audio_tracks: 0,
            tile_tolerance: engine::media::jpeg::Tolerance {
                refresh: 8,
                ..engine::media::jpeg::Tolerance::NOISE
            },
        },
        |_| {},
    )
    .unwrap()
}

/// Pushes with `push` until the sender takes the frame: on a slow machine
/// the frames it may hold can all be in flight still, and it drops the new
/// one.
fn push_until_taken(sender: &Sender, mut push: impl FnMut()) {
    let deadline = Instant::now() + WAIT;
    loop {
        let dropped = sender.dropped_frames();
        push();
        if sender.dropped_frames() == dropped {
            return;
        }
        assert!(Instant::now() < deadline, "the sender never took a frame");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits until the sender counts `n` receivers.
fn wait_receivers(sender: &Sender, n: usize) {
    let deadline = Instant::now() + WAIT;
    while sender.receiver_count() < n {
        assert!(Instant::now() < deadline, "never registered");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn with_a_tolerance_a_receiver_that_stalls_ends_up_holding_exactly_what_the_others_hold() {
    let discovery = Arc::new(Discovery::new().unwrap());
    // Adaptive: the stall lowers the quality, which must code every tile.
    let sender = tolerant_sender(&discovery, "tolerant-stall", true);
    let mut steady = TileModel::new(hand_receiver(&sender, tile_codecs()));
    let mut stalled = TileModel::new(hand_receiver(&sender, tile_codecs()));
    wait_receivers(&sender, 2);
    // Stamped with the time each is pushed, and pushed again until the
    // sender takes it: a slow machine pushes less often than every 16 ms,
    // and the sender drops video for a receiver by how far the stamps of
    // what waits for it lie apart. Stamps on a 60 fps grid then span half a
    // second only after the two seconds a blocked write may take.
    let push = |noise: u32, square: Option<usize>| {
        let mut stamp = 0;
        push_until_taken(&sender, || {
            stamp = engine::clock::now();
            push_noisy(&sender, noise, square, stamp);
        });
        stamp
    };
    let quiet = Duration::from_secs(3);
    std::thread::scope(|scope| {
        // The steady receiver reads all along, on its own thread.
        let reader = scope.spawn(move || {
            steady.read(usize::MAX, quiet);
            steady
        });
        for i in 0..20 {
            push(i, Some(100 + 8 * i as usize));
            stalled.read(1, WAIT);
        }
        // The stalled one stops reading while every frame is new noise,
        // until the sender drops frames for it.
        let dropped = || {
            sender
                .receivers()
                .iter()
                .map(|r| r.dropped_frames)
                .max()
                .unwrap_or(0)
        };
        let stalling = Instant::now();
        let mut big = 0;
        while dropped() == 0 {
            assert!(
                stalling.elapsed() < 3 * WAIT,
                "the stalled receiver never fell behind"
            );
            push(1000 + big, None);
            big += 1;
            std::thread::sleep(Duration::from_millis(6));
        }
        // Then back to a still noisy picture with a moving square, while
        // it catches up: until the sender has dropped nothing for it over
        // ten frames in a row.
        let catching_up = scope.spawn(move || {
            stalled.read(usize::MAX, quiet);
            stalled
        });
        let catching = Instant::now();
        let (mut last, mut i, mut clean, mut seen) = (0, 0u32, 0, dropped());
        while i < 60 || clean < 10 {
            assert!(
                catching.elapsed() < 3 * WAIT,
                "the stalled receiver never caught up"
            );
            last = push(5000 + i, Some(300 + 4 * (i as usize % 150)));
            i += 1;
            std::thread::sleep(Duration::from_millis(16));
            let now = dropped();
            clean = if now == seen { clean + 1 } else { 0 };
            seen = now;
        }
        let steady = reader.join().unwrap();
        let stalled = catching_up.join().unwrap();
        let failed: Vec<_> = stalled.frames.iter().filter(|f| f.3.is_err()).collect();
        assert!(
            failed.is_empty(),
            "frames the stalled receiver could not show: {failed:?}"
        );
        assert!(steady.frames.iter().all(|f| f.3.is_ok()));
        assert!(
            stalled.frames.len() < steady.frames.len(),
            "{} against {}",
            stalled.frames.len(),
            steady.frames.len()
        );
        // Both hold the same picture at the end, close to the source.
        let (a, b) = (steady.shown(last), stalled.shown(last));
        assert!(a == b, "the receivers hold different pictures");
        // The quality coming back up codes every tile at each step; the
        // other frames skip what only flickers again.
        let skipping = steady
            .frames
            .iter()
            .rev()
            .take(40)
            .filter(|f| f.2 < f.1 / 2)
            .count();
        assert!(
            skipping >= 30,
            "{skipping} of the last 40 frames skipped tiles"
        );
        eprintln!(
            "stall: {} of {} frames shown by the stalled receiver; quality now {}",
            stalled.frames.len(),
            steady.frames.len(),
            sender.quality()
        );
    });
}

#[test]
fn with_a_tolerance_a_late_joiner_and_a_resync_get_every_tile_then_only_what_moves() {
    let _cores = busy_cores();
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = tolerant_sender(&discovery, "tolerant-join", false);
    let mut first = TileModel::new(hand_receiver(&sender, tile_codecs()));
    let start = engine::clock::now();
    let at = |n: u32| start + u64::from(n) * 16_666_667;
    // One frame at a time, read before the next is pushed: a slow machine
    // codes a frame in more than the 16 ms between two, and the sender
    // drops frames pushed while four are in flight.
    let push = |i: u32| push_noisy(&sender, i, Some(100 + 8 * i as usize), at(i));
    for i in 0..30u32 {
        push(i);
        first.read(1, WAIT);
    }
    let tiles = first.frames[0].1;
    assert_eq!(first.frames[0].2, tiles, "the first frame codes every tile");
    let moving: usize = first.frames[20..].iter().map(|f| f.2).max().unwrap();
    assert!(
        moving < tiles / 3,
        "{moving} of {tiles} tiles coded for a moving square"
    );

    let mut late = TileModel::new(hand_receiver(&sender, tile_codecs()));
    wait_receivers(&sender, 2);
    for i in 30..40u32 {
        push(i);
        late.read(1, WAIT);
        first.read(1, WAIT);
    }
    assert_eq!(
        late.frames[0].2, late.frames[0].1,
        "a late joiner's first frame codes every tile"
    );
    assert!(
        late.frames[5..].iter().all(|f| f.2 < tiles / 3),
        "{:?}",
        late.frames
    );
    assert!(late.shown(at(39)) == first.shown(at(39)));

    // The sender reads the resync on another thread: the first frame it
    // codes after that codes every tile, the ones after only what moves.
    proto::write_message(&mut late.stream, &Message::TileResync).unwrap();
    let mut i = 40u32;
    loop {
        push(i);
        late.read(1, WAIT);
        first.read(1, WAIT);
        if late.frames.last().unwrap().2 == tiles {
            break;
        }
        assert!(i < 100, "no frame coded every tile after a resync");
        i += 1;
    }
    for _ in 0..3 {
        i += 1;
        push(i);
        late.read(1, WAIT);
        first.read(1, WAIT);
    }
    assert!(late.frames.last().unwrap().2 < tiles / 3);
    assert!(late.shown(at(i)) == first.shown(at(i)));
}

#[test]
fn with_a_tolerance_a_receiver_that_moves_path_shows_the_right_picture() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let id = "tolerant-paths";
    let sender = tolerant_sender(&discovery, id, false);
    let wired = Path::to(([127, 0, 0, 1], sender.port()).into());
    let sink = Arc::new(Recorder::default());
    let receiver = path_receiver(&discovery, id, wired.addr, sink.clone());
    wait_connected(&sender, &[&sink]);
    let _others = announce_other_paths(&discovery, id, sender.port());
    let stop = AtomicBool::new(false);
    let pushed = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        scope.spawn(|| {
            // The left half never changes beyond the noise; the right half
            // steps every frame.
            let mut i = 0u8;
            while !stop.load(Ordering::Acquire) {
                push_halves_noisy(
                    &sender,
                    50,
                    40 + (i % 8) * 20,
                    u32::from(i),
                    engine::clock::now(),
                );
                pushed.fetch_add(1, Ordering::Relaxed);
                i = i.wrapping_add(1);
                std::thread::sleep(Duration::from_millis(16));
            }
        });
        wait_for_frame_since(&sink, engine::clock::now());
        wired.set_silent(true);
        let before = sink.wait_for("a snapshot", |_| true).len();
        wait_for_frame_over_connection(&sink, 2);
        // A few frames over the new path.
        sink.wait_for("frames over the new path", |events| {
            let frames = events[before..]
                .iter()
                .filter(|e| matches!(e, Event::Video { .. }));
            frames.count() > 3
        });
        wired.set_silent(false);
        stop.store(true, Ordering::Release);
        let events = sink.wait_for("a snapshot", |_| true);
        let after: Vec<_> = events[before..]
            .iter()
            .filter_map(|e| match e {
                Event::Video { luma, end_luma, .. } => Some((*luma, *end_luma)),
                _ => None,
            })
            .collect();
        assert!(after.len() > 3, "{after:?}");
        for (left, right) in after {
            assert!(left.abs_diff(50) <= 3, "left {left}");
            assert!(
                (0..8).any(|k| right.abs_diff(40 + k * 20) <= 3),
                "right {right}"
            );
        }
    });
    drop(receiver);
}

/// Asserts every frame the model read since frame `from` was shown, and
/// returns how many tiles each coded, out of how many.
fn coded_since(model: &TileModel, from: usize) -> Vec<(usize, usize)> {
    let frames = &model.frames[from..];
    let failed: Vec<_> = frames.iter().filter(|f| f.3.is_err()).collect();
    assert!(failed.is_empty(), "frames not shown: {failed:?}");
    frames.iter().map(|f| (f.2, f.1)).collect()
}

/// A second without frames frees the frame the sender keeps for tiles: the
/// tiles it held while they flickered go with it, so the next frame codes
/// every tile and the ones after skip the flicker again.
#[test]
fn with_a_tolerance_a_second_without_frames_codes_every_tile_after() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = tolerant_sender(&discovery, "tolerant-pause", false);
    let mut model = TileModel::new(hand_receiver(&sender, tile_codecs()));
    wait_receivers(&sender, 1);
    let start = engine::clock::now();
    let at = |n: u32| start + u64::from(n) * 16_666_667;
    // One frame at a time, read before the next is pushed.
    let mut push = |i: u32| {
        push_noisy(&sender, i, Some(100 + 8 * i as usize), at(i));
        model.read(1, WAIT);
    };
    (0..6).for_each(&mut push);
    std::thread::sleep(Duration::from_millis(1500));
    (6..10).for_each(&mut push);
    let coded = coded_since(&model, 0);
    let tiles = coded[0].1;
    assert!(coded[1..6].iter().all(|f| f.0 < tiles / 3), "{coded:?}");
    assert_eq!(coded[6].0, tiles, "after the pause: {coded:?}");
    assert!(coded[7..].iter().all(|f| f.0 < tiles / 3), "{coded:?}");
}

/// A frame that goes whole (a format with alpha) or at another size ends
/// frames in tiles as they were: the tiles held while they flickered are
/// dropped, and the next frame in tiles codes every tile.
#[test]
fn with_a_tolerance_a_frame_not_in_tiles_or_a_new_size_codes_every_tile_after() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = tolerant_sender(&discovery, "tolerant-whole", false);
    let mut model = TileModel::new(hand_receiver(&sender, tile_codecs()));
    wait_receivers(&sender, 1);
    let start = engine::clock::now();
    let at = |n: u32| start + u64::from(n) * 16_666_667;
    // One frame at a time, read before the next is pushed.
    let push = |i: u32, model: &mut TileModel| {
        push_noisy(&sender, i, Some(100 + 8 * i as usize), at(i));
        model.read(1, WAIT);
    };
    (0..4).for_each(|i| push(i, &mut model));
    // A BGRA frame travels whole, colour and alpha together.
    let (w, h) = (64usize, 48usize);
    let pixels = vec![200u8; w * h * 4];
    let planes = [Plane {
        data: &pixels,
        linesize: w * 4,
    }];
    let bgra = FrameRef::new(PixelFormat::Bgra, w as u32, h as u32, &planes).unwrap();
    sender.push_video(&bgra, at(4), &color());
    model.stream.set_read_timeout(Some(WAIT)).unwrap();
    loop {
        match proto::read_message(&mut model.stream) {
            Ok(Some(Message::Video(_))) => break,
            Ok(Some(Message::VideoPart(_))) => panic!("a frame in tiles before the whole one"),
            Ok(Some(_)) => {}
            other => panic!("no whole frame: {other:?}"),
        }
    }
    (5..8).for_each(|i| push(i, &mut model));
    // Another size, then back.
    push_halves_noisy(&sender, 50, 90, 8, at(8));
    model.read(1, WAIT);
    (9..12).for_each(|i| push(i, &mut model));
    let coded = coded_since(&model, 0);
    let tiles = coded[0].1;
    for (i, frame) in coded.iter().enumerate() {
        // The first frame, 4 (after the whole one), 7 (the new size) and 8
        // (back) code every tile; the others only the square.
        if [0, 4, 7, 8].contains(&i) {
            assert_eq!(frame.0, frame.1, "frame {i}: {coded:?}");
        } else {
            assert!(frame.0 < tiles / 3, "frame {i}: {coded:?}");
        }
    }
}

/// [`push_halves`] with noise of a level in every luma sample.
fn push_halves_noisy(sender: &Sender, left: u8, right: u8, noise: u32, timestamp_ns: u64) {
    let (w, h) = (256usize, 64usize);
    let y: Vec<u8> = (0..w * h)
        .map(|i| {
            let v = if i % w < w / 2 { left } else { right };
            let x = (i as u64 ^ (u64::from(noise) << 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 62;
            (i32::from(v) + [0, 1, -1, 0][x as usize]) as u8
        })
        .collect();
    let uv = vec![128u8; (w / 2) * (h / 2)];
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
    sender.push_video(&frame, timestamp_ns, &color());
}

/// A `w`×`h` I420 frame of luma noise coded in tiles with every tile
/// coded, as (index, last, bytes) parts.
fn noise_tiles(w: usize, h: usize, seed: u32) -> Vec<(u16, bool, Vec<u8>)> {
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    let y: Vec<u8> = (0..w * h)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    let uv = vec![128u8; (w / 2) * (h / 2)];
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
    let mut parts = Vec::new();
    engine::media::jpeg::Encoder::new()
        .unwrap()
        .encode_tiles(
            &frame,
            95,
            engine::media::jpeg::TILE_WIDTH,
            None,
            &engine::media::jpeg::Tolerance::EXACT,
            None,
            &mut engine::media::jpeg::TileMask::new(),
            None,
            &mut |t| parts.push((t.index, t.last, t.tiles.to_vec())),
        )
        .unwrap();
    parts
}

fn send_tile_parts(
    stream: &Mutex<TcpStream>,
    timestamp_ns: u64,
    parts: &[(u16, bool, Vec<u8>)],
) -> bool {
    write_parts(&mut stream.lock().unwrap(), timestamp_ns, parts, true).is_ok()
}

/// Frames in tiles arriving far faster than the receiver decodes them:
/// as with plain strips (docs/DESIGN.md §8), it drops frames rather than
/// queue decode work without end, so a frame sent after the burst is
/// shown promptly instead of behind every frame of it.
#[test]
fn a_receiver_of_tiles_that_cannot_keep_up_drops_frames_and_stays_current() {
    let _cores = busy_cores();
    let sink = Arc::new(Recorder::default());
    let (mut stream, receiver, ..) = hand_sender_for(
        &sink,
        true,
        engine::AudioWanted::Track(AUDIO_TRACK),
        vec![Codec::Jpeg],
    );
    // Every tile coded, so any frame the receiver takes can be shown.
    let parts = noise_tiles(960, 544, 7);
    let writer = Mutex::new(stream.try_clone().unwrap());
    let done = AtomicBool::new(false);
    let resyncs = AtomicUsize::new(0);
    let (sent, delay) = std::thread::scope(|scope| {
        // Stops the reader even when an assertion below fails.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let stop = Stop(&done);
        scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                match proto::read_message(&mut stream) {
                    Ok(Some(Message::Ping(ping))) => {
                        let now = engine::clock::now();
                        let pong = Message::Pong(proto::Pong {
                            t1: ping.t1,
                            t2: now,
                            t3: now,
                        });
                        let _ = proto::write_message(&mut *writer.lock().unwrap(), &pong);
                    }
                    Ok(Some(Message::TileResync)) => {
                        resyncs.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => return,
                }
            }
        });
        // A second of frames as fast as the receiver reads them.
        let burst = Instant::now();
        let mut sent = 0;
        while burst.elapsed() < Duration::from_secs(1) {
            assert!(send_tile_parts(&writer, engine::clock::now(), &parts));
            sent += 1;
        }
        // Then a frame every 50 ms until one of them is shown.
        let first = engine::clock::now();
        let asked = Instant::now();
        let deadline = asked + WAIT;
        let shown = |events: &[Event]| {
            Recorder::videos(events)
                .iter()
                .any(|&(timestamp_ns, _)| timestamp_ns >= first)
        };
        let mut timestamp_ns = first;
        loop {
            assert!(send_tile_parts(&writer, timestamp_ns, &parts));
            std::thread::sleep(Duration::from_millis(50));
            if shown(&sink.events.lock().unwrap()) {
                break;
            }
            assert!(Instant::now() < deadline, "no frame after the burst shown");
            timestamp_ns = engine::clock::now();
        }
        let delay = asked.elapsed();
        drop(stop);
        (sent, delay)
    });
    let dropped = receiver.stats().map_or(0, |s| s.dropped_frames);
    eprintln!(
        "{sent} frames in the burst, {dropped} dropped, {} resyncs; shown {delay:?} after it",
        resyncs.load(Ordering::Relaxed)
    );
    assert!(
        delay < Duration::from_secs(1),
        "shown {delay:?} after the burst"
    );
}

#[test]
fn audio_overtakes_the_video_waiting_for_a_receiver_that_falls_behind() {
    let _cores = busy_cores();
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "audio-first");
    let mut codecs = released_receiver_codecs();
    codecs.push(Codec::JpegStrips);
    let mut stream = hand_receiver(&sender, codecs);

    // Not reading until 200 ms of video waits in the sender's own queue
    // (socket buffers fill first), short of the 500 ms that drops it.
    let start = engine::clock::now();
    let receiver = || sender.receivers().first().cloned().unwrap();
    let mut frames = 0u32;
    while receiver().queued_ms < 200 {
        assert!(frames < 240, "the queue never grew: {:?}", receiver());
        push_noise(&sender, frames, start + u64::from(frames) * 16_666_667);
        frames += 1;
        std::thread::sleep(Duration::from_millis(6));
    }
    assert_eq!(receiver().dropped_frames, 0);
    let silence = [0f32; 480];
    let audio_at = start + u64::from(frames) * 16_666_667;
    sender.push_audio(0, &[&silence, &silence], 480, 48_000, audio_at);

    // Audio can pass the remaining strips of a frame that has started.
    // Video must still arrive one complete frame at a time, in strip order.
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut audio_seen = false;
    let mut frames_after = 0;
    let mut next_part = None;
    let mut frames_read = 0;
    while frames_read < frames {
        let message = match proto::read_message(&mut stream) {
            Ok(Some(message)) => message,
            Ok(None) | Err(_) => break,
        };
        match message {
            Message::VideoPart(part) => {
                if part.index == 0 {
                    assert_eq!(next_part, None, "a frame began inside another");
                    frames_after += usize::from(audio_seen);
                } else {
                    assert_eq!(next_part, Some((part.timestamp_ns, part.index)));
                }
                next_part = (!part.last).then(|| (part.timestamp_ns, part.index + 1));
                frames_read += u32::from(part.last);
            }
            Message::Audio(audio) => {
                assert!(!audio_seen, "the audio arrived twice");
                assert_eq!(audio.timestamp_ns, audio_at);
                audio_seen = true;
            }
            Message::Video(_) => panic!("a frame arrived whole"),
            _ => {}
        }
    }
    assert_eq!(next_part, None, "the last frame was incomplete");
    assert!(audio_seen, "the audio never arrived");
    assert!(
        frames_after >= 6,
        "{frames_after} of {frames} frames arrived after the audio queued behind them"
    );
}

#[test]
fn a_receiver_that_falls_behind_loses_video_stamped_apart_from_its_audio() {
    let _cores = busy_cores();
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "lagging-apart");
    // Whole frames, so each is one message with audio queued between them.
    let _stream = hand_receiver(&sender, released_receiver_codecs());

    // A source whose clock restarted: its video is stamped ten seconds
    // behind the audio beside it. Not reading, as above: the sender drops
    // video once 500 ms of it is queued, whatever the audio's timestamps.
    let start = engine::clock::now();
    let silence = [0f32; 480];
    let dropped = || sender.receivers().first().map_or(0, |r| r.dropped_frames);
    for i in 0..240u32 {
        let at = start + u64::from(i) * 16_666_667;
        sender.push_audio(0, &[&silence, &silence], 480, 48_000, at + 10_000 * MS);
        push_noise(&sender, i, at);
        std::thread::sleep(Duration::from_millis(6));
        if dropped() > 0 {
            break;
        }
    }
    assert!(
        dropped() > 0,
        "no video dropped for a receiver that reads none: {:?}",
        sender.receivers()
    );
}

#[test]
fn the_queue_reads_as_long_as_what_waits_in_it_with_video_stamped_apart_from_audio() {
    let _cores = busy_cores();
    let discovery = Arc::new(Discovery::new().unwrap());
    // Video ten seconds behind its audio as above, then ten seconds ahead.
    let apart = 10_000 * MS;
    for (name, video_late, audio_late) in [("queued-behind", 0, apart), ("queued-ahead", apart, 0)]
    {
        let sender = sender(&discovery, name);
        let _stream = hand_receiver(&sender, released_receiver_codecs());

        // For a receiver that reads nothing, the queue is read after each
        // audio packet and again once the frame after it has had time to
        // be queued, so with audio newest and with video newest, until the
        // first frame is dropped.
        let start = engine::clock::now();
        let silence = [0f32; 480];
        let receiver = || sender.receivers().first().cloned();
        let queued = || receiver().map_or(0, |r| r.queued_ms);
        let mut readings = Vec::new();
        for i in 0..240u32 {
            let at = start + u64::from(i) * 16_666_667;
            sender.push_audio(0, &[&silence, &silence], 480, 48_000, at + audio_late);
            readings.push(queued());
            push_noise(&sender, i, at + video_late);
            std::thread::sleep(Duration::from_millis(6));
            if receiver().is_none_or(|r| r.dropped_frames > 0) {
                break;
            }
            readings.push(queued());
        }
        // By then 500 ms of video waits, and as much audio. No reading is
        // the ten seconds between the two, and none falls back to nothing
        // once half of that waited.
        let last = *readings.last().unwrap();
        assert!((400..=700).contains(&last), "{name}: {readings:?}");
        assert!(readings.iter().all(|&ms| ms <= 700), "{name}: {readings:?}");
        let half = readings.iter().position(|&ms| ms >= 250).unwrap();
        assert!(
            readings[half..].iter().all(|&ms| ms >= 100),
            "{name}: {readings:?}"
        );
    }
}

/// A sender written by hand for a real receiver: handshake done, clock
/// synced, the receiver connected. Returns the receiver's Hello too.
fn hand_sender(sink: &Arc<Recorder>) -> (TcpStream, Receiver, Hello) {
    let (stream, receiver, hello, _) = hand_sender_for(
        sink,
        true,
        engine::AudioWanted::Track(AUDIO_TRACK),
        vec![Codec::Jpeg],
    );
    (stream, receiver, hello)
}

/// [`hand_sender`] for a receiver that wants `video` and `audio`, from a
/// sender that lists `codecs`. Also returns what the receiver sent between
/// the Hellos and its first Ping.
fn hand_sender_for(
    sink: &Arc<Recorder>,
    video: bool,
    audio: engine::AudioWanted,
    codecs: Vec<Codec>,
) -> (TcpStream, Receiver, Hello, Vec<Message>) {
    hand_sender_with(sink, video, audio, codecs, Duration::ZERO)
}

/// [`hand_sender_for`] whose first Pong reaches the receiver `pong_held`
/// after it was stamped, as when the receiver is slow to read it.
fn hand_sender_with(
    sink: &Arc<Recorder>,
    video: bool,
    audio: engine::AudioWanted,
    codecs: Vec<Codec>,
    pong_held: Duration,
) -> (TcpStream, Receiver, Hello, Vec<Message>) {
    let discovery = Arc::new(Discovery::new().unwrap());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let receiver = Receiver::start(
        ReceiverConfig {
            id: "test-receiver".into(),
            name: "test receiver".into(),
            target: Target::Manual(format!("127.0.0.1:{port}")),
            bind: None,
            pairing: None,
            video,
            audio,
            hold: HOLD,
        },
        sink.clone(),
        discovery,
    )
    .expect("receiver starts");
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let hello = proto::read_hello(&mut stream).unwrap().unwrap();
    proto::write_message(
        &mut stream,
        &Message::Hello(Hello {
            protocol: proto::PROTOCOL_VERSION,
            plugin_version: "1.1.3".into(),
            id: "hand-sender".into(),
            name: "hand sender".into(),
            codecs,
            auth: proto::announce::Auth::Open,
        }),
    )
    .unwrap();
    let mut before_ping = Vec::new();
    let ping = loop {
        match proto::read_message(&mut stream).unwrap() {
            Some(Message::Ping(ping)) => break ping,
            Some(other) => before_ping.push(other),
            None => panic!("closed before its first Ping"),
        }
    };
    let now = engine::clock::now();
    std::thread::sleep(pong_held);
    proto::write_message(
        &mut stream,
        &Message::Pong(proto::Pong {
            t1: ping.t1,
            t2: now,
            t3: now,
        }),
    )
    .unwrap();
    sink.wait_for("Connected", |e| {
        e.iter()
            .any(|e| matches!(e, Event::Status(Status::Connected { .. })))
    });
    (stream, receiver, hello, before_ping)
}

/// A flat 640×360 I420 frame of luma `luma`, coded in parts.
fn frame_parts(luma: u8) -> Vec<(u16, bool, Vec<u8>)> {
    let (w, h) = (640usize, 360usize);
    let y = vec![luma; w * h];
    let uv = vec![128u8; (w / 2) * (h / 2)];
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
    let mut parts = Vec::new();
    engine::media::jpeg::Encoder::new()
        .unwrap()
        .encode_parts(&frame, 90, &mut Vec::new(), &mut |part| {
            parts.push((part.index, part.last, part.data.to_vec()))
        })
        .unwrap();
    parts
}

fn send_parts(stream: &mut TcpStream, timestamp_ns: u64, parts: &[(u16, bool, Vec<u8>)]) {
    write_parts(stream, timestamp_ns, parts, false).unwrap();
}

fn write_parts(
    stream: &mut TcpStream,
    timestamp_ns: u64,
    parts: &[(u16, bool, Vec<u8>)],
    tiles: bool,
) -> std::io::Result<()> {
    for (index, last, data) in parts {
        proto::write_message(
            stream,
            &Message::VideoPart(proto::VideoPart {
                timestamp_ns,
                index: *index,
                last: *last,
                tiles,
                data: data.clone(),
            }),
        )?;
    }
    Ok(())
}

#[test]
fn sound_reaches_the_sink_before_the_remaining_jpeg_strips() {
    if !several_cores() {
        return; // A single encoder lane can emit the entire frame as one part.
    }
    for tiles in [false, true] {
        let sink = Arc::new(Recorder::default());
        let (mut stream, _receiver, _) = hand_sender(&sink);
        let parts = if tiles {
            noise_tiles(640, 360, 7)
        } else {
            frame_parts(120)
        };
        assert!(parts.len() > 1);
        proto::write_message(
            &mut stream,
            &Message::StreamInfo(proto::StreamInfo {
                codec: Codec::Jpeg,
                video: None,
                audio_tracks: 1 << AUDIO_TRACK,
            }),
        )
        .unwrap();
        let now = engine::clock::now();
        write_parts(&mut stream, now, &parts[..1], tiles).unwrap();
        proto::write_message(
            &mut stream,
            &Message::Audio(proto::Audio {
                timestamp_ns: now,
                track: AUDIO_TRACK,
                sample_rate: 48_000,
                channels: 1,
                frames: 4,
                data: 0.5f32.to_le_bytes().repeat(4),
            }),
        )
        .unwrap();
        // Withhold the rest until the receiver has delivered the audio.
        // This checks the ordering without a timing or socket-buffer race.
        let early = sink.wait_for("sound between strips", |e| !first_samples(e).is_empty());
        assert_eq!(first_samples(&early), [0.5]);
        assert_eq!(video_count(&early), 0);

        write_parts(&mut stream, now, &parts[1..], tiles).unwrap();
        let complete = sink.wait_for("the completed frame", |e| video_count(e) != 0);
        assert_eq!(video_count(&complete), 1);
        assert_eq!(first_samples(&complete), [0.5]);
    }
}

#[test]
fn a_receiver_shows_frames_in_parts_and_drops_one_missing_its_last_part() {
    let sink = Arc::new(Recorder::default());
    let (mut stream, receiver, hello) = hand_sender(&sink);
    assert!(
        hello.codecs.contains(&Codec::JpegStrips),
        "the receiver does not ask for parts: {:?}",
        hello.codecs
    );

    let unfinished = frame_parts(60);
    if several_cores() {
        assert!(unfinished.len() > 1);
        send_parts(
            &mut stream,
            engine::clock::now(),
            &unfinished[..unfinished.len() - 1],
        );
    }
    send_parts(&mut stream, engine::clock::now(), &frame_parts(120));
    // The next frame goes once this one is shown. Sent while this one
    // still decodes, as on a loaded machine, it can finish first, or find
    // this one late (stamped before its encode) and have it given up:
    // either way this one is rightly not shown.
    sink.wait_for("the first frame", |e| !Recorder::videos(e).is_empty());
    send_parts(&mut stream, engine::clock::now(), &frame_parts(180));

    let events = sink.wait_for("two frames", |e| Recorder::videos(e).len() >= 2);
    let lumas: Vec<u8> = Recorder::videos(&events).iter().map(|v| v.1).collect();
    assert!(
        lumas.len() == 2 && lumas[0].abs_diff(120) <= 2 && lumas[1].abs_diff(180) <= 2,
        "shown: {lumas:?}"
    );
    if several_cores() {
        let deadline = Instant::now() + WAIT;
        while receiver.stats().map_or(0, |s| s.dropped_frames) == 0 {
            assert!(
                Instant::now() < deadline,
                "the unfinished frame was not counted"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn a_receiver_shows_whole_frames_from_a_sender_that_sends_no_parts() {
    let sink = Arc::new(Recorder::default());
    let (mut stream, _receiver, _) = hand_sender(&sink);
    let jpeg: Vec<u8> = frame_parts(90).into_iter().flat_map(|p| p.2).collect();
    proto::write_message(
        &mut stream,
        &Message::Video(proto::Video {
            timestamp_ns: engine::clock::now(),
            keyframe: true,
            catch_up: false,
            data: jpeg,
            alpha: Vec::new(),
        }),
    )
    .unwrap();
    let events = sink.wait_for("the frame", |e| !Recorder::videos(e).is_empty());
    assert!(Recorder::videos(&events)[0].1.abs_diff(90) <= 2);
}

/// The receiver's first clock exchange alone places the sender's clock
/// until the second, and is off by half of whatever held its Pong up. The
/// frames of that time then read as arriving before they were captured, a
/// transit of 0, which became the floor for the whole connection: every
/// later report read as queueing by its whole transit.
#[test]
fn a_late_first_pong_does_not_set_the_transit_floor() {
    let sink = Arc::new(Recorder::default());
    // The clock starts 5 ms off, and settles half a second after the
    // second exchange (10 ms at the 20 ms a second it moves).
    let (mut stream, _receiver, ..) = hand_sender_with(
        &sink,
        true,
        engine::AudioWanted::Track(AUDIO_TRACK),
        vec![Codec::Jpeg, Codec::Reports],
        Duration::from_millis(10),
    );
    let jpeg: Vec<u8> = frame_parts(90).into_iter().flat_map(|p| p.2).collect();
    let writer = Mutex::new(stream.try_clone().unwrap());
    let done = AtomicBool::new(false);
    let mut reports = Vec::new();
    std::thread::scope(|scope| {
        // A steady 50 frames a second, each 2 ms on its way. Steady,
        // because a receiver that gets nothing for 200 ms pings at once,
        // without a report.
        scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                let video = proto::Video {
                    timestamp_ns: engine::clock::now() - 2 * MS,
                    keyframe: true,
                    catch_up: false,
                    data: jpeg.clone(),
                    alpha: Vec::new(),
                };
                if proto::write_message(&mut *writer.lock().unwrap(), &Message::Video(video))
                    .is_err()
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        // Five reports: the fifth covers the frames from 2.0 s on.
        let deadline = Instant::now() + WAIT;
        while reports.len() < 5 && Instant::now() < deadline {
            match proto::read_message(&mut stream) {
                Ok(Some(Message::Ping(ping))) => {
                    let now = engine::clock::now();
                    let pong = Message::Pong(proto::Pong {
                        t1: ping.t1,
                        t2: now,
                        t3: now,
                    });
                    if proto::write_message(&mut *writer.lock().unwrap(), &pong).is_err() {
                        break;
                    }
                }
                Ok(Some(Message::ReceiverReport(report))) => reports.push(report),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        done.store(true, Ordering::Release);
    });
    assert_eq!(reports.len(), 5, "the connection ended early: {reports:?}");
    let last = reports[4];
    assert!(
        last.frames > 0 && last.transit_floor_us >= 1_000,
        "the floor is not the frames' 2 ms: {reports:?}"
    );
}

#[test]
fn a_source_whose_timestamps_restart_keeps_being_shown() {
    let sink = Arc::new(Recorder::default());
    let (mut stream, _receiver, _) = hand_sender(&sink);
    let now = engine::clock::now();
    // A device reopened: its clock starts again ten seconds behind.
    let frames = [
        (60, now + 10_000_000_000),
        (120, now),
        (180, now + 17_000_000),
    ];
    // Let each frame reach the sink before sending the next. Otherwise a
    // busy runner can fill both JPEG buffers and drop the last frame for
    // reasons unrelated to the timestamp restart.
    for (i, (luma, timestamp_ns)) in frames.into_iter().enumerate() {
        send_parts(&mut stream, timestamp_ns, &frame_parts(luma));
        let events = sink.wait_for("the next frame across a timestamp restart", |e| {
            Recorder::videos(e).len() > i
        });
        let shown = Recorder::videos(&events);
        assert!(
            shown[i].1.abs_diff(luma) <= 2,
            "expected luma {luma}, shown: {shown:?}"
        );
    }
}

#[test]
fn a_frame_whose_first_part_is_framed_wrongly_is_counted_dropped() {
    if !several_cores() {
        return;
    }
    let sink = Arc::new(Recorder::default());
    let (mut stream, receiver, _) = hand_sender(&sink);
    send_parts(&mut stream, engine::clock::now(), &frame_parts(60));
    sink.wait_for("the first frame", |e| !Recorder::videos(e).is_empty());
    // The first of several parts, claiming to be the last.
    let (index, _, data) = frame_parts(90).swap_remove(0);
    send_parts(&mut stream, engine::clock::now(), &[(index, true, data)]);
    std::thread::sleep(Duration::from_millis(20));
    send_parts(&mut stream, engine::clock::now(), &frame_parts(120));

    let events = sink.wait_for("the next frame", |e| Recorder::videos(e).len() >= 2);
    let lumas: Vec<u8> = Recorder::videos(&events).iter().map(|v| v.1).collect();
    assert!(
        lumas.len() == 2 && lumas[1].abs_diff(120) <= 2,
        "shown: {lumas:?}"
    );
    let deadline = Instant::now() + WAIT;
    while receiver.stats().map_or(0, |s| s.dropped_frames) == 0 {
        assert!(Instant::now() < deadline, "the bad frame was not counted");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_restarted_sender_is_listed_once_at_its_new_port() {
    let discovery = Arc::new(Discovery::new().unwrap());
    // This is the one test that reads what is announced, and announcements
    // reach every process on the network: under a fixed name, two runs of
    // these tests at once listed each other's sender. So the name, and
    // with it the id, is this process's own.
    let name = format!("restarted-{}", std::process::id());
    // OBS restarts a sender under the same id, on a new port, whenever its
    // codec changes.
    for _ in 0..2 {
        let old = sender(&discovery, &name);
        std::thread::sleep(Duration::from_secs(2));
        drop(old);
    }
    let sender = sender(&discovery, &name);
    // Long enough for the announcement to be probed, renamed on a
    // conflict and resolved again.
    std::thread::sleep(Duration::from_secs(5));
    let listed: Vec<u16> = discovery
        .peers()
        .iter()
        .filter(|p| p.announce.name == name)
        .map(|p| p.port)
        .collect();
    assert_eq!(listed, [sender.port()]);
}

// ---- audio-only receivers ----

fn audio_receiver(
    discovery: &Arc<Discovery>,
    port: u16,
    sink: Arc<Recorder>,
    video: bool,
    audio: engine::AudioWanted,
) -> Receiver {
    Receiver::start(
        ReceiverConfig {
            id: format!("audio-{video}-{audio:?}"),
            name: format!("audio {video} {audio:?}"),
            target: Target::Manual(format!("127.0.0.1:{port}")),
            bind: None,
            pairing: None,
            video,
            audio,
            hold: HOLD,
        },
        sink,
        discovery.clone(),
    )
    .expect("receiver starts")
}

fn video_count(events: &[Event]) -> usize {
    Recorder::videos(events).len()
}

#[test]
fn an_audio_only_receiver_gets_its_track_and_no_video_beside_a_video_receiver() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let counts = Arc::new(Mutex::new(Vec::new()));
    let sender = {
        let counts = counts.clone();
        Sender::start(
            SenderConfig {
                id: "test-sender-subscribe".into(),
                name: "subscribe".into(),
                port: 0,
                bind: None,
                pairing: None,
                codec: Codec::Jpeg,
                quality: 90,
                adaptive_quality: false,
                has_video: true,
                audio_tracks: 0b11,
                tile_tolerance: Default::default(),
            },
            &discovery,
            move |r| counts.lock().unwrap().push(r),
        )
        .unwrap()
    };
    let video = Arc::new(Recorder::default());
    let audio = Arc::new(Recorder::default());
    let silent = Arc::new(Recorder::default());
    let _video = audio_receiver(
        &discovery,
        sender.port(),
        video.clone(),
        true,
        engine::AudioWanted::Track(0),
    );
    let _audio = audio_receiver(
        &discovery,
        sender.port(),
        audio.clone(),
        false,
        engine::AudioWanted::Only(1),
    );
    let _silent = audio_receiver(
        &discovery,
        sender.port(),
        silent.clone(),
        true,
        engine::AudioWanted::None,
    );
    wait_connected(&sender, &[&video, &audio, &silent]);

    let mut listed: Vec<(bool, u8)> = sender
        .receivers()
        .iter()
        .map(|r| (r.video, r.tracks))
        .collect();
    listed.sort();
    assert_eq!(listed, [(false, 0b10), (true, 0), (true, 0b11)]);
    assert_eq!(
        counts.lock().unwrap().last(),
        Some(&engine::Receivers { all: 3, video: 2 })
    );

    let now = engine::clock::now();
    for i in 0..5u8 {
        push_frame(&sender, 60 + i * 10, now + u64::from(i) * 16 * MS);
        for track in [0u8, 1] {
            let samples = [f32::from(track) + 0.5; 4];
            sender.push_audio(track, &[&samples], 4, 48_000, now + u64::from(i) * 16 * MS);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    video.wait_for("video", |e| video_count(e) >= 1);
    silent.wait_for("video", |e| video_count(e) >= 1);
    audio.wait_for("track 2", |e| first_samples(e).len() >= 5);
    // Anything else on its way arrives meanwhile.
    std::thread::sleep(Duration::from_millis(200));
    let audio_events = audio.wait_for("nothing", |_| true);
    assert_eq!(first_samples(&audio_events).len(), 5);
    assert_eq!(video_count(&audio_events), 0, "no video for audio only");
    assert!(first_samples(&audio_events).iter().all(|&s| s == 1.5));
    let video_events = video.wait_for("track 1", |e| first_samples(e).len() >= 5);
    assert!(first_samples(&video_events).iter().all(|&s| s == 0.5));
    assert!(first_samples(&silent.wait_for("nothing", |_| true)).is_empty());
    assert!(audio_events.iter().any(|e| matches!(
        e,
        Event::Status(Status::Connected {
            unwanted_video: false,
            ..
        })
    )));
}

/// A receiver written by hand that subscribes before its first Ping.
fn subscribed_hand_receiver(sender: &Sender, subscribe: proto::Subscribe) -> TcpStream {
    subscribed_hand_receiver_listing(sender, subscribe, released_receiver_codecs())
}

/// [`subscribed_hand_receiver`] that lists `codecs` in its Hello.
fn subscribed_hand_receiver_listing(
    sender: &Sender,
    subscribe: proto::Subscribe,
    codecs: Vec<Codec>,
) -> TcpStream {
    let before = sender.receiver_count();
    let mut stream = TcpStream::connect(("127.0.0.1", sender.port())).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    proto::write_message(
        &mut stream,
        &Message::Hello(Hello {
            protocol: proto::PROTOCOL_VERSION,
            plugin_version: "hand".into(),
            id: "hand".into(),
            name: "hand".into(),
            codecs,
            auth: proto::announce::Auth::Open,
        }),
    )
    .unwrap();
    let Some(Message::Hello(hello)) = proto::read_message(&mut stream).unwrap() else {
        panic!("no Hello");
    };
    assert!(hello.codecs.contains(&Codec::Subscribe));
    proto::write_message(&mut stream, &Message::Subscribe(subscribe)).unwrap();
    proto::write_message(&mut stream, &Message::Ping(proto::Ping { t1: 1 })).unwrap();
    let deadline = Instant::now() + WAIT;
    while sender.receiver_count() == before {
        assert!(Instant::now() < deadline, "never registered");
        std::thread::sleep(Duration::from_millis(10));
    }
    stream
}

#[test]
fn adaptive_bitrate_uses_each_video_report_once_and_ignores_audio_only_peers() {
    let sender = Sender::listen(
        SenderConfig {
            id: own("adaptive"),
            name: "adaptive".into(),
            port: 0,
            bind: Some("127.0.0.1".parse().unwrap()),
            pairing: None,
            codec: Codec::Hevc,
            quality: 90,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 1,
            tile_tolerance: Default::default(),
        },
        |_| {},
    )
    .unwrap();
    let mut audio = subscribed_hand_receiver(
        &sender,
        proto::Subscribe {
            video: false,
            tracks: 1,
        },
    );
    let mut video = hand_receiver(&sender, released_receiver_codecs());
    let deadline = Instant::now() + WAIT;
    while sender.receiver_count() != 2 {
        assert!(
            Instant::now() < deadline,
            "second receiver never registered"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Let the decoder startup window pass before reporting congestion.
    std::thread::sleep(Duration::from_millis(1100));
    let report = |stream: &mut TcpStream, takes_video: bool| {
        proto::write_message(
            stream,
            &Message::ReceiverReport(proto::ReceiverReport {
                frames: 20,
                transit_p50_us: 200_000,
                ..Default::default()
            }),
        )
        .unwrap();
        while !sender
            .receivers()
            .iter()
            .any(|r| r.video == takes_video && r.report.is_some())
        {
            assert!(Instant::now() < deadline, "missing feedback");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let mut rate = engine::sender::Bitrate::new(100_000);
    report(&mut audio, false);
    assert_eq!(rate.update(&sender), None);
    report(&mut video, true);
    std::thread::sleep(Duration::from_millis(25));
    assert_eq!(rate.update(&sender), Some(12_000));
    std::thread::sleep(Duration::from_millis(25));
    assert_eq!(rate.update(&sender), None);
    assert_eq!(rate.kbps(), 12_000);
}

#[test]
fn an_audio_only_receiver_gets_no_video_bytes_and_starts_no_encoder() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "audio only");
    let mut stream = subscribed_hand_receiver(
        &sender,
        proto::Subscribe {
            video: false,
            tracks: 0b1,
        },
    );
    let now = engine::clock::now();
    for i in 0..10u64 {
        push_frame(&sender, 100, now + i * 16 * MS);
        sender.push_audio(0, &[&[0.25; 4]], 4, 48_000, now + i * 16 * MS);
        sender.push_audio(1, &[&[0.75; 4]], 4, 48_000, now + i * 16 * MS);
        std::thread::sleep(Duration::from_millis(5));
    }
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut audio = Vec::new();
    loop {
        match proto::read_message(&mut stream) {
            Ok(Some(Message::Audio(a))) => audio.push(a.track),
            Ok(Some(Message::Video(_) | Message::VideoPart(_))) => panic!("video sent"),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    assert_eq!(audio, [0; 10], "track 1 only, every packet");
    // The encoder never ran: no frame was taken, so none was dropped or
    // timed.
    assert_eq!(sender.dropped_frames(), 0);
}

#[test]
fn an_audio_only_receiver_subscribes_before_its_ping_and_never_lists_strips() {
    let sink = Arc::new(Recorder::default());
    let (_stream, _receiver, hello, before_ping) = hand_sender_for(
        &sink,
        false,
        engine::AudioWanted::Only(2),
        vec![Codec::Jpeg, Codec::Subscribe],
    );
    assert_eq!(
        hello.codecs,
        [
            Codec::Hevc,
            Codec::H264,
            Codec::Jpeg,
            Codec::AudioTiming,
            Codec::AudioSilence,
        ]
    );
    assert_eq!(
        before_ping,
        [Message::Subscribe(proto::Subscribe {
            video: false,
            tracks: 0b100,
        })]
    );
}

#[test]
fn jpeg_with_sound_reports_before_the_first_regular_ping() {
    // Check wire order, independent of how fast the scheduler runs this test.
    // The handshake ping and its answer have already passed.
    for (video, audio, early) in [
        (true, engine::AudioWanted::Track(0), true),
        (true, engine::AudioWanted::None, false),
        (false, engine::AudioWanted::Track(0), false),
    ] {
        let sink = Arc::new(Recorder::default());
        let (mut stream, _receiver, _, _) = hand_sender_for(
            &sink,
            video,
            audio,
            vec![Codec::Jpeg, Codec::Subscribe, Codec::Reports],
        );
        if early {
            let Some(Message::ReceiverReport(report)) = proto::read_message(&mut stream).unwrap()
            else {
                panic!("expected an early capacity report");
            };
            // No frames yet, so the sender must still wait for an estimate.
            assert_eq!(report.capacity_kbps, 0);
        }
        assert!(matches!(
            proto::read_message(&mut stream).unwrap(),
            Some(Message::Ping(_))
        ));
    }
}

#[test]
fn a_receiver_that_wants_everything_sends_no_subscribe() {
    let sink = Arc::new(Recorder::default());
    let (.., before_ping) = hand_sender_for(
        &sink,
        true,
        engine::AudioWanted::Track(3),
        vec![Codec::Jpeg, Codec::Subscribe],
    );
    assert!(before_ping.is_empty(), "{before_ping:?}");
}

/// Against a 1.2.x sender, which knows no Subscribe and sends everything,
/// an audio-only receiver still plays its track and drops the video
/// undecoded.
#[test]
fn an_audio_only_receiver_plays_its_track_from_a_sender_that_sends_everything() {
    let sink = Arc::new(Recorder::default());
    let (mut stream, _receiver, _, before_ping) = hand_sender_for(
        &sink,
        false,
        engine::AudioWanted::Only(1),
        vec![Codec::Jpeg],
    );
    assert!(before_ping.is_empty(), "no Subscribe to an older sender");
    let connected = sink.wait_for("Connected", |e| {
        e.iter()
            .any(|e| matches!(e, Event::Status(Status::Connected { .. })))
    });
    assert!(connected.iter().any(|e| matches!(
        e,
        Event::Status(Status::Connected {
            unwanted_video: true,
            ..
        })
    )));
    proto::write_message(
        &mut stream,
        &Message::StreamInfo(proto::StreamInfo {
            codec: Codec::Jpeg,
            video: None,
            audio_tracks: 0b11,
        }),
    )
    .unwrap();
    let now = engine::clock::now();
    let jpeg = {
        let parts = frame_parts(90);
        parts
            .into_iter()
            .flat_map(|(_, _, d)| d)
            .collect::<Vec<u8>>()
    };
    for i in 0..3u64 {
        proto::write_message(
            &mut stream,
            &Message::Video(proto::Video {
                timestamp_ns: now + i * 16 * MS,
                keyframe: true,
                catch_up: false,
                data: jpeg.clone(),
                alpha: Vec::new(),
            }),
        )
        .unwrap();
        for track in [0u8, 1] {
            let samples = [f32::from(track) + 0.5; 4];
            proto::write_message(
                &mut stream,
                &Message::Audio(proto::Audio {
                    timestamp_ns: now + i * 16 * MS,
                    track,
                    sample_rate: 48_000,
                    channels: 1,
                    frames: 4,
                    data: samples.iter().flat_map(|s| s.to_le_bytes()).collect(),
                }),
            )
            .unwrap();
        }
    }
    sink.wait_for("track 2", |e| first_samples(e).len() >= 3);
    // Anything else on its way arrives meanwhile.
    std::thread::sleep(Duration::from_millis(200));
    let events = sink.wait_for("nothing", |_| true);
    assert_eq!(first_samples(&events), [1.5; 3]);
    assert_eq!(video_count(&events), 0);
}

#[test]
fn only_plays_its_track_or_nothing_while_track_falls_back() {
    use engine::AudioWanted::{None as NoAudio, Only, Track};
    assert_eq!(Only(2).playing(0b011), None);
    assert_eq!(Only(1).playing(0b011), Some(1));
    assert_eq!(Track(2).playing(0b011), Some(0));
    assert_eq!(NoAudio.playing(0b011), None);
    assert_eq!(Only(7).playing(0xff), None);
}

// ---- another path when the one in use goes silent ----

/// A TCP relay that can go silent in both directions without closing
/// anything, as a path does when its cable is pulled: one path to a sender.
struct Path {
    addr: SocketAddr,
    silent: Arc<AtomicBool>,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    sockets: Arc<Mutex<Vec<TcpStream>>>,
    threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: Option<JoinHandle<()>>,
}

impl Path {
    fn to(upstream: SocketAddr) -> Path {
        Path::listen("127.0.0.1:0", upstream, Duration::ZERO)
    }

    /// A path on every address whose bytes from the sender arrive `delay`
    /// late: a slower path, as Wi-Fi is beside a cable, and a round trip
    /// whose halves differ.
    fn slow(upstream: SocketAddr, delay: Duration) -> Path {
        Path::listen("[::]:0", upstream, delay)
    }

    fn listen(on: &str, upstream: SocketAddr, delay: Duration) -> Path {
        let listener = std::net::TcpListener::bind(on).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let silent = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let sockets = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
        let threads = Arc::new(Mutex::new(Vec::new()));
        let accept = {
            let (silent, accepted, stop, sockets, threads) = (
                silent.clone(),
                accepted.clone(),
                stop.clone(),
                sockets.clone(),
                threads.clone(),
            );
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let Ok((client, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    };
                    client.set_nonblocking(false).unwrap();
                    let Ok(server) = TcpStream::connect(upstream) else {
                        continue;
                    };
                    accepted.fetch_add(1, Ordering::AcqRel);
                    let mut list = sockets.lock().unwrap();
                    list.push(client.try_clone().unwrap());
                    list.push(server.try_clone().unwrap());
                    for (from, to, delay) in [
                        (
                            client.try_clone().unwrap(),
                            server.try_clone().unwrap(),
                            Duration::ZERO,
                        ),
                        (
                            server.try_clone().unwrap(),
                            client.try_clone().unwrap(),
                            delay,
                        ),
                    ] {
                        let (silent, stop) = (silent.clone(), stop.clone());
                        threads.lock().unwrap().push(std::thread::spawn(move || {
                            relay(from, to, &silent, &stop, delay)
                        }));
                    }
                }
            })
        };
        Path {
            addr,
            silent,
            accepted,
            stop,
            sockets,
            threads,
            accept: Some(accept),
        }
    }

    fn set_silent(&self, silent: bool) {
        self.silent.store(silent, Ordering::Release);
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::Acquire)
    }
}

/// Copies `from` to `to`, each read `delay` after it was read. While the
/// path is silent it holds what it read and reads nothing more, so what is
/// sent backs up into the sender's socket, as it does behind a pulled
/// cable.
fn relay(
    mut from: TcpStream,
    mut to: TcpStream,
    silent: &AtomicBool,
    stop: &AtomicBool,
    delay: Duration,
) {
    let hold = || {
        while silent.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let (tx, rx) = std::sync::mpsc::channel::<(Instant, Vec<u8>)>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                hold();
                match from.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        if tx.send((Instant::now(), buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });
        for (read_at, bytes) in rx {
            std::thread::sleep((read_at + delay).saturating_duration_since(Instant::now()));
            hold();
            if to.write_all(&bytes).is_err() {
                break;
            }
        }
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
}

impl Drop for Path {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        for socket in self.sockets.lock().unwrap().iter() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        for thread in self.threads.lock().unwrap().drain(..) {
            let _ = thread.join();
        }
    }
}

/// The id a path test announces and looks up its sender under: `id`, with
/// this process's own. Announcements reach every process on the network,
/// and discovery keeps one entry per id, so under a fixed id two runs of
/// these tests at once were handed each other's sender.
fn own(id: &str) -> String {
    format!("{id}-{}", std::process::id())
}

// The relay announces this sender only when the test makes the
// alternate path available. Its Hello must match that announcement.
fn path_sender(id: &str, name: &str, adaptive_quality: bool) -> Sender {
    Sender::listen(
        SenderConfig {
            id: own(id),
            name: name.into(),
            port: 0,
            bind: None,
            pairing: None,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality,
            has_video: true,
            audio_tracks: 0b11,
            tile_tolerance: Default::default(),
        },
        |_| {},
    )
    .unwrap()
}

#[test]
fn a_reused_port_cannot_substitute_another_sender() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let other = path_sender("different", "other", false);
    let sink = Arc::new(Recorder::default());
    let _receiver = path_receiver(
        &discovery,
        "expected",
        ([127, 0, 0, 1], other.port()).into(),
        sink.clone(),
    );
    let events = sink.wait_for("wrong sender", |events| events.iter().any(|e| matches!(e, Event::Status(Status::Disconnected(reason)) if reason.contains("another sender"))));
    assert!(connections(&events).is_empty());
    assert_eq!(other.receiver_count(), 0);
}

/// A receiver of the sender announced as `id`, which it last reached at
/// `remembered`.
fn path_receiver(
    discovery: &Arc<Discovery>,
    id: &str,
    remembered: SocketAddr,
    sink: Arc<Recorder>,
) -> Receiver {
    Receiver::start(
        ReceiverConfig {
            id: format!("receiver-{id}"),
            name: format!("receiver {id}"),
            target: Target::Discovered {
                id: own(id),
                remembered: Some(remembered),
            },
            bind: None,
            pairing: None,
            video: true,
            audio: engine::AudioWanted::Track(AUDIO_TRACK),
            hold: HOLD,
        },
        sink,
        discovery.clone(),
    )
    .expect("receiver starts")
}

/// Announces the sender at `port` under `id` on every interface and waits
/// until discovery has it: the sender's other addresses.
fn announce_other_paths(discovery: &Discovery, id: &str, port: u16) -> engine::Announcer {
    let id = &own(id);
    let announcer = discovery
        .announce(
            &proto::announce::Announce {
                id: id.into(),
                name: id.into(),
                protocol: proto::PROTOCOL_VERSION,
                auth: proto::announce::Auth::Open,
                codecs: vec![Codec::Jpeg],
                has_audio: true,
                has_video: true,
                version: "test".into(),
            },
            port,
            None,
        )
        .unwrap();
    let deadline = Instant::now() + WAIT;
    while discovery.find(id).is_none_or(|p| p.addresses.is_empty()) {
        assert!(
            Instant::now() < deadline,
            "discovery never found the announcement"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    announcer
}

fn connections(events: &[Event]) -> Vec<Status> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Status(status @ Status::Connected { .. }) => Some(status.clone()),
            _ => None,
        })
        .collect()
}

/// Sets its flag when dropped, so the threads of a scope that stop on it
/// stop when the test fails instead of keeping the scope open forever.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Pushes a frame every 16 ms, stamped with the time, until `stop`.
fn push_frames(sender: &Sender, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        push_frame(sender, 100, engine::clock::now());
        std::thread::sleep(Duration::from_millis(16));
    }
}

/// Waits until a frame captured at or after `since_ns` is shown.
///
/// A receiver stamps a frame with its capture time by its estimate of the
/// sender's clock, which early in a connection can run ahead by half its
/// first exchange's round trip: a frame from just before `since_ns` can
/// then read as after it, and so can one shown already. So this suits a
/// moment when no frame is on its way; for a receiver that moved, see
/// [`wait_for_frame_over_connection`].
fn wait_for_frame_since(sink: &Recorder, since_ns: u64) -> Vec<Event> {
    sink.wait_for("a frame captured since", |e| {
        Recorder::videos(e).iter().any(|&(t, _)| t >= since_ns)
    })
}

/// Waits until a frame is shown after the receiver's connection number
/// `nth` came up: video over the path it moved to, when the path before
/// went silent and can have carried nothing since.
fn wait_for_frame_over_connection(sink: &Recorder, nth: usize) -> Vec<Event> {
    sink.wait_for("a frame over the next connection", |events| {
        let mut connected = 0;
        events.iter().any(|event| match event {
            Event::Status(Status::Connected { .. }) => {
                connected += 1;
                false
            }
            Event::Video { .. } => connected >= nth,
            _ => false,
        })
    })
}

#[test]
fn a_receiver_whose_path_goes_silent_moves_to_another_within_a_second() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = path_sender("failover-paths", "failover", false);
    let wired = Path::to(([127, 0, 0, 1], sender.port()).into());
    let sink = Arc::new(Recorder::default());
    // Discovery does not know the sender's other addresses yet, so the
    // receiver connects over the remembered one, which can go silent.
    let id = "failover-paths";
    let receiver = path_receiver(&discovery, id, wired.addr, sink.clone());
    wait_connected(&sender, &[&sink]);
    let _others = announce_other_paths(&discovery, id, sender.port());

    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        scope.spawn(|| push_frames(&sender, &stop));
        wait_for_frame_since(&sink, engine::clock::now());

        let silent_at = Instant::now();
        wired.set_silent(true);
        let events = wait_for_frame_over_connection(&sink, 2);
        let frozen = silent_at.elapsed();
        eprintln!("frames again {frozen:?} after the path went silent");
        // Quiet for 500 ms, then a handshake on the other path. In OBS the
        // pacer then waits 1 s more for the new connection: the plan's
        // bound is 2 s in all.
        assert!(
            frozen < Duration::from_millis(1000),
            "frozen for {frozen:?}"
        );
        assert_eq!(clears(&events), 0, "blanked: {events:?}");
        assert!(!disconnected(&events), "{events:?}");
        let connected = connections(&events);
        assert_eq!(connected.len(), 2, "{connected:?}");
        let Status::Connected {
            addr, failed_over, ..
        } = &connected[1]
        else {
            unreachable!()
        };
        assert_ne!(*addr, wired.addr);
        assert!(failed_over.is_some(), "{:?}", connected[1]);
        assert_eq!(wired.accepted(), 1, "the silent path was tried again");

        // The sender served the new connection at once; the old one ends
        // once its path carries the receiver's close.
        wired.set_silent(false);
        let deadline = Instant::now() + WAIT;
        while sender.receiver_count() != 1 {
            assert!(Instant::now() < deadline, "the old connection never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Release);
    });
    drop(receiver);
}

/// Frames in tiles across a failover: the left tile changes every tenth
/// frame, the right one every frame, so most frames skip the left one. The
/// connection over the new path starts from a frame of every tile, and
/// every frame shown on either side of the move holds both tiles as pushed.
#[test]
fn a_receiver_of_tiles_that_fails_over_shows_every_tile_as_pushed() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = path_sender("tiles-failover-paths", "tiles failover", false);
    let wired = Path::to(([127, 0, 0, 1], sender.port()).into());
    let sink = Arc::new(Recorder::default());
    let id = "tiles-failover-paths";
    let receiver = path_receiver(&discovery, id, wired.addr, sink.clone());
    wait_connected(&sender, &[&sink]);
    let _others = announce_other_paths(&discovery, id, sender.port());

    let pushed = Mutex::new(Vec::<(u64, u8, u8)>::new());
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        scope.spawn(|| {
            let mut i = 0usize;
            while !stop.load(Ordering::Acquire) {
                let left = 60 + 40 * ((i / 10) % 4) as u8;
                let right = 40 + 4 * (i % 50) as u8;
                let now = engine::clock::now();
                push_halves(&sender, left, right, now);
                pushed.lock().unwrap().push((now, left, right));
                i += 1;
                std::thread::sleep(Duration::from_millis(16));
            }
        });
        wait_for_frame_since(&sink, engine::clock::now());
        std::thread::sleep(Duration::from_millis(500));
        wired.set_silent(true);
        wait_for_frame_over_connection(&sink, 2);
        // Forty frames over the new path, through several changes of the
        // left tile (a slow machine shows fewer than that in a second).
        sink.wait_for("frames over the new path", |events| {
            let mut connected = 0;
            let over_it = events.iter().filter(|event| match event {
                Event::Status(Status::Connected { .. }) => {
                    connected += 1;
                    false
                }
                Event::Video { .. } => connected >= 2,
                _ => false,
            });
            over_it.count() >= 40
        });
        wired.set_silent(false);
        let deadline = Instant::now() + WAIT;
        while sender.receiver_count() != 1 {
            assert!(Instant::now() < deadline, "the old connection never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Release);
    });
    let events = sink.events.lock().unwrap().clone();
    drop(receiver);
    let pushed = pushed.into_inner().unwrap();
    let (mut connected, mut after_move) = (0, 0);
    for event in &events {
        let (timestamp_ns, left, right) = match event {
            Event::Status(Status::Connected { .. }) => {
                connected += 1;
                continue;
            }
            Event::Video {
                timestamp_ns,
                luma,
                end_luma,
                ..
            } => (*timestamp_ns, *luma, *end_luma),
            _ => continue,
        };
        after_move += usize::from(connected >= 2);
        // The frame pushed nearest the time it is stamped with.
        let &(at, want_left, want_right) = pushed
            .iter()
            .min_by_key(|p| p.0.abs_diff(timestamp_ns))
            .unwrap();
        // Frames are pushed at least 16 ms apart, and a busy machine's
        // estimate of the sender's clock is a few milliseconds off.
        assert!(
            at.abs_diff(timestamp_ns) < 8 * MS,
            "no frame pushed near {timestamp_ns}"
        );
        assert!(
            left.abs_diff(want_left) <= 2 && right.abs_diff(want_right) <= 2,
            "connection {connected}: shown ({left}, {right}), pushed ({want_left}, {want_right})"
        );
    }
    assert!(after_move > 20, "{after_move} frames after the move");
}

#[test]
fn a_receiver_that_moves_to_a_slower_path_keeps_its_estimate_of_the_senders_clock() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = path_sender("keeps-clock-paths", "keeps clock", false);
    let upstream = ([127, 0, 0, 1], sender.port()).into();
    let wired = Path::to(upstream);
    // The sender's video and pongs arrive 40 ms late over the other path,
    // its pings at once: a first exchange there alone puts the sender's
    // clock 20 ms off.
    let slow = Path::slow(upstream, Duration::from_millis(40));
    let sink = Arc::new(Recorder::default());
    let id = "keeps-clock-paths";
    let receiver = path_receiver(&discovery, id, wired.addr, sink.clone());
    wait_connected(&sender, &[&sink]);
    let _others = announce_other_paths(&discovery, id, slow.addr.port());

    // Frame k is pushed at pushed[k] with a brightness that names it.
    let code = |k: usize| (20 + (k % 50) * 4) as u8;
    let pushed = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                let mut pushed = pushed.lock().unwrap();
                let at = engine::clock::now();
                push_frame(&sender, code(pushed.len()), at);
                pushed.push(at);
                drop(pushed);
                std::thread::sleep(Duration::from_millis(16));
            }
        });
        wait_for_frame_since(&sink, engine::clock::now());
        // A few exchanges over the path in use first.
        std::thread::sleep(Duration::from_millis(1500));
        wired.set_silent(true);
        wait_for_frame_over_connection(&sink, 2);
        // Long enough for a fresh estimate to have slewed only part way.
        std::thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Release);
    });
    let events = sink.events.lock().unwrap().clone();
    let moved = connections(&events);
    assert_eq!(moved.len(), 2, "{moved:?}");
    assert!(
        matches!(&moved[1], Status::Connected { addr, .. } if addr.port() == slow.addr.port()),
        "{moved:?}"
    );
    // Sender and receiver share a clock, so a frame mapped right is shown
    // stamped with its capture time.
    let pushed = pushed.into_inner().unwrap();
    let after: Vec<i64> = Recorder::videos(&events)
        .into_iter()
        .rev()
        .take(20)
        .map(|(t, luma)| {
            (0..pushed.len())
                .filter(|&k| code(k).abs_diff(luma) <= 1)
                .map(|k| t as i64 - pushed[k] as i64)
                .min_by_key(|off| off.abs())
                .expect("a frame with that brightness was pushed")
        })
        .collect();
    let worst = after.iter().map(|off| off.abs()).max().unwrap();
    assert!(
        worst < 3_000_000,
        "frames over the new path stamped up to {} ms off their capture: {after:?}",
        worst as f64 / 1e6
    );
    drop(receiver);
}

#[test]
fn a_receiver_with_one_path_waits_out_a_silence_as_before() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = path_sender("one-path-only", "one path", false);
    let only = Path::to(([127, 0, 0, 1], sender.port()).into());
    let sink = Arc::new(Recorder::default());
    let receiver = path_receiver(&discovery, "one-path-only", only.addr, sink.clone());
    wait_connected(&sender, &[&sink]);

    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        scope.spawn(|| push_frames(&sender, &stop));
        wait_for_frame_since(&sink, engine::clock::now());
        // Well past the point where another path would be tried, well
        // within the 5 s after which the connection is given up.
        only.set_silent(true);
        std::thread::sleep(Duration::from_millis(1500));
        let back_ns = engine::clock::now();
        only.set_silent(false);
        let events = wait_for_frame_since(&sink, back_ns);
        stop.store(true, Ordering::Release);
        assert_eq!(connections(&events).len(), 1, "{events:?}");
        assert!(!disconnected(&events), "{events:?}");
        assert_eq!(only.accepted(), 1);
    });
    drop(receiver);
}

/// Over a pulled cable nothing arrives to say the other end closed, so each
/// end has to stop on its own. Shutting a socket down wakes the thread
/// reading it on Unix and not on Windows, where the receiver then waited
/// out its 5 s of silence and the sender the keepalive.
#[test]
fn both_ends_of_a_silent_path_stop_promptly() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = path_sender("silent-stop", "silent stop", false);
    let path = Path::to(([127, 0, 0, 1], sender.port()).into());
    let sink = Arc::new(Recorder::default());
    let receiver = path_receiver(&discovery, "silent-stop", path.addr, sink.clone());
    wait_connected(&sender, &[&sink]);
    push_frame(&sender, 100, engine::clock::now());
    sink.wait_for("a frame", |e| !Recorder::videos(e).is_empty());
    path.set_silent(true);
    // Both readers are waiting again.
    std::thread::sleep(Duration::from_millis(200));

    let started = Instant::now();
    drop(receiver);
    let receiver_took = started.elapsed();
    let started = Instant::now();
    drop(sender);
    let sender_took = started.elapsed();
    eprintln!("the receiver stopped in {receiver_took:?}, the sender in {sender_took:?}");
    assert!(
        receiver_took < Duration::from_secs(2),
        "receiver drop took {receiver_took:?}"
    );
    assert!(
        sender_took < Duration::from_secs(2),
        "sender drop took {sender_took:?}"
    );
}

#[test]
fn a_path_quiet_for_a_moment_is_kept() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = path_sender("quiet-paths", "quiet", false);
    let wired = Path::to(([127, 0, 0, 1], sender.port()).into());
    let sink = Arc::new(Recorder::default());
    let id = "quiet-paths";
    let receiver = path_receiver(&discovery, id, wired.addr, sink.clone());
    wait_connected(&sender, &[&sink]);
    let _others = announce_other_paths(&discovery, id, sender.port());

    // No video for 1.5 s, as while a sender restarts its encoder: pongs
    // still arrive.
    push_frame(&sender, 100, engine::clock::now());
    sink.wait_for("a frame", |e| !Recorder::videos(e).is_empty());
    std::thread::sleep(Duration::from_millis(1500));

    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        scope.spawn(|| push_frames(&sender, &stop));
        wait_for_frame_since(&sink, engine::clock::now());
        // A path that stops for less than the failover wait.
        wired.set_silent(true);
        std::thread::sleep(Duration::from_millis(300));
        let back_ns = engine::clock::now();
        wired.set_silent(false);
        let events = wait_for_frame_since(&sink, back_ns);
        stop.store(true, Ordering::Release);
        assert_eq!(connections(&events).len(), 1, "{events:?}");
        assert!(!disconnected(&events), "{events:?}");
    });
    assert_eq!(wired.accepted(), 1);
    assert_eq!(sender.receiver_count(), 1);
    drop(receiver);
}

/// The engine's log, kept from the first call on for a failure to quote.
/// Tests run side by side in one process, so [`engine_log`] picks out one
/// test's lines by the names in them.
struct KeptLog(Mutex<Vec<String>>);

impl log::Log for KeptLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let line = format!("{:.3} {}", engine::clock::now() as f64 / 1e9, record.args());
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(line);
        }
    }
    fn flush(&self) {}
}

static KEPT_LOG: KeptLog = KeptLog(Mutex::new(Vec::new()));

fn keep_engine_log() {
    if log::set_logger(&KEPT_LOG).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

/// The kept lines that name any of `names`, one per line.
fn engine_log(names: &[&str]) -> String {
    KEPT_LOG
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|line| names.iter().any(|name| line.contains(name)))
        .fold(String::new(), |log, line| log + "\n" + line)
}

#[test]
fn a_receiver_on_a_worse_path_moves_to_a_better_one_without_a_gap() {
    let _cores = steady_cores();
    keep_engine_log();
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = path_sender("comes-back-paths", "comes back", false);
    // Loopback ranks below every other link, so the sender's addresses on
    // this machine's network rank better than the path it starts on.
    let worse = Path::to(([127, 0, 0, 1], sender.port()).into());
    let sink = Arc::new(Recorder::default());
    let id = "comes-back-paths";
    let receiver = path_receiver(&discovery, id, worse.addr, sink.clone());
    wait_connected(&sender, &[&sink]);
    let _others = announce_other_paths(&discovery, id, sender.port());
    // What this machine's network counts as is not the test's to choose. A
    // virtual machine's card can be a virtual link, which ranks with
    // loopback (CI's macOS machines): there is then no better path, and
    // nothing to test here.
    let links: Vec<(SocketAddr, engine::netinfo::Link)> = discovery
        .find(&own(id))
        .map(|peer| peer.addresses)
        .unwrap_or_default()
        .into_iter()
        .map(|addr| (addr, engine::netinfo::link_of(addr.ip())))
        .collect();
    if links
        .iter()
        .all(|(_, link)| link.medium == engine::netinfo::Medium::Virtual)
    {
        eprintln!("skipped: none of this machine's links ranks above loopback: {links:?}");
        return;
    }

    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        scope.spawn(|| {
            let samples = [0.25f32; 768];
            while !stop.load(Ordering::Acquire) {
                let now = engine::clock::now();
                push_frame(&sender, 100, now);
                sender.push_audio(AUDIO_TRACK, &[&samples], 768, 48_000, now);
                std::thread::sleep(Duration::from_millis(16));
            }
        });
        // The better path is tried 10 s into the connection and streams
        // beside it for 1 s before the move. A try that fails is made again
        // 10 s later, as it would be in OBS, so the wait covers a second
        // try (its handshake or standby can take a few seconds to fail):
        // one failed try no longer fails the test, two still do.
        let deadline = Instant::now() + Duration::from_secs(35);
        loop {
            let events = sink.events.lock().unwrap().clone();
            if connections(&events).len() >= 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "never moved, with the sender at {links:?} and now at {:?}: {events:?}\n\
                 the engine's log:{}",
                discovery.find(&own(id)).map(|peer| peer.addresses),
                engine_log(&["comes back", id])
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(500));
        // The connection over the worse path ends with the move.
        let deadline = Instant::now() + WAIT;
        while sender.receiver_count() != 1 {
            assert!(Instant::now() < deadline, "the old connection never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Release);
    });
    let events = sink.events.lock().unwrap().clone();
    drop(receiver);

    let moved = connections(&events);
    assert_eq!(moved.len(), 2, "{moved:?}");
    let Status::Connected {
        addr,
        moved_from,
        failed_over,
        ..
    } = &moved[1]
    else {
        unreachable!()
    };
    assert_ne!(*addr, worse.addr);
    assert!(moved_from.is_some() && failed_over.is_none(), "{moved:?}");
    assert!(!disconnected(&events), "{events:?}");
    assert_eq!(clears(&events), 0, "blanked: {events:?}");

    // Every frame and audio packet once, in order, with no gap at the move.
    let mut at_move = None;
    let (mut videos, mut audios) = (Vec::new(), Vec::new());
    for event in &events {
        match event {
            Event::Video { timestamp_ns, .. } => videos.push(*timestamp_ns),
            Event::Audio { timestamp_ns, .. } => audios.push(*timestamp_ns),
            Event::Status(Status::Connected {
                moved_from: Some(_),
                ..
            }) => at_move = Some((videos.len(), audios.len())),
            _ => {}
        }
    }
    let (video_at, audio_at) = at_move.unwrap();
    for (what, stamps, at) in [("video", &videos, video_at), ("audio", &audios, audio_at)] {
        assert!(
            stamps.windows(2).all(|w| w[1] > w[0]),
            "{what} out of order or repeated around {at}: {:?}",
            &stamps[at.saturating_sub(5)..(at + 5).min(stamps.len())]
        );
        let widest = |stamps: &[u64]| stamps.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        let gap = widest(&stamps[at.saturating_sub(10)..(at + 10).min(stamps.len())]);
        eprintln!(
            "{what}: {} ms at most between stamps either side of the move, {} ms over the 2 s before",
            gap as f64 / 1e6,
            widest(&stamps[at.saturating_sub(130)..at.saturating_sub(10)]) as f64 / 1e6
        );
        assert!(
            gap < 100_000_000,
            "{what} skipped {} ms at the move",
            gap as f64 / 1e6
        );
    }
}

#[test]
fn a_connection_left_behind_by_a_failover_does_not_lower_the_quality() {
    let _cores = steady_cores();
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = path_sender("left-behind-paths", "left behind", true);
    let wired = Path::to(([127, 0, 0, 1], sender.port()).into());
    let sink = Arc::new(Recorder::default());
    let id = "left-behind-paths";
    let receiver = path_receiver(&discovery, id, wired.addr, sink.clone());
    wait_connected(&sender, &[&sink]);
    let _others = announce_other_paths(&discovery, id, sender.port());

    // Noise, so each frame is some 200 kB and the silent path's socket
    // buffers fill within a second. Two pictures in turn: in tiles a
    // picture that stays the same is next to no bytes.
    let (w, h) = (640usize, 480usize);
    let mut seed = 1u32;
    let mut noise = || -> Vec<u8> {
        (0..w * h)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect()
    };
    let ys = [noise(), noise()];
    let uv = vec![128u8; (w / 2) * (h / 2)];
    let stop = AtomicBool::new(false);
    let lowest = std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        scope.spawn(|| {
            let mut pushed = 0usize;
            while !stop.load(Ordering::Acquire) {
                let y = &ys[pushed % 2];
                pushed += 1;
                let planes = [
                    Plane {
                        data: y,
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
                sender.push_video(&frame, engine::clock::now(), &color());
                std::thread::sleep(Duration::from_millis(33));
            }
        });
        wait_for_frame_since(&sink, engine::clock::now());
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(sender.quality(), 90, "lowered before the path went silent");

        // The path stays silent, as a pulled cable does: the sender ends
        // the connection over it once it has heard nothing for 5 s, or
        // sooner on its write timeout, 2 s after the socket buffers fill
        // (how long they take to fill is the machine's). The quality is
        // watched for as long as it lasts.
        let silent_at = Instant::now();
        wired.set_silent(true);
        let mut lowest = sender.quality();
        while silent_at.elapsed() < Duration::from_secs(5) || sender.receiver_count() != 1 {
            assert!(
                silent_at.elapsed() < Duration::from_secs(30),
                "the sender never ended the connection left behind: {} receivers",
                sender.receiver_count()
            );
            lowest = lowest.min(sender.quality());
            std::thread::sleep(Duration::from_millis(10));
        }
        eprintln!(
            "the connection left behind was gone {:?} after the path went silent",
            silent_at.elapsed()
        );
        // It moved meanwhile.
        wait_for_frame_over_connection(&sink, 2);
        stop.store(true, Ordering::Release);
        lowest
    });
    drop(receiver);
    // Neither end of the move is a busy link: not the connection left
    // behind, whose queue backs up, nor the one moved to, where the
    // receiver drops a frame that waited while it changed over.
    assert_eq!(lowest, 90, "the failover lowered the quality to {lowest}");
}

#[test]
fn sender_reports_persistent_audio_buffering_only_to_capable_receivers() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = Sender::start(
        SenderConfig {
            id: "test-sender-buffered-audio".into(),
            name: "buffered-audio".into(),
            port: 0,
            bind: None,
            pairing: None,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 0b1,
            tile_tolerance: Default::default(),
        },
        &discovery,
        |_| {},
    )
    .unwrap();
    let sink = Arc::new(Recorder::default());
    let receiver = Receiver::start(
        ReceiverConfig {
            id: "test-receiver-buffered-audio".into(),
            name: "test-receiver".into(),
            target: Target::Manual(format!("127.0.0.1:{}", sender.port())),
            bind: None,
            pairing: None,
            video: true,
            audio: engine::AudioWanted::Track(0),
            hold: Duration::ZERO,
        },
        sink.clone(),
        discovery.clone(),
    )
    .unwrap();
    wait_connected(&sender, &[&sink]);

    // Also attach a legacy-style raw client that does NOT list Codec::AudioTiming.
    let mut legacy = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], sender.port()))).unwrap();
    proto::write_message(
        &mut legacy,
        &Message::Hello(Hello {
            protocol: proto::PROTOCOL_VERSION,
            plugin_version: "1.8.7".into(),
            id: "legacy-rx".into(),
            name: "Legacy".into(),
            codecs: vec![Codec::Jpeg],
            auth: proto::announce::Auth::Open,
        }),
    )
    .unwrap();
    assert!(matches!(
        proto::read_message(&mut legacy).unwrap(),
        Some(Message::Hello(_))
    ));
    proto::write_message(&mut legacy, &Message::Ping(proto::Ping { t1: 1 })).unwrap();
    legacy
        .set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();

    // Push audio that is persistently 100 ms buffered behind wall-clock until
    // the sender's sliding window publishes the elevated buffering (bounded so
    // slow CI VMs with coarse sleep granularity still populate >= 3 buckets).
    let block_ns = 1_024_000_000_000u64 / 48_000;
    let buf = [0.25f32; 1024];
    let push_deadline = Instant::now() + Duration::from_secs(3);
    let mut pushed = 0usize;
    while Instant::now() < push_deadline
        && (pushed < 10 || sender.audio_timing().buffering_us < 80_000)
    {
        let now = engine::clock::now();
        let ts = now.saturating_sub(block_ns + 100_000_000);
        sender.push_audio(0, &[&buf, &buf], 1024, 48_000, ts);
        pushed += 1;
        std::thread::sleep(Duration::from_millis(20));
    }

    let events = sink.wait_for("elevated AudioTiming", |events| {
        events.iter().any(|e| {
            matches!(
                e,
                Event::AudioTiming(t) if t.buffering_us >= 80_000 && t.hold_us >= 100_000
            )
        })
    });
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::AudioTiming(t) if t.buffering_us >= 80_000))
    );
    assert!(
        sender.audio_timing().buffering_us >= 80_000,
        "sender exposes buffering: {:?}",
        sender.audio_timing()
    );

    // Push a video frame so Receiver::stats() has a snapshot, and confirm
    // sender_audio_buffering_ms is surfaced in Stats too.
    push_frame(&sender, 42, engine::clock::now());
    let deadline = Instant::now() + WAIT;
    let mut saw_stat = false;
    while Instant::now() < deadline {
        if receiver
            .stats()
            .and_then(|s| s.sender_audio_buffering_ms)
            .is_some_and(|ms| ms >= 80)
        {
            saw_stat = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_stat, "Stats::sender_audio_buffering_ms not populated");

    // Legacy client must never receive Message::AudioTiming.
    let mut legacy_audio = 0;
    loop {
        match proto::read_message(&mut legacy) {
            Ok(Some(Message::AudioTiming(t))) => {
                panic!("sent AudioTiming({t:?}) to legacy client without capability")
            }
            Ok(Some(Message::Audio(_))) => legacy_audio += 1,
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    assert!(legacy_audio > 0, "legacy client still received audio");
    drop(receiver);
}

#[test]
fn sparse_tiled_frames_do_not_report_link_capacity() {
    let sink = Arc::new(Recorder::default());
    let (mut stream, receiver, _, _) = hand_sender_with(
        &sink,
        true,
        engine::AudioWanted::None,
        vec![
            Codec::Jpeg,
            Codec::JpegStrips,
            Codec::JpegTiles,
            Codec::Reports,
        ],
        Duration::ZERO,
    );
    proto::write_message(
        &mut stream,
        &Message::StreamInfo(proto::StreamInfo {
            codec: Codec::Jpeg,
            video: Some(proto::VideoInfo {
                width: 1920,
                height: 1080,
                color: ColorInfo {
                    matrix: [0.0; 16],
                    range_min: [0.0; 3],
                    range_max: [1.0; 3],
                    full_range: false,
                },
                transfer: proto::Transfer::Sdr,
                extradata: Vec::new(),
            }),
            audio_tracks: 0,
        }),
    )
    .unwrap();

    // Paint a noisy 1920×1080 NV12 frame so even a few changed strips carry >32 KiB.
    let (w, h) = (1920usize, 1080usize);
    let mut y0 = vec![0u8; w * h];
    let mut uv0 = vec![128u8; w * (h / 2)];
    for (i, px) in y0.iter_mut().enumerate() {
        *px = ((i.wrapping_mul(2654435761) >> 16) & 0xff) as u8;
    }
    for (i, px) in uv0.iter_mut().enumerate() {
        *px = ((i.wrapping_mul(1597334677) >> 16) & 0xff) as u8;
    }
    let frame0 = FrameRef::new(
        PixelFormat::Nv12,
        w as u32,
        h as u32,
        &[
            Plane {
                data: &y0,
                linesize: w,
            },
            Plane {
                data: &uv0,
                linesize: w,
            },
        ],
    )
    .unwrap();

    // Second frame changes only the bottom ~15% of rows (still >32 KiB of coded
    // tiles, but well under 75% of tiles).
    let mut y1 = y0.clone();
    let mut uv1 = uv0.clone();
    for px in &mut y1[w * (h - 160)..] {
        *px = px.wrapping_add(37);
    }
    for px in &mut uv1[w * ((h - 160) / 2)..] {
        *px = px.wrapping_sub(29);
    }
    let frame1 = FrameRef::new(
        PixelFormat::Nv12,
        w as u32,
        h as u32,
        &[
            Plane {
                data: &y1,
                linesize: w,
            },
            Plane {
                data: &uv1,
                linesize: w,
            },
        ],
    )
    .unwrap();

    let mut enc = engine::media::jpeg::Encoder::new().unwrap();
    let mut changed = engine::media::jpeg::TileMask::new();
    let mut full_parts = Vec::new();
    enc.encode_tiles(
        &frame0,
        90,
        engine::media::jpeg::TILE_WIDTH,
        None,
        &engine::media::jpeg::Tolerance::EXACT,
        None,
        &mut changed,
        None,
        &mut |t| full_parts.push((t.index, t.last, t.tiles.to_vec())),
    )
    .unwrap();
    let mut sparse_parts = Vec::new();
    let counts = enc
        .encode_tiles(
            &frame1,
            90,
            engine::media::jpeg::TILE_WIDTH,
            Some(&frame0),
            &engine::media::jpeg::Tolerance::EXACT,
            None,
            &mut changed,
            None,
            &mut |t| sparse_parts.push((t.index, t.last, t.tiles.to_vec())),
        )
        .unwrap();
    let sparse_later_bytes: usize = sparse_parts[1..].iter().map(|p| p.2.len()).sum();
    assert!(
        counts.coded * 4 < counts.tiles * 3 && sparse_later_bytes >= 32 * 1024,
        "test setup needs a sparse frame >= 32 KiB: coded={}/{}, bytes={sparse_later_bytes}",
        counts.coded,
        counts.tiles
    );

    let send_tiled = |stream: &mut TcpStream, ts: u64, parts: &[(u16, bool, Vec<u8>)]| {
        for (i, (index, last, data)) in parts.iter().enumerate() {
            if i == parts.len() - 1 {
                std::thread::sleep(Duration::from_millis(2));
            }
            proto::write_message(
                stream,
                &Message::VideoPart(proto::VideoPart {
                    timestamp_ns: ts,
                    index: *index,
                    last: *last,
                    tiles: true,
                    data: data.clone(),
                }),
            )
            .unwrap();
        }
    };

    let next_report = |stream: &mut TcpStream| -> proto::ReceiverReport {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            match proto::read_message(stream).unwrap() {
                Some(Message::Ping(ping)) => {
                    let now = engine::clock::now();
                    proto::write_message(
                        stream,
                        &Message::Pong(proto::Pong {
                            t1: ping.t1,
                            t2: now,
                            t3: now,
                        }),
                    )
                    .unwrap();
                }
                Some(Message::ReceiverReport(report)) => return report,
                Some(_) => {}
                None => panic!("receiver closed before report"),
            }
        }
        panic!("timed out waiting for ReceiverReport");
    };

    // Send only sparse tiled frames first: capacity_kbps must stay 0.
    let ts1 = engine::clock::now();
    send_tiled(&mut stream, ts1, &sparse_parts);
    let report_sparse = next_report(&mut stream);
    assert_eq!(
        report_sparse.capacity_kbps, 0,
        "sparse tiled frame should not feed link capacity: {report_sparse:?}"
    );

    // Now send a full tiled frame: capacity_kbps must become non-zero.
    let ts2 = engine::clock::now();
    send_tiled(&mut stream, ts2, &full_parts);
    let mut report_full = next_report(&mut stream);
    if report_full.capacity_kbps == 0 {
        report_full = next_report(&mut stream);
    }
    assert!(
        report_full.capacity_kbps > 0,
        "full tiled frame should feed link capacity: {report_full:?}"
    );
    drop(receiver);
}

#[test]
fn silent_audio_travels_as_header_only_for_capable_receivers_and_full_pcm_for_legacy() {
    use std::io::Read;

    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = Sender::start(
        SenderConfig {
            id: "audio-silence-sender".into(),
            name: "audio silence sender".into(),
            port: 0,
            bind: Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            pairing: None,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality: false,
            tile_tolerance: engine::media::jpeg::Tolerance::EXACT,
            has_video: false,
            audio_tracks: 0b01,
        },
        &discovery,
        |_| {},
    )
    .expect("sender starts");

    // 1. Real modern audio-only receiver (advertises Codec::AudioSilence).
    let sink = Arc::new(Recorder::default());
    let receiver = Receiver::start(
        ReceiverConfig {
            id: "modern-audio-rx".into(),
            name: "modern audio rx".into(),
            target: Target::Manual(format!("127.0.0.1:{}", sender.port())),
            bind: None,
            pairing: None,
            video: false,
            audio: engine::AudioWanted::Only(0),
            hold: HOLD,
        },
        sink.clone(),
        discovery.clone(),
    )
    .expect("receiver starts");
    wait_connected(&sender, &[&sink]);

    // 2. Raw capable client (inspects exact wire frame types & payload sizes).
    let connect_raw = |codecs: Vec<Codec>| -> TcpStream {
        let mut s = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], sender.port()))).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        proto::write_message(
            &mut s,
            &Message::Hello(Hello {
                protocol: proto::PROTOCOL_VERSION,
                plugin_version: "1.9.0".into(),
                id: "raw-rx".into(),
                name: "raw rx".into(),
                codecs,
                auth: proto::announce::Auth::Open,
            }),
        )
        .unwrap();
        assert!(matches!(
            proto::read_message(&mut s).unwrap(),
            Some(Message::Hello(_))
        ));
        proto::write_message(
            &mut s,
            &Message::Subscribe(proto::Subscribe {
                video: false,
                tracks: 0b01,
            }),
        )
        .unwrap();
        proto::write_message(&mut s, &Message::Ping(proto::Ping { t1: 1 })).unwrap();
        s
    };

    let mut capable = connect_raw(vec![Codec::Jpeg, Codec::AudioSilence]);
    let mut legacy = connect_raw(vec![Codec::Jpeg]);
    // Wait until sender sees all three audio receivers.
    let deadline = Instant::now() + WAIT;
    while sender.receivers().len() < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(sender.receivers().len(), 3);

    let zeros = [0.0f32; 1024];
    let neg_zeros = [-0.0f32; 1024];
    let tone = [0.5f32; 1024];
    let t0 = engine::clock::now();
    sender.push_audio(0, &[&zeros, &zeros], 1024, 48_000, t0);
    sender.push_audio(0, &[&neg_zeros, &zeros], 1024, 48_000, t0 + 21_333_333);
    sender.push_audio(0, &[&tone, &tone], 1024, 48_000, t0 + 42_666_667);

    // Real receiver gets all three packets reconstructed bit-identically.
    let events = sink.wait_for("3 audio packets", |events| {
        events
            .iter()
            .filter(|e| matches!(e, Event::Audio { .. }))
            .count()
            >= 3
    });
    let audios: Vec<&[u8]> = events
        .iter()
        .filter_map(|e| match e {
            Event::Audio { data, .. } => Some(data.as_slice()),
            _ => None,
        })
        .collect();
    assert_eq!(audios[0], vec![0u8; 2 * 1024 * 4]);
    // -0.0 must not be collapsed into +0.0.
    assert_eq!(
        u32::from_le_bytes(audios[1][0..4].try_into().unwrap()),
        (-0.0f32).to_bits()
    );
    assert_eq!(
        f32::from_le_bytes(audios[2][0..4].try_into().unwrap()),
        0.5f32
    );

    // Inspect raw wire headers on both raw connections.
    let read_audio_headers = |s: &mut TcpStream| -> Vec<(u16, u32)> {
        let mut found = Vec::new();
        while found.len() < 3 {
            let mut hdr = [0u8; 8];
            s.read_exact(&mut hdr).unwrap();
            let ty = u16::from_le_bytes([hdr[0], hdr[1]]);
            let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
            let mut body = vec![0u8; len as usize];
            s.read_exact(&mut body).unwrap();
            if ty == 4 || ty == 15 {
                found.push((ty, len));
            }
        }
        found
    };

    let cap_headers = read_audio_headers(&mut capable);
    assert_eq!(
        cap_headers,
        vec![(15, 19), (4, 19 + 8192), (4, 19 + 8192)],
        "capable peer should get 19-byte AudioSilence only for exact +0.0 blocks"
    );
    let leg_headers = read_audio_headers(&mut legacy);
    assert_eq!(
        leg_headers,
        vec![(4, 19 + 8192), (4, 19 + 8192), (4, 19 + 8192)],
        "legacy peer without AudioSilence must always get full TYPE_AUDIO"
    );

    drop(receiver);
}

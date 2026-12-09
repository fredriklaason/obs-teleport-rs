//! Sender → TCP on localhost → receiver, with a recording sink in place of OBS.

use std::io::Write;
use std::net::TcpStream;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use engine::media::{FrameRef, PixelFormat, Plane};
use engine::proto::{self, ByeReason, Codec, ColorInfo, Hello, Message};
use engine::{
    AudioFrame, Discovery, FrameSink, PairingCode, Receiver, ReceiverConfig, Sender, SenderConfig,
    Status, Target,
};

const WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
enum Event {
    Video {
        timestamp_ns: u64,
        width: u32,
        height: u32,
        luma: u8,
        format: PixelFormat,
        /// The first and last alpha samples, for formats with alpha.
        alpha: Option<(u8, u8)>,
    },
    Audio {
        timestamp_ns: u64,
        channels: u16,
        frames: u32,
        data: Vec<u8>,
    },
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
        _color: &ColorInfo,
        _transfer: proto::Transfer,
    ) {
        let luma = frame.planes()[0].data[0];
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
            format: frame.format(),
            alpha,
        });
    }
    fn audio(&self, audio: &AudioFrame<'_>) {
        self.push(Event::Audio {
            timestamp_ns: audio.timestamp_ns,
            channels: audio.channels,
            frames: audio.frames,
            data: audio.data.to_vec(),
        });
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
            has_video: true,
            audio_tracks: 0b11,
        },
        discovery,
        |_| {},
    )
    .expect("sender starts")
}

/// The audio track test receivers play.
const AUDIO_TRACK: u8 = 0;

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
            audio_track: AUDIO_TRACK,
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
fn frames_arrive_in_capture_order_with_their_timestamps() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "order");
    let sink = Arc::new(Recorder::default());
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);

    // Realistic capture times; the receiver maps them through the clock
    // offset, which is within a millisecond of zero in one process.
    let timestamp = |i: u64| 5_000_000_000 + i * 16_666_667;
    for i in 0..40u8 {
        push_frame(&sender, 50 + i * 4, timestamp(u64::from(i)));
        std::thread::sleep(Duration::from_millis(2));
    }
    // A runner with few cores has a small encoder pool, which drops frames by
    // design; the ones that arrive must still be in order and intact.
    let sent = 40 - sender.dropped_frames() as usize;
    assert!(sent > 0, "every frame was dropped");

    let events = sink.wait_for("the frames not dropped", |e| {
        Recorder::videos(e).len() >= sent
    });
    let videos = Recorder::videos(&events);
    assert_eq!(videos.len(), sent);
    assert!(
        videos.windows(2).all(|w| w[0].0 < w[1].0),
        "out of order: {videos:?}"
    );
    for (timestamp_ns, luma) in &videos {
        let i = (timestamp_ns + 8 * MS - 5_000_000_000) / 16_666_667;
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
    let _receiver = receiver(&discovery, sender.port(), sink.clone());
    wait_connected(&sender, &[&sink]);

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

#[test]
fn stopping_the_sender_blanks_the_receiver_and_both_stop_promptly() {
    let discovery = Arc::new(Discovery::new().unwrap());
    let sender = sender(&discovery, "stop");
    let sink = Arc::new(Recorder::default());
    let receiver = receiver(&discovery, sender.port(), sink.clone());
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
        e.contains(&Event::Clear)
            && e.iter()
                .any(|e| matches!(e, Event::Status(Status::Disconnected(_))))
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
            audio_track: AUDIO_TRACK,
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
            audio_track: AUDIO_TRACK,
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
            has_video: true,
            audio_tracks: 0b11,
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
            audio_track: AUDIO_TRACK,
        },
        sink.clone(),
        discovery.clone(),
    )
    .unwrap();
    wait_connected(&sender, &[&sink]);
    let receivers = sender.receivers();
    assert_eq!(receivers[0].addr.ip().to_string(), "127.0.0.1");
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
            has_video: true,
            audio_tracks: 0,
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
            audio_track,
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

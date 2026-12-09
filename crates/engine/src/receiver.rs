//! Receiver: finds and connects to one sender, decodes in parallel and hands
//! frames to OBS in order through a [`FrameSink`] (docs/DESIGN.md §5, §8, §9).
//!
//! Threads: one connection thread (connect, handshake, read), a pool of JPEG
//! decoders and one orderer. All are joined when the [`Receiver`] drops; the
//! socket is shut down first so no read blocks the join.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver as Rx, Sender as Tx, TrySendError, bounded};
use media::video::{VideoCodec, VideoDecoder};
use media::{FrameRef, OwnedFrame};
use proto::announce::Auth;
use proto::clock::{ClockEstimator, Exchange};
use proto::pairing::PairingCode;
use proto::secure::{HandshakeError, Session};
use proto::{Codec, ColorInfo, Hello, Message, PROTOCOL_VERSION, Ping, Pong, StreamInfo, Transfer};

use crate::clock;
use crate::discovery::Discovery;
use crate::stats::{Recorder, Stats};
use crate::util::{Episode, lock, sleep_unless, worker_count};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const SEARCH_RETRY: Duration = Duration::from_millis(500);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// Retry after a pairing failure; a new code restarts the receiver anyway.
const PAIRING_RETRY: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_millis(500);
const STATS_LOG_INTERVAL: u64 = 60_000_000_000;

/// Which sender to show.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// A sender found by discovery, by id. `remembered` is the last address it
    /// was reached at, tried when discovery has nothing (docs/DESIGN.md §5).
    Discovered {
        id: String,
        remembered: Option<SocketAddr>,
    },
    /// A `host:port` the user typed.
    Manual(String),
}

#[derive(Clone, Debug)]
pub struct ReceiverConfig {
    /// Stable id of this receiver.
    pub id: String,
    /// Name the sender logs for this receiver.
    pub name: String,
    pub target: Target,
    /// Connect from this local address (docs/DESIGN.md §5); `None` lets the OS
    /// choose.
    pub bind: Option<IpAddr>,
    /// Code shown by a sender in Paired mode (docs/DESIGN.md §10). With a code set,
    /// an unencrypted sender is refused, so nobody can downgrade the stream.
    pub pairing: Option<PairingCode>,
    /// OBS mix index (0..6) to play when the sender sends several; see
    /// [`playing_track`].
    pub audio_track: u8,
}

/// The audio track a receiver plays: the one it wants if the sender sends
/// it, else the sender's lowest track. `available` is
/// `StreamInfo::audio_tracks`.
pub fn playing_track(wanted: u8, available: u8) -> Option<u8> {
    if wanted < proto::MAX_AUDIO_TRACKS && available & (1 << wanted) != 0 {
        return Some(wanted);
    }
    (available != 0).then(|| available.trailing_zeros() as u8)
}

/// One decoded audio packet: f32 planar, `channels` planes of `frames` samples
/// each, concatenated little-endian.
pub struct AudioFrame<'a> {
    pub timestamp_ns: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: u32,
    pub data: &'a [u8],
}

/// What the receiver is doing, for the source's status line.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Searching,
    Connecting(SocketAddr),
    Connected {
        addr: SocketAddr,
        sender: String,
        /// The video codec the sender sends.
        codec: Codec,
        encrypted: bool,
    },
    /// The sender is in Paired mode and this receiver has no code for it, or
    /// (`rejected`) the sender refused the code.
    PairingRequired {
        sender: String,
        rejected: bool,
    },
    Disconnected(String),
}

/// Why a session ended, as the status to show until the next attempt.
struct Ended(Status);

impl From<io::Error> for Ended {
    fn from(e: io::Error) -> Self {
        Ended(Status::Disconnected(e.to_string()))
    }
}

/// Where decoded media goes. Called from engine threads; implementations
/// must not block for long.
pub trait FrameSink: Send + Sync + 'static {
    /// One frame to show at `timestamp_ns` (local clock), with the colour
    /// matrix and transfer function (SDR, PQ or HLG) to show it with.
    fn video(&self, frame: &FrameRef<'_>, timestamp_ns: u64, color: &ColorInfo, transfer: Transfer);
    fn audio(&self, audio: &AudioFrame<'_>);
    /// Stop showing anything (disconnected).
    fn clear(&self);
    fn status(&self, status: &Status);
}

/// A receiver. Dropping it disconnects and joins every thread.
pub struct Receiver {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

struct Shared {
    config: ReceiverConfig,
    sink: Arc<dyn FrameSink>,
    discovery: Arc<Discovery>,
    stop: AtomicBool,
    socket: Mutex<Option<TcpStream>>,
    /// The stream as the latest StreamInfo describes it.
    stream: Mutex<Stream>,
    /// Set by the video decoder after an error; the ping thread sends a
    /// KeyframeRequest.
    keyframe_wanted: Arc<AtomicBool>,
    /// Bumped on every (re)connect; frames from an older connection are dropped.
    generation: AtomicU64,
    decode_errors: Episode,
    /// Video dropped because this receiver cannot keep up (docs/DESIGN.md §8).
    behind: Episode,
    /// When video was last dropped for being behind (process clock, ns).
    last_behind_ns: AtomicU64,
    /// Sender clock → local clock, per connection.
    clock: Mutex<ClockEstimator>,
    stats: Mutex<Recorder>,
}

/// What the latest StreamInfo said, as the decoders and presenter need it.
#[derive(Clone)]
struct Stream {
    codec: Codec,
    extradata: Arc<Vec<u8>>,
    color: Option<ColorInfo>,
    transfer: Transfer,
    audio_tracks: u8,
}

impl Default for Stream {
    fn default() -> Self {
        Stream {
            codec: Codec::Jpeg,
            extradata: Arc::new(Vec::new()),
            color: None,
            transfer: Transfer::Sdr,
            audio_tracks: 0,
        }
    }
}

/// A frame this late is not shown when a newer one is already decoded, so a
/// receiver that falls behind catches up to live instead of queueing.
const LATE_NS: u64 = 50_000_000;
/// An episode of falling behind ends after this long without a drop.
const BEHIND_QUIET_NS: u64 = 2_000_000_000;

impl Shared {
    /// Counts a frame dropped for being behind.
    fn dropped_behind(&self) {
        lock(&self.stats).dropped();
        self.last_behind_ns.store(clock::now(), Ordering::Relaxed);
        self.behind.hit(&self.config.name);
    }

    /// Ends the falling-behind episode once drops have stopped for a while.
    fn caught_up(&self, now: u64) {
        let last = self.last_behind_ns.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) > BEHIND_QUIET_NS {
            self.behind.clear(&self.config.name);
        }
    }

    fn set_stream_info(&self, info: StreamInfo) {
        let mut stream = lock(&self.stream);
        stream.codec = info.codec;
        stream.audio_tracks = info.audio_tracks;
        match info.video {
            Some(video) => {
                if *stream.extradata != video.extradata {
                    stream.extradata = Arc::new(video.extradata);
                }
                stream.color = Some(video.color);
                stream.transfer = video.transfer;
            }
            None => {
                stream.color = None;
                stream.transfer = Transfer::Sdr;
            }
        }
    }

    /// A sender timestamp on the local clock. Media is only read once the
    /// first Pong gave an estimate, so this is `None` only between sessions.
    fn to_local(&self, remote: u64) -> Option<u64> {
        lock(&self.clock).to_local(remote, clock::now())
    }
}

struct Job {
    generation: u64,
    seq: u64,
    timestamp_ns: u64,
    /// Local time the message was read.
    arrived: u64,
    codec: Codec,
    extradata: Arc<Vec<u8>>,
    keyframe: bool,
    /// Decode to catch up, never show (docs/DESIGN.md §6).
    catch_up: bool,
    data: Vec<u8>,
    /// JPEG only: greyscale alpha, empty for none.
    alpha: Vec<u8>,
}

struct Decoded {
    generation: u64,
    seq: u64,
    timestamp_ns: u64,
    arrived: u64,
    decode_ns: u64,
    catch_up: bool,
    frame: Option<OwnedFrame>,
}

/// Where `read_media` sends video: JPEG to the parallel pool, H.264/HEVC to
/// the one decoder that must see every packet in order.
struct Decoders {
    jpeg: Tx<Job>,
    stream: Tx<Job>,
}

impl Receiver {
    pub fn start(
        config: ReceiverConfig,
        sink: Arc<dyn FrameSink>,
        discovery: Arc<Discovery>,
    ) -> io::Result<Receiver> {
        let config = ReceiverConfig {
            name: crate::util::fit_name(config.name),
            ..config
        };
        let shared = Arc::new(Shared {
            config,
            sink,
            discovery,
            stop: AtomicBool::new(false),
            socket: Mutex::new(None),
            stream: Mutex::new(Stream::default()),
            keyframe_wanted: Arc::new(AtomicBool::new(false)),
            generation: AtomicU64::new(0),
            decode_errors: Episode::new("dropping corrupt frames"),
            behind: Episode::new("receiver behind, dropping video"),
            last_behind_ns: AtomicU64::new(0),
            clock: Mutex::new(ClockEstimator::new()),
            stats: Mutex::new(Recorder::default()),
        });

        let workers = worker_count();
        let (jobs_tx, jobs_rx) = bounded::<Job>(workers * 2);
        let (done_tx, done_rx) = bounded::<Decoded>(workers * 2);
        let (free_tx, free_rx) = bounded::<OwnedFrame>(workers * 4);
        let mut threads = Vec::new();
        for i in 0..workers {
            let (shared, jobs, done, free) = (
                shared.clone(),
                jobs_rx.clone(),
                done_tx.clone(),
                free_rx.clone(),
            );
            threads.push(spawn(&format!("teleport-decode-{i}"), move || {
                decode_worker(&shared, &jobs, &done, &free)
            })?);
        }
        let (stream_tx, stream_rx) = bounded::<Job>(workers * 2);
        {
            let (shared, done, free) = (shared.clone(), done_tx.clone(), free_rx.clone());
            threads.push(spawn("teleport-video-decode", move || {
                stream_decode_worker(&shared, &stream_rx, &done, &free)
            })?);
        }
        drop(done_tx);
        {
            let shared = shared.clone();
            threads.push(spawn("teleport-present", move || {
                present_worker(&shared, &done_rx, &free_tx)
            })?);
        }
        {
            let shared = shared.clone();
            threads.push(spawn("teleport-receive", move || {
                connection_loop(
                    &shared,
                    Decoders {
                        jpeg: jobs_tx,
                        stream: stream_tx,
                    },
                )
            })?);
        }
        Ok(Receiver { shared, threads })
    }

    /// Latency and rates of the current connection; `None` before the first
    /// frame is shown.
    pub fn stats(&self) -> Option<Stats> {
        lock(&self.shared.stats).snapshot(clock::now())
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(socket) = lock(&self.shared.socket).take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        // The connection thread exits first and drops the job sender, which
        // ends the decoders, which ends the presenter.
        for thread in self.threads.drain(..).rev() {
            let _ = thread.join();
        }
        self.shared.sink.clear();
    }
}

fn connection_loop(shared: &Shared, decoders: Decoders) {
    let mut last_status = None;
    let mut report = |status: Status| {
        if last_status.as_ref() != Some(&status) {
            shared.sink.status(&status);
            last_status = Some(status);
        }
    };

    if let Target::Manual(addr) = &shared.config.target
        && addr.parse::<SocketAddr>().is_err()
    {
        report(Status::Disconnected(format!(
            "'{addr}' is not an IP address and port, like 192.168.1.20:7000"
        )));
        return;
    }

    while !shared.stop.load(Ordering::Acquire) {
        let candidates = resolve(shared);
        if candidates.is_empty() {
            report(Status::Searching);
            sleep_unless(&shared.stop, SEARCH_RETRY);
            continue;
        }

        let mut connected = None;
        for addr in candidates {
            if shared.stop.load(Ordering::Acquire) {
                return;
            }
            if shared
                .config
                .bind
                .is_some_and(|ip| ip.is_ipv4() != addr.is_ipv4())
            {
                continue;
            }
            report(Status::Connecting(addr));
            match connect(addr, shared.config.bind) {
                Ok(stream) => {
                    connected = Some((stream, addr));
                    break;
                }
                Err(e) => log::debug!("{}: {addr}: {e}", shared.config.name),
            }
        }
        let Some((stream, addr)) = connected else {
            report(Status::Disconnected("sender not reachable".into()));
            sleep_unless(&shared.stop, RECONNECT_DELAY);
            continue;
        };

        let generation = shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *lock(&shared.stream) = Stream::default();
        shared.keyframe_wanted.store(false, Ordering::Relaxed);
        *lock(&shared.clock) = ClockEstimator::new();
        lock(&shared.stats).reset();
        let ended = match session(shared, stream, addr, generation, &decoders, &mut report) {
            Ok(()) => Status::Disconnected("sender closed the connection".into()),
            Err(Ended(status)) => status,
        };
        // Invalidate frames still in the decoders, then blank the source.
        shared.generation.fetch_add(1, Ordering::AcqRel);
        lock(&shared.socket).take();
        shared.sink.clear();
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        log::info!(
            "{}: disconnected from {addr}: {ended:?}",
            shared.config.name
        );
        // A pairing failure repeats until the user changes the code, which
        // restarts the receiver; retry slowly so the sender's log stays quiet.
        let delay = match ended {
            Status::PairingRequired { .. } => PAIRING_RETRY,
            _ => RECONNECT_DELAY,
        };
        report(ended);
        sleep_unless(&shared.stop, delay);
    }
}

/// Connects within [`CONNECT_TIMEOUT`], from `bind` if given.
fn connect(addr: SocketAddr, bind: Option<IpAddr>) -> io::Result<TcpStream> {
    let Some(ip) = bind else {
        return TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT);
    };
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    socket.bind(&SocketAddr::new(ip, 0).into())?;
    socket.connect_timeout(&addr.into(), CONNECT_TIMEOUT)?;
    Ok(socket.into())
}

/// Addresses to try, best first.
fn resolve(shared: &Shared) -> Vec<SocketAddr> {
    match &shared.config.target {
        // IP literals only: a DNS lookup cannot be interrupted, and `Drop`
        // must not wait on one.
        Target::Manual(addr) => addr.parse().map(|addr| vec![addr]).unwrap_or_default(),
        Target::Discovered { id, remembered } => {
            let mut addrs = shared
                .discovery
                .find(id)
                .map(|peer| peer.socket_addrs())
                .unwrap_or_default();
            if let Some(addr) = remembered
                && !addrs.contains(addr)
            {
                addrs.push(*addr);
            }
            addrs
        }
    }
}

fn session(
    shared: &Shared,
    stream: TcpStream,
    addr: SocketAddr,
    generation: u64,
    decoders: &Decoders,
    report: &mut impl FnMut(Status),
) -> Result<(), Ended> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    crate::util::keepalive(&stream)?;
    *lock(&shared.socket) = Some(stream.try_clone()?);
    if shared.stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut socket = stream;
    let ours = Hello {
        protocol: PROTOCOL_VERSION,
        plugin_version: env!("CARGO_PKG_VERSION").to_owned(),
        id: shared.config.id.clone(),
        name: shared.config.name.clone(),
        codecs: decodable(),
        auth: if shared.config.pairing.is_some() {
            Auth::Paired
        } else {
            Auth::Open
        },
    };
    proto::write_message(&mut socket, &Message::Hello(ours.clone()))?;
    let sender = match proto::read_message(&mut socket).map_err(read_error)? {
        Some(Message::Hello(hello)) if hello.protocol == PROTOCOL_VERSION => hello,
        Some(Message::Hello(hello)) => {
            return Err(Ended(Status::Disconnected(format!(
                "sender speaks protocol {} (we speak {PROTOCOL_VERSION})",
                hello.protocol
            ))));
        }
        Some(Message::Bye(bye)) => {
            return Err(Ended(Status::Disconnected(format!(
                "sender refused: {:?}",
                bye.reason
            ))));
        }
        _ => {
            return Err(Ended(Status::Disconnected(
                "sender did not answer with Hello".into(),
            )));
        }
    };
    let encrypted = sender.auth == Auth::Paired;
    let (mut reader, mut writer): (Box<dyn Read + Send>, Box<dyn Write + Send>) = match (
        &shared.config.pairing,
        encrypted,
    ) {
        (None, true) => {
            return Err(Ended(Status::PairingRequired {
                sender: sender.name,
                rejected: false,
            }));
        }
        (Some(_), false) => {
            return Err(Ended(Status::Disconnected(
                    "the sender is unencrypted (Open mode) but this source has a pairing code. Clear the code to accept it"
                        .into(),
                )));
        }
        (None, false) => (Box::new(socket.try_clone()?), Box::new(socket.try_clone()?)),
        (Some(code), true) => {
            let prologue = crate::util::prologue(&ours, &sender);
            let session = match Session::initiate(&mut socket, code, &prologue) {
                Ok(session) => session,
                Err(HandshakeError::Rejected) => {
                    return Err(Ended(Status::PairingRequired {
                        sender: sender.name,
                        rejected: true,
                    }));
                }
                Err(HandshakeError::Io(e)) => return Err(e.into()),
            };
            (
                Box::new(session.reader(socket.try_clone()?)),
                Box::new(session.writer(socket.try_clone()?)),
            )
        }
    };
    // One clock exchange before any media, so every timestamp handed to
    // OBS is mapped (docs/DESIGN.md §7). Media read meanwhile is dropped.
    proto::write_message(&mut writer, &Message::Ping(Ping { t1: clock::now() }))?;
    loop {
        match proto::read_message(&mut reader).map_err(read_error)? {
            Some(Message::Pong(pong)) => {
                record_pong(shared, pong);
                break;
            }
            Some(Message::StreamInfo(info)) => shared.set_stream_info(info),
            Some(_) => {}
            None => return Ok(()),
        }
    }
    socket.set_read_timeout(None)?;
    log::info!(
        "{}: connected to '{}' at {addr}",
        shared.config.name,
        sender.name
    );
    report(Status::Connected {
        addr,
        sender: sender.name.clone(),
        codec: sender.codecs.first().cloned().unwrap_or(Codec::Jpeg),
        encrypted,
    });

    let session_done = Arc::new(AtomicBool::new(false));
    let pinger = {
        let done = session_done.clone();
        let keyframe_wanted = shared.keyframe_wanted.clone();
        spawn("teleport-ping", move || {
            while !done.load(Ordering::Acquire) {
                sleep_unless(&done, PING_INTERVAL);
                if keyframe_wanted.swap(false, Ordering::Relaxed)
                    && proto::write_message(&mut writer, &Message::KeyframeRequest).is_err()
                {
                    return;
                }
                let ping = Message::Ping(Ping { t1: clock::now() });
                if done.load(Ordering::Acquire) || proto::write_message(&mut writer, &ping).is_err()
                {
                    return;
                }
            }
        })?
    };
    let result = read_media(shared, &mut reader, generation, decoders);
    session_done.store(true, Ordering::Release);
    let _ = socket.shutdown(Shutdown::Both);
    let _ = pinger.join();
    Ok(result?)
}

fn record_pong(shared: &Shared, pong: Pong) {
    let t4 = clock::now();
    let mut clock = lock(&shared.clock);
    clock.add(Exchange {
        t1: pong.t1,
        t2: pong.t2,
        t3: pong.t3,
        t4,
    });
    let rtt = clock.rtt_ns();
    drop(clock);
    lock(&shared.stats).rtt_ns = rtt;
}

fn read_media(
    shared: &Shared,
    stream: &mut dyn Read,
    generation: u64,
    decoders: &Decoders,
) -> io::Result<()> {
    let mut seq = 0u64;
    let mut last_log = clock::now();
    // H.264/HEVC after a drop: later frames reference the dropped one, so
    // drop until the next keyframe.
    let mut skip_to_keyframe = false;
    loop {
        let message = match proto::read_message(stream).map_err(read_error)? {
            Some(message) => message,
            None => return Ok(()),
        };
        match message {
            Message::StreamInfo(info) => shared.set_stream_info(info),
            Message::Video(video) => {
                let arrived = clock::now();
                if !video.catch_up {
                    lock(&shared.stats).arrived(arrived, video.data.len());
                }
                let (codec, extradata) = {
                    let stream = lock(&shared.stream);
                    (stream.codec, stream.extradata.clone())
                };
                let decoder = match codec {
                    Codec::Jpeg => &decoders.jpeg,
                    Codec::H264 | Codec::Hevc => &decoders.stream,
                    Codec::Unknown(_) => continue,
                };
                let stream_codec = codec != Codec::Jpeg;
                if stream_codec && skip_to_keyframe && !video.keyframe {
                    if !video.catch_up {
                        shared.dropped_behind();
                    }
                    continue;
                }
                let catch_up = video.catch_up;
                let job = Job {
                    generation,
                    seq,
                    timestamp_ns: video.timestamp_ns,
                    arrived,
                    codec,
                    extradata,
                    keyframe: video.keyframe,
                    catch_up: video.catch_up,
                    data: video.data,
                    alpha: video.alpha,
                };
                // Never wait for busy decoders: drop here and keep reading, so
                // video does not pile up in socket buffers and the sender's
                // queue, where nothing can skip it (docs/DESIGN.md §8).
                // The cached group a joiner catches up with is a bounded burst
                // that must decode whole, so it waits for the decoder.
                let sent = if catch_up {
                    decoder
                        .send(job)
                        .map_err(|e| TrySendError::Disconnected(e.0))
                } else {
                    decoder.try_send(job)
                };
                match sent {
                    Ok(()) => {
                        seq += 1;
                        skip_to_keyframe = false;
                    }
                    Err(TrySendError::Full(_)) => {
                        if !catch_up {
                            shared.dropped_behind();
                        }
                        skip_to_keyframe = stream_codec;
                    }
                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                }
            }
            Message::Audio(audio) => {
                let available = lock(&shared.stream).audio_tracks;
                if playing_track(shared.config.audio_track, available) != Some(audio.track) {
                    continue;
                }
                if let Some(timestamp_ns) = shared.to_local(audio.timestamp_ns) {
                    shared.sink.audio(&AudioFrame {
                        timestamp_ns,
                        sample_rate: audio.sample_rate,
                        channels: audio.channels,
                        frames: audio.frames,
                        data: &audio.data,
                    });
                }
            }
            Message::Pong(pong) => record_pong(shared, pong),
            Message::SenderStats(stats) => lock(&shared.stats).sender = Some(stats),
            Message::Bye(bye) => {
                return Err(io::Error::other(format!("sender left: {:?}", bye.reason)));
            }
            Message::Hello(_) | Message::Ping(_) | Message::KeyframeRequest => {}
        }
        if shared.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let now = clock::now();
        if now.saturating_sub(last_log) >= STATS_LOG_INTERVAL {
            last_log = now;
            if let Some(stats) = lock(&shared.stats).snapshot(now) {
                log::info!("{}: {}", shared.config.name, stats.summary());
            }
        }
    }
}

fn read_error(e: proto::ReadError) -> io::Error {
    match e {
        proto::ReadError::Io(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

fn decode_worker(shared: &Shared, jobs: &Rx<Job>, done: &Tx<Decoded>, free: &Rx<OwnedFrame>) {
    let mut decoder = match media::jpeg::Decoder::new() {
        Ok(decoder) => decoder,
        Err(e) => {
            log::error!("JPEG decoder unavailable: {e}");
            return;
        }
    };
    for job in jobs.iter() {
        let mut decode_ns = 0;
        let frame = if job.generation == shared.generation.load(Ordering::Acquire) {
            let started = Instant::now();
            let mut frame = free.try_recv().unwrap_or_else(|_| OwnedFrame::new());
            // A panic must not lose the sequence number, or the presenter
            // waits on it forever (docs/DESIGN.md D7).
            let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                decoder.decode(&job.data, &mut frame)?;
                // Bad alpha costs the transparency, not the frame.
                if !job.alpha.is_empty()
                    && let Err(e) = decoder.decode_alpha(&job.alpha, &mut frame)
                {
                    shared
                        .decode_errors
                        .hit(&format!("{}: alpha: {e}", shared.config.name));
                    decoder.decode(&job.data, &mut frame)?;
                }
                Ok(())
            }))
            .unwrap_or_else(|_| {
                if let Ok(fresh) = media::jpeg::Decoder::new() {
                    decoder = fresh;
                }
                Err(media::jpeg::Error::Codec("decoder panicked".into()))
            });
            decode_ns = started.elapsed().as_nanos() as u64;
            match decoded {
                Ok(()) => {
                    shared.decode_errors.clear(&shared.config.name);
                    Some(frame)
                }
                Err(e) => {
                    shared
                        .decode_errors
                        .hit(&format!("{}: {e}", shared.config.name));
                    None
                }
            }
        } else {
            None
        };
        let decoded = Decoded {
            generation: job.generation,
            seq: job.seq,
            timestamp_ns: job.timestamp_ns,
            arrived: job.arrived,
            decode_ns,
            catch_up: false,
            frame,
        };
        if done.send(decoded).is_err() {
            return;
        }
    }
}

/// Codecs this receiver can decode, best first.
fn decodable() -> Vec<Codec> {
    match media::video::decoding_available() {
        Ok(()) => vec![Codec::Hevc, Codec::H264, Codec::Jpeg],
        Err(why) => {
            log::info!("H.264/HEVC unavailable, JPEG only: {why}");
            vec![Codec::Jpeg]
        }
    }
}

/// Paces keyframe requests after decode errors. A receiver that cannot decode
/// a stream would otherwise ask every ping, and each answer resends a whole
/// group of pictures. The first request goes at once, later ones at doubling
/// intervals up to [`KeyframeAsk::MAX`]; a good decode resets the pace.
struct KeyframeAsk {
    next: Option<Instant>,
    interval: Duration,
}

impl KeyframeAsk {
    const FIRST: Duration = Duration::from_secs(1);
    const MAX: Duration = Duration::from_secs(30);

    fn new() -> Self {
        KeyframeAsk {
            next: None,
            interval: Self::FIRST,
        }
    }

    /// A decode failed at `now`: whether to ask the sender for a keyframe.
    fn failed(&mut self, now: Instant) -> bool {
        if self.next.is_some_and(|next| now < next) {
            return false;
        }
        self.next = Some(now + self.interval);
        self.interval = (self.interval * 2).min(Self::MAX);
        true
    }

    fn decoded(&mut self) {
        *self = Self::new();
    }
}

/// The open H.264/HEVC decoder and what it was opened for.
struct OpenDecoder {
    generation: u64,
    codec: Codec,
    extradata: Arc<Vec<u8>>,
    decoder: VideoDecoder,
}

/// Decodes H.264/HEVC packets in order with one decoder per stream. After an
/// error it drops packets until a keyframe and asks the sender for the
/// current group of pictures.
fn stream_decode_worker(
    shared: &Shared,
    jobs: &Rx<Job>,
    done: &Tx<Decoded>,
    free: &Rx<OwnedFrame>,
) {
    let mut open: Option<OpenDecoder> = None;
    let mut awaiting_keyframe = true;
    let mut ask = KeyframeAsk::new();
    // The stream a decoder last failed to open for: retried on its next
    // keyframe, not on every packet.
    let mut failed_open: Option<(u64, Codec, Arc<Vec<u8>>)> = None;
    for job in jobs.iter() {
        let mut frame = None;
        let mut decode_ns = 0;
        if job.generation == shared.generation.load(Ordering::Acquire) {
            let reusable = open.as_ref().is_some_and(|o| {
                o.generation == job.generation
                    && o.codec == job.codec
                    && o.extradata == job.extradata
            });
            if !reusable {
                open = None;
                awaiting_keyframe = true;
                let stream = (job.generation, job.codec, job.extradata.clone());
                if job.keyframe || failed_open.as_ref() != Some(&stream) {
                    open = open_decoder(shared, &job);
                    failed_open = open.is_none().then_some(stream);
                }
            }
            if let Some(o) = open.as_mut()
                && (job.keyframe || !awaiting_keyframe)
            {
                awaiting_keyframe = false;
                let started = Instant::now();
                let mut out: Option<OwnedFrame> = None;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    o.decoder.decode(&job.data, &mut |decoded| {
                        if job.catch_up {
                            return;
                        }
                        let mut owned = out
                            .take()
                            .or_else(|| free.try_recv().ok())
                            .unwrap_or_default();
                        owned.copy_from(decoded);
                        out = Some(owned);
                    })
                }));
                decode_ns = started.elapsed().as_nanos() as u64;
                match result {
                    Ok(Ok(_)) => {
                        shared.decode_errors.clear(&shared.config.name);
                        ask.decoded();
                        frame = out;
                    }
                    Ok(Err(e)) => {
                        shared
                            .decode_errors
                            .hit(&format!("{}: {e}", shared.config.name));
                        o.decoder.flush();
                        awaiting_keyframe = true;
                        if ask.failed(Instant::now()) {
                            shared.keyframe_wanted.store(true, Ordering::Relaxed);
                        }
                    }
                    Err(_) => {
                        log::error!("{}: video decoder panicked", shared.config.name);
                        open = None;
                        if ask.failed(Instant::now()) {
                            shared.keyframe_wanted.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        let decoded = Decoded {
            generation: job.generation,
            seq: job.seq,
            timestamp_ns: job.timestamp_ns,
            arrived: job.arrived,
            decode_ns,
            catch_up: job.catch_up,
            frame,
        };
        if done.send(decoded).is_err() {
            return;
        }
    }
}

fn open_decoder(shared: &Shared, job: &Job) -> Option<OpenDecoder> {
    let codec = match job.codec {
        Codec::H264 => VideoCodec::H264,
        Codec::Hevc => VideoCodec::Hevc,
        _ => return None,
    };
    match VideoDecoder::new(codec, &job.extradata, true) {
        Ok(decoder) => {
            let how = if decoder.is_hardware() {
                "hardware"
            } else {
                "software"
            };
            log::info!("{}: decoding {codec:?} in {how}", shared.config.name);
            Some(OpenDecoder {
                generation: job.generation,
                codec: job.codec,
                extradata: job.extradata.clone(),
                decoder,
            })
        }
        Err(e) => {
            shared
                .decode_errors
                .hit(&format!("{}: {e}", shared.config.name));
            None
        }
    }
}

/// Hands frames to the sink in arrival order.
/// Frames decoded but not yet shown, in sequence order, for one generation.
struct Ready {
    generation: u64,
    next: u64,
    pending: BTreeMap<u64, Decoded>,
}

impl Ready {
    fn insert(&mut self, decoded: Decoded, free: &Tx<OwnedFrame>) {
        if decoded.generation != self.generation {
            if decoded.generation < self.generation {
                recycle(free, decoded.frame);
                return;
            }
            self.generation = decoded.generation;
            self.next = 0;
            for (_, stale) in std::mem::take(&mut self.pending) {
                recycle(free, stale.frame);
            }
        }
        self.pending.insert(decoded.seq, decoded);
    }

    /// Whether the frame after the one being shown is decoded and showable.
    fn newer_ready(&self) -> bool {
        self.pending
            .get(&self.next)
            .is_some_and(|d| !d.catch_up && d.frame.is_some())
    }
}

/// Hands frames to the sink in arrival order. A frame more than
/// [`LATE_NS`] old is skipped when the next one is already decoded.
fn present_worker(shared: &Shared, done: &Rx<Decoded>, free: &Tx<OwnedFrame>) {
    let mut ready = Ready {
        generation: 0,
        next: 0,
        pending: BTreeMap::new(),
    };
    for decoded in done.iter() {
        ready.insert(decoded, free);
        // Take everything already decoded, so a newer frame can replace a
        // late one.
        while let Ok(more) = done.try_recv() {
            ready.insert(more, free);
        }
        while let Some(decoded) = ready.pending.remove(&ready.next) {
            ready.next += 1;
            let current = decoded.generation == shared.generation.load(Ordering::Acquire);
            let mapped = shared.to_local(decoded.timestamp_ns);
            let now = clock::now();
            let late = mapped.is_some_and(|capture| now.saturating_sub(capture) > LATE_NS);
            match (current, decoded.frame.as_ref(), mapped) {
                _ if decoded.catch_up => {}
                (true, Some(_), Some(_)) if late && ready.newer_ready() => {
                    shared.dropped_behind();
                }
                (true, Some(frame), Some(capture)) => {
                    let (color, transfer) = {
                        let stream = lock(&shared.stream);
                        (
                            stream.color.clone().unwrap_or(DEFAULT_COLOR),
                            stream.transfer,
                        )
                    };
                    if let Some(frame_ref) = frame.as_frame_ref() {
                        shared.sink.video(&frame_ref, capture, &color, transfer);
                        let now = clock::now();
                        lock(&shared.stats).presented(
                            now,
                            capture,
                            decoded.arrived,
                            decoded.decode_ns,
                        );
                        shared.caught_up(now);
                    }
                }
                (true, _, _) => lock(&shared.stats).dropped(),
                _ => {}
            }
            recycle(free, decoded.frame);
        }
    }
}

fn recycle(free: &Tx<OwnedFrame>, frame: Option<OwnedFrame>) {
    if let Some(frame) = frame {
        let _ = free.try_send(frame);
    }
}

/// BT.709 limited range, used only if a sender sends video before StreamInfo.
const DEFAULT_COLOR: ColorInfo = ColorInfo {
    matrix: [
        1.164_384, 0.0, 1.792_741, -0.972_945, 1.164_384, -0.213_249, -0.532_909, 0.301_483,
        1.164_384, 2.112_402, 0.0, -1.133_402, 0.0, 0.0, 0.0, 1.0,
    ],
    range_min: [0.062_745, 0.062_745, 0.062_745],
    range_max: [0.921_569, 0.941_176, 0.941_176],
    full_range: false,
};

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name.to_owned()).spawn(f)
}

#[cfg(test)]
mod keyframe_ask_tests {
    use super::*;

    #[test]
    fn repeated_decode_errors_ask_for_keyframes_ever_more_rarely() {
        let start = Instant::now();
        let mut ask = KeyframeAsk::new();
        // Errors every 100 ms for two minutes.
        let asked: Vec<u64> = (0..1200u64)
            .filter(|i| ask.failed(start + Duration::from_millis(i * 100)))
            .map(|i| i / 10)
            .collect();
        // Seconds 0, 1, 3, 7, 15, 31, then every 30.
        assert_eq!(asked, [0, 1, 3, 7, 15, 31, 61, 91]);
    }

    #[test]
    fn a_good_decode_lets_the_next_error_ask_at_once() {
        let start = Instant::now();
        let mut ask = KeyframeAsk::new();
        assert!(ask.failed(start));
        assert!(!ask.failed(start + Duration::from_millis(500)));
        ask.decoded();
        assert!(ask.failed(start + Duration::from_millis(600)));
    }
}

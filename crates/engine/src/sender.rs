//! Sender: accepts receivers, encodes frames off the OBS thread and fans the
//! encoded bytes out to every receiver (docs/DESIGN.md §4, §8, §9).
//!
//! Threads: one acceptor, one handshake/reader and one writer per receiver,
//! and one JPEG encode thread. All of them are joined when the [`Sender`]
//! drops.
//!
//! A receiver that lists [`Codec::JpegStrips`] gets each JPEG frame in parts,
//! a strip at a time as the strips are coded ([`proto::VideoPart`]); every
//! other receiver gets the whole frame ([`proto::Video`]) once it is done.
//! One that also lists [`Codec::JpegTiles`] gets frames in tiles: only the
//! tiles that changed since the last frame it took, and every tile after a
//! [`Message::TileResync`] (docs/DESIGN.md §6).
//!
//! A receiver may [`Subscribe`] to part of the stream before its first
//! Ping: no video, or some audio tracks. It then gets only those; one that
//! does not subscribe gets everything.
//!
//! With [`SenderConfig::adaptive_quality`], a video receiver's reports,
//! queue or drops can lower JPEG quality. The sender raises it again
//! when all video receivers have room for more data.

mod bitrate;
mod filler;
mod pacing;
pub use bitrate::Bitrate;

use std::collections::{HashMap, VecDeque};
use std::io::{self, IoSlice, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender as Tx, TrySendError, bounded};
use media::jpeg::{TILE_WIDTH, TileMask, Tolerance};
use media::{FrameRef, OwnedFrame};
use proto::announce::{Announce, Auth};
use proto::pairing::PairingCode;
use proto::secure::Session;
use proto::{
    AudioTiming, Bye, ByeReason, Codec, ColorInfo, Hello, Message, PROTOCOL_VERSION, Pong,
    ReceiverReport, SenderStats, StreamInfo, Subscribe, Transfer, VideoInfo,
};

use crate::clock;
use crate::discovery::{Announcer, Discovery};
use crate::governor::{self, Governor, Load};
use crate::tcpinfo::{self, TcpLog};
use crate::util::{
    BufferPool, Episode, ReadHandle, SILENCE_TIMEOUT, STATS_LOG_INTERVAL_NS, duration, hang_up,
    lock, read_lock, timed_out, write_lock,
};
use crate::version::Version;

/// How much video a receiver may have queued before its video is dropped.
const MAX_QUEUED: Duration = Duration::from_millis(500);
/// Hard cap on queued messages per receiver, whatever their timestamps say.
/// A frame's parts count as one message.
const MAX_QUEUED_MESSAGES: usize = 2_000;
/// Largest group of pictures kept for late joiners (about 1 s at 100 Mbps
/// plus headroom); a larger one is dropped and joiners wait for a keyframe.
const MAX_GOP_BYTES: usize = 32 << 20;
/// A receiver gets the cached group of pictures at most this often.
const GOP_RESEND_INTERVAL: Duration = Duration::from_secs(1);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// Whole handshake, Hello to first Ping, however slowly the peer trickles.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);
/// Connections allowed to be handshaking at once; more are closed at accept.
const MAX_HANDSHAKING: usize = 16;
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Unsent pongs kept per receiver.
const MAX_PONGS: usize = 8;
const ACCEPT_POLL: Duration = Duration::from_millis(50);
/// Ports to try for an automatic one. A try fails when an IPv6 socket has
/// the port, or something took it in the moment after it was found unused.
const AUTO_PORT_TRIES: usize = 16;
/// How often each receiver gets a `SenderStats`.
const STATS_INTERVAL_NS: u64 = 1_000_000_000;
/// A receiver's link capacity paces strip coding and writing for this long after its
/// report (receivers report about every 500 ms).
const LINK_RATE_FRESH_NS: u64 = 3_000_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SenderConfig {
    /// Stable id of this sender (stored in the plugin's settings).
    pub id: String,
    /// Name shown to receivers; the plugin substitutes the hostname if empty.
    pub name: String,
    /// TCP port; 0 picks a free one.
    pub port: u16,
    /// Listen and announce only on this address's interface (docs/DESIGN.md §5);
    /// `None` for every interface.
    pub bind: Option<IpAddr>,
    /// Paired mode: receivers must know this code (docs/DESIGN.md §10). `None` is
    /// Open mode, unencrypted.
    pub pairing: Option<PairingCode>,
    /// What receivers get: `Jpeg` encodes frames from [`Sender::push_video`];
    /// `H264`/`Hevc` forward packets from [`Sender::push_packet`] (docs/DESIGN.md §6).
    pub codec: Codec,
    /// JPEG quality 1..=100; with `adaptive_quality`, the most it uses.
    pub quality: u8,
    /// Lower the JPEG quality while the network is busy, down to 70 (or
    /// `quality`, if lower), and raise it again once the network is clear.
    pub adaptive_quality: bool,
    pub has_video: bool,
    /// OBS mixes to send: bit n is track n + 1. Zero sends no audio.
    pub audio_tracks: u8,
    /// How far a tile of a frame in tiles may stay from what receivers
    /// hold and still be skipped (docs/DESIGN.md §6).
    pub tile_tolerance: Tolerance,
}

/// A sender. Dropping it disconnects every receiver and joins every thread.
pub struct Sender {
    shared: Arc<Shared>,
    jobs: Option<Tx<Job>>,
    threads: Vec<JoinHandle<()>>,
    announcer: Option<Announcer>,
    port: u16,
}

struct Shared {
    config: SenderConfig,
    stop: AtomicBool,
    /// Receivers that completed the handshake. Read-mostly so OBS's real-time
    /// audio/video threads never block each other or UI snapshots.
    conns: RwLock<Vec<Arc<Conn>>>,
    /// Cached counts/masks updated under `conns.write()` for lock-free early
    /// return on OBS's real-time threads.
    video_receivers: AtomicUsize,
    audio_tracks_wanted: AtomicU8,
    /// Tracks wanted by at least one receiver with / without `AudioSilence`.
    audio_silence_tracks: AtomicU8,
    audio_legacy_tracks: AtomicU8,
    /// Every accepted socket until its connection thread ends, so `Drop` can
    /// shut down sockets still in the handshake. A socket that is still
    /// handshaking carries its deadline; the accept loop shuts it down when
    /// the deadline passes.
    sockets: Mutex<HashMap<u64, (TcpStream, Option<Instant>)>>,
    next_socket: AtomicU64,
    /// Told the receiver counts after every connect and disconnect.
    on_receivers: Box<dyn Fn(Receivers) + Send + Sync>,
    notify: Mutex<()>,
    /// Last stream description; sent to each new receiver first.
    stream: Mutex<Option<StreamInfo>>,
    /// Packets since the last keyframe, for late joiners (docs/DESIGN.md §6). Locked
    /// only while holding `stream`, so joins see a consistent cut.
    gop: Mutex<Gop>,
    /// Per-receiver threads, joined on drop.
    conn_threads: Mutex<Vec<JoinHandle<()>>>,
    /// Frames free for copying into, so the OBS thread never allocates twice.
    free: (Tx<OwnedFrame>, Receiver<OwnedFrame>),
    frames_allocated: AtomicUsize,
    /// The encoder keeps the last frame sent in tiles: one frame more may
    /// exist while it does.
    holding: AtomicBool,
    /// Encode time, exponentially averaged over about 16 frames, in µs.
    encode_us: AtomicU64,
    /// Tiles of frames sent in tiles: all, coded, and skipped although they
    /// differ (within the tile tolerance), for the log.
    tile_counts: [AtomicU64; 3],
    /// The JPEG quality of the latest frame.
    quality: AtomicU8,
    /// Time between frames, averaged over about 8, in ns; 0 before two.
    frame_interval_ns: AtomicU64,
    dropped: AtomicU64,
    busy: Episode,
    /// Tracks persistent audio capture-to-send delay and OBS audio buffering.
    audio_lag: Mutex<AudioLagTracker>,
    /// Packed `(buffering_us << 32) | hold_us` for lock-free reads.
    audio_timing: AtomicU64,
    /// Buffers for frame parts, back from the last connection that wrote
    /// each one.
    part_buffers: BufferPool,
}

struct Job {
    video: VideoInfo,
    timestamp_ns: u64,
    frame: OwnedFrame,
}

/// Frames in flight: one encoding, up to three waiting. Each frame is
/// encoded in strips across the cores (`media::jpeg`), so one encode thread
/// keeps up, and frames leave in capture order with no thread to reorder
/// them. The waiting room is for bursts: after a stall OBS delivers the
/// frames it rendered late back to back. With room for only one, a 3-vCPU
/// machine dropped 18 % of 1080p60 frames; with three, 2 %. A frame waits
/// only during a burst, so steady-state latency is the same.
const FRAMES_IN_FLIGHT: usize = 4;

/// How many receivers are connected, and how many of them take video.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Receivers {
    pub all: usize,
    pub video: usize,
}

impl Sender {
    /// Starts listening and announcing. `on_receivers` is called with the
    /// receiver counts after each connect and disconnect, from engine
    /// threads, so the program output can capture video only while someone
    /// watches it, and audio while anyone listens.
    pub fn start(
        config: SenderConfig,
        discovery: &Discovery,
        on_receivers: impl Fn(Receivers) + Send + Sync + 'static,
    ) -> io::Result<Sender> {
        let mut sender = Self::listen(config, on_receivers)?;
        let shared = &sender.shared;
        let port = sender.port;
        let config_bind = shared.config.bind;
        let announce = Announce {
            id: shared.config.id.clone(),
            name: shared.config.name.clone(),
            protocol: PROTOCOL_VERSION,
            auth: auth(&shared.config),
            codecs: vec![shared.config.codec],
            has_audio: shared.config.audio_tracks != 0,
            has_video: shared.config.has_video,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        };
        sender.announcer = Some(discovery.announce(&announce, port, config_bind)?);
        log::info!("sender '{}' listening on port {port}", announce.name);
        Ok(sender)
    }

    /// Starts TCP without advertising it. Useful when a relay advertises
    /// its own endpoints and clients must always go through that relay.
    pub fn listen(
        config: SenderConfig,
        on_receivers: impl Fn(Receivers) + Send + Sync + 'static,
    ) -> io::Result<Sender> {
        let config = SenderConfig {
            name: crate::util::fit_name(config.name),
            ..config
        };
        let listeners = listen(config.bind, config.port)?;
        let port = listeners[0].local_addr()?.port();

        let config_quality = config.quality;
        let stream_info = StreamInfo {
            codec: config.codec,
            video: None,
            audio_tracks: config.audio_tracks,
        };
        let shared = Arc::new(Shared {
            config,
            on_receivers: Box::new(on_receivers),
            notify: Mutex::new(()),
            stop: AtomicBool::new(false),
            conns: RwLock::new(Vec::new()),
            video_receivers: AtomicUsize::new(0),
            audio_tracks_wanted: AtomicU8::new(0),
            audio_silence_tracks: AtomicU8::new(0),
            audio_legacy_tracks: AtomicU8::new(0),
            // Announces the configured audio tracks up front, so a receiver
            // knows which tracks exist before any audio arrives.
            stream: Mutex::new(Some(stream_info)),
            gop: Mutex::new(Gop::default()),
            conn_threads: Mutex::new(Vec::new()),
            sockets: Mutex::new(HashMap::new()),
            next_socket: AtomicU64::new(0),
            // One more while the encoder keeps the last frame sent in tiles.
            free: bounded(FRAMES_IN_FLIGHT + 1),
            frames_allocated: AtomicUsize::new(0),
            holding: AtomicBool::new(false),
            encode_us: AtomicU64::new(0),
            tile_counts: Default::default(),
            quality: AtomicU8::new(config_quality),
            frame_interval_ns: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            busy: Episode::new("dropping frames: encoders busy"),
            audio_lag: Mutex::new(AudioLagTracker::default()),
            audio_timing: AtomicU64::new(0),
            part_buffers: BufferPool::new(),
        });

        let (jobs_tx, jobs_rx) = bounded::<Job>(FRAMES_IN_FLIGHT);
        let mut threads = Vec::new();
        {
            let shared = shared.clone();
            threads.push(spawn("teleport-encode", move || {
                crate::util::keep_running("encoder", || encode_worker(&shared, &jobs_rx))
            })?);
        }
        {
            let shared = shared.clone();
            threads.push(spawn("teleport-accept", move || {
                crate::util::keep_running("listener", || accept_loop(&shared, &listeners))
            })?);
        }

        Ok(Sender {
            shared,
            jobs: Some(jobs_tx),
            threads,
            announcer: None,
            port,
        })
    }

    /// The TCP port actually bound.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Receivers that completed the handshake.
    pub fn receiver_count(&self) -> usize {
        read_lock(&self.shared.conns).len()
    }

    /// Connected receivers, for the Tools dialog.
    pub fn receivers(&self) -> Vec<ReceiverInfo> {
        read_lock(&self.shared.conns)
            .iter()
            .map(|c| c.info())
            .collect()
    }

    /// Frames dropped because encoders or receivers could not keep up.
    pub fn dropped_frames(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// The JPEG quality of the latest frame: `config.quality`, or lower
    /// while [`SenderConfig::adaptive_quality`] finds the network busy.
    pub fn quality(&self) -> u8 {
        self.shared.quality.load(Ordering::Relaxed)
    }

    /// Persistent sender-side audio capture-to-send hold and extra OBS audio
    /// buffering observed across recent packets.
    pub fn audio_timing(&self) -> AudioTiming {
        self.shared.audio_timing()
    }

    /// Queues one video frame. Copies it and returns; never blocks.
    pub fn push_video(&self, frame: &FrameRef<'_>, timestamp_ns: u64, color: &ColorInfo) {
        let size = (frame.width(), frame.height());
        self.push_frame(size, timestamp_ns, color, |owned| owned.copy_from(frame));
    }

    /// Queues `frame` like [`push_video`](Self::push_video), without
    /// copying it: it is swapped for a spare frame of the sender's, which the
    /// caller fills next time. Left as it is when not taken (no receiver
    /// takes video, or the frame is dropped) or when never filled.
    pub fn push_owned_video(&self, frame: &mut OwnedFrame, timestamp_ns: u64, color: &ColorInfo) {
        if frame.format().is_none() {
            return;
        }
        let size = (frame.width(), frame.height());
        self.push_frame(size, timestamp_ns, color, |owned| {
            std::mem::swap(owned, frame);
        });
    }

    /// Queues a `width`×`height` frame that `fill` puts into a frame from
    /// the pool. Swapping keeps the count: a frame out of the pool for one
    /// into it.
    fn push_frame(
        &self,
        (width, height): (u32, u32),
        timestamp_ns: u64,
        color: &ColorInfo,
        fill: impl FnOnce(&mut OwnedFrame),
    ) {
        let shared = &self.shared;
        if !shared.config.has_video
            || shared.config.codec != Codec::Jpeg
            || shared.video_receivers.load(Ordering::Relaxed) == 0
        {
            return;
        }
        let mut owned = match shared.free.1.try_recv() {
            Ok(frame) => frame,
            Err(_) if shared.frames_allocated.load(Ordering::Relaxed) < shared.frames_allowed() => {
                shared.frames_allocated.fetch_add(1, Ordering::Relaxed);
                OwnedFrame::new()
            }
            Err(_) => {
                shared.dropped.fetch_add(1, Ordering::Relaxed);
                shared.busy.hit(&shared.config.name);
                return;
            }
        };
        fill(&mut owned);
        let job = Job {
            video: VideoInfo {
                width,
                height,
                color: color.clone(),
                transfer: Transfer::Sdr,
                extradata: Vec::new(),
            },
            timestamp_ns,
            frame: owned,
        };
        if let Some(jobs) = &self.jobs {
            // Never full: at most `FRAMES_IN_FLIGHT` frames exist besides
            // the one kept for tiles, and the channel holds as many jobs. It
            // only fails while shutting down.
            match jobs.try_send(job) {
                Ok(()) => shared.busy.clear(&shared.config.name),
                Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) => {
                    shared.recycle(job.frame);
                }
            }
        }
    }

    /// Forwards one encoded access unit (Annex B) to every receiver and keeps
    /// it for late joiners until the next keyframe. `video` describes the
    /// stream, parameter sets included. For `H264`/`Hevc` senders only.
    pub fn push_packet(&self, video: &VideoInfo, data: &[u8], keyframe: bool, timestamp_ns: u64) {
        let shared = &self.shared;
        if !shared.config.has_video || shared.config.codec == Codec::Jpeg {
            return;
        }
        let mut bytes = Vec::new();
        let data = filler::picture(shared.config.codec, data);
        if let Err(e) = proto::encode_video(&mut bytes, timestamp_ns, keyframe, false, data, &[]) {
            log::warn!("{}: packet not sent: {e}", shared.context());
            return;
        }
        let bytes = Arc::new(bytes);
        let mut stream = lock(&shared.stream);
        let changed = stream.as_ref().and_then(|info| info.video.as_ref()) != Some(video);
        if changed {
            shared.update_video_info(&mut stream, video.clone());
        }
        {
            let mut gop = lock(&shared.gop);
            if keyframe || changed {
                gop.clear();
            }
            // Before the first keyframe nothing decodes; keep nothing.
            if keyframe || !gop.packets.is_empty() {
                if gop.bytes + bytes.len() > MAX_GOP_BYTES {
                    log::warn!(
                        "{}: group of pictures over {} MiB; late joiners wait for a keyframe",
                        shared.context(),
                        MAX_GOP_BYTES >> 20
                    );
                    gop.clear();
                } else {
                    // Share the live encoded buffer; the catch-up copy (with
                    // the 1-bit catch_up flag set) is only materialized if a
                    // receiver actually joins late or requests a keyframe.
                    gop.bytes += bytes.len();
                    let mut item = Item::video(timestamp_ns, keyframe, bytes.clone());
                    item.catch_up = true;
                    gop.packets.push(GopPacket { item, replay: None });
                }
            }
        }
        shared.broadcast_to(Item::video(timestamp_ns, keyframe, bytes), |c| c.video);
    }

    /// Queues one audio packet of `track` (OBS mix index, 0..6): `planes`
    /// holds one f32 slice per channel, each `frames` long. Ignored unless the
    /// config sends that track and a receiver wants it. Copies and returns;
    /// never blocks.
    pub fn push_audio(
        &self,
        track: u8,
        planes: &[&[f32]],
        frames: u32,
        sample_rate: u32,
        timestamp_ns: u64,
    ) {
        let shared = &self.shared;
        let bit = 1u8 << track;
        if track >= proto::MAX_AUDIO_TRACKS
            || shared.config.audio_tracks & bit == 0
            || shared.audio_tracks_wanted.load(Ordering::Relaxed) & bit == 0
        {
            return;
        }
        shared.note_audio_lag(clock::now(), timestamp_ns, frames, sample_rate);
        if is_silent_audio(planes, frames as usize) {
            let channels = u16::try_from(planes.len());
            if let Ok(channels) = channels
                && shared.audio_silence_tracks.load(Ordering::Relaxed) & bit != 0
            {
                let mut bytes = Vec::with_capacity(32);
                if proto::encode_audio_silence(
                    &mut bytes,
                    timestamp_ns,
                    track,
                    sample_rate,
                    channels,
                    frames,
                )
                .is_ok()
                {
                    shared.broadcast_to(Item::audio(timestamp_ns, Arc::new(bytes)), |c| {
                        c.wants(track) && c.audio_silence
                    });
                }
            }
            if shared.audio_legacy_tracks.load(Ordering::Relaxed) & bit != 0 {
                let mut bytes = Vec::new();
                if proto::encode_audio(&mut bytes, timestamp_ns, track, sample_rate, planes, frames)
                    .is_ok()
                {
                    shared.broadcast_to(Item::audio(timestamp_ns, Arc::new(bytes)), |c| {
                        c.wants(track) && !c.audio_silence
                    });
                }
            }
            return;
        }
        let mut bytes = Vec::new();
        if proto::encode_audio(&mut bytes, timestamp_ns, track, sample_rate, planes, frames).is_ok()
        {
            shared.broadcast_to(Item::audio(timestamp_ns, Arc::new(bytes)), |c| {
                c.wants(track)
            });
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.announcer.take();
        self.jobs.take();
        // `serve` registers under these locks only while `stop` is unset, so
        // nothing registers after these drains.
        let drained: Vec<_> = {
            let mut conns = write_lock(&self.shared.conns);
            let drained = conns.drain(..).collect();
            self.shared.refresh_audience(&conns);
            drained
        };
        for conn in drained {
            conn.close();
        }
        for (_, (socket, _)) in lock(&self.shared.sockets).drain() {
            hang_up(&socket);
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        let conn_threads: Vec<_> = lock(&self.shared.conn_threads).drain(..).collect();
        for thread in conn_threads {
            let _ = thread.join();
        }
        log::info!("sender '{}' stopped", self.shared.config.name);
    }
}

impl Shared {
    /// Updates lock-free audience hints from `conns`. Caller holds `conns` write lock.
    fn refresh_audience(&self, conns: &[Arc<Conn>]) {
        let video = conns.iter().filter(|c| c.video).count();
        let (mut tracks, mut silence, mut legacy) = (0u8, 0u8, 0u8);
        for c in conns {
            tracks |= c.tracks;
            if c.audio_silence {
                silence |= c.tracks;
            } else {
                legacy |= c.tracks;
            }
        }
        self.video_receivers.store(video, Ordering::Release);
        self.audio_tracks_wanted.store(tracks, Ordering::Release);
        self.audio_silence_tracks.store(silence, Ordering::Release);
        self.audio_legacy_tracks.store(legacy, Ordering::Release);
    }

    /// Reports the current counts. Serialized and read inside the lock, so
    /// the last report always carries the final counts even when connects
    /// and disconnects race.
    fn receivers_changed(&self) {
        let _serial = lock(&self.notify);
        let receivers = {
            let conns = read_lock(&self.conns);
            Receivers {
                all: conns.len(),
                video: conns.iter().filter(|c| c.video).count(),
            }
        };
        if !self.stop.load(Ordering::Acquire) {
            (self.on_receivers)(receivers);
        }
    }

    fn context(&self) -> &str {
        &self.config.name
    }

    fn audio_timing(&self) -> AudioTiming {
        unpack_audio_timing(self.audio_timing.load(Ordering::Relaxed))
    }

    fn note_audio_lag(&self, now: u64, timestamp_ns: u64, frames: u32, sample_rate: u32) {
        let update = {
            let mut tracker = lock(&self.audio_lag);
            let update = tracker.record(now, timestamp_ns, frames, sample_rate);
            if let Some(timing) = update {
                let buffering_ms = timing.buffering_us / 1_000;
                if buffering_ms >= AudioLagTracker::WARN_THRESHOLD_MS
                    && (tracker.warned_ms == 0
                        || buffering_ms >= tracker.warned_ms + AudioLagTracker::WARN_THRESHOLD_MS)
                {
                    tracker.warned_ms = buffering_ms;
                    log::warn!(
                        "{}: sender OBS audio buffering is ~{buffering_ms} ms; receivers will adapt automatically (restart OBS on this PC to clear)",
                        self.context()
                    );
                } else if tracker.warned_ms > 0 && buffering_ms < 10 {
                    tracker.warned_ms = 0;
                    log::info!(
                        "{}: sender OBS audio buffering cleared (~{buffering_ms} ms)",
                        self.context()
                    );
                }
            }
            update
        };
        if let Some(timing) = update {
            self.audio_timing
                .store(pack_audio_timing(timing), Ordering::Relaxed);
            let mut bytes = Vec::new();
            if proto::encode(&Message::AudioTiming(timing), &mut bytes).is_ok() {
                self.broadcast_to(Item::audio_timing(Arc::new(bytes)), |c| c.audio_timing);
            }
        }
    }

    /// The time between frames, or 60 fps's before it is known.
    fn frame_interval_ns(&self) -> u64 {
        match self.frame_interval_ns.load(Ordering::Relaxed) {
            0 => 16_666_667,
            ns => ns,
        }
    }

    /// Notes the gap since the previous frame's timestamp. Gaps outside 1 ms
    /// to 200 ms are a restart or a pause, not the frame rate.
    fn frame_gap(&self, gap_ns: u64) {
        if !(1_000_000..=200_000_000).contains(&gap_ns) {
            return;
        }
        let average = self.frame_interval_ns.load(Ordering::Relaxed);
        self.frame_interval_ns.store(
            if average == 0 {
                gap_ns
            } else {
                (average * 7 + gap_ns) / 8
            },
            Ordering::Relaxed,
        );
    }

    /// The busiest video receiver, including links too full to raise quality.
    fn network_load(&self, now: u64) -> Load {
        let interval = self.frame_interval_ns();
        let conns = read_lock(&self.conns);
        // Ask every receiver, not just until one is busy: asking resets
        // each one's "since last asked".
        conns
            .iter()
            .filter(|c| c.video)
            .map(|c| c.load(now, interval))
            .max()
            .unwrap_or(Load::Clear)
    }

    fn set_video_info(&self, video: VideoInfo) {
        let mut stream = lock(&self.stream);
        self.update_video_info(&mut stream, video);
    }

    /// Caller holds the `stream` lock.
    fn update_video_info(&self, stream: &mut Option<StreamInfo>, video: VideoInfo) {
        let current = stream.get_or_insert_with(|| StreamInfo {
            codec: self.config.codec,
            video: None,
            audio_tracks: self.config.audio_tracks,
        });
        if current.video.as_ref() != Some(&video) {
            current.video = Some(video);
            self.send_stream_info(current);
        }
    }

    /// Caller holds the `stream` lock, so stream updates stay ordered.
    fn send_stream_info(&self, info: &StreamInfo) {
        let mut bytes = Vec::new();
        if proto::encode(&Message::StreamInfo(info.clone()), &mut bytes).is_ok() {
            let bytes = Arc::new(bytes);
            for conn in read_lock(&self.conns).iter() {
                conn.push(Item::control(bytes.clone()), self.context());
            }
        }
    }

    /// Queues the cached group of pictures for `conn`, marked catch-up, at
    /// most once per [`GOP_RESEND_INTERVAL`]. Caller holds the `stream` lock.
    fn send_gop(&self, conn: &Conn) {
        if !conn.video {
            return;
        }
        {
            let mut last = lock(&conn.last_gop);
            if last.is_some_and(|t| t.elapsed() < GOP_RESEND_INTERVAL) {
                return;
            }
            *last = Some(Instant::now());
        }
        for entry in &mut lock(&self.gop).packets {
            let replay = entry.replay.get_or_insert_with(|| {
                let mut bytes = (*entry.item.bytes).clone();
                proto::set_video_catch_up(&mut bytes, true);
                Arc::new(bytes)
            });
            let mut item = entry.item.clone();
            item.bytes = replay.clone();
            conn.push(item, self.context());
        }
    }

    fn broadcast_to(&self, item: Item, to: impl Fn(&Conn) -> bool) {
        for conn in read_lock(&self.conns).iter().filter(|c| to(c)) {
            conn.push(item.clone(), self.context());
        }
    }

    /// Frames that may exist: [`FRAMES_IN_FLIGHT`], and one more while the
    /// encoder keeps the last frame sent in tiles.
    fn frames_allowed(&self) -> usize {
        FRAMES_IN_FLIGHT + usize::from(self.holding.load(Ordering::Relaxed))
    }

    /// Returns a frame to the pool, or frees it if more frames exist than
    /// may now.
    fn recycle(&self, frame: OwnedFrame) {
        let over = self.frames_allocated.load(Ordering::Relaxed) > self.frames_allowed();
        if over || self.free.0.try_send(frame).is_err() {
            self.frames_allocated.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// [`Self::tile_counts`] as they stand: all, coded, skipped within the
    /// tolerance.
    fn tile_counts(&self) -> [u64; 3] {
        self.tile_counts
            .each_ref()
            .map(|n| n.load(Ordering::Relaxed))
    }

    /// Which kinds of video receivers there are.
    fn audience(&self) -> Audience {
        let conns = read_lock(&self.conns);
        let video = || conns.iter().filter(|c| c.video);
        Audience {
            tiles: video().any(|c| c.tiles),
            strips: video().any(|c| c.parts && !c.tiles),
            whole: video().any(|c| !c.parts),
        }
    }

    /// The link rate strip coding must keep up with ([`parts_link_bps`]).
    fn parts_link_bps(&self, now: u64) -> Option<u64> {
        parts_link_bps(read_lock(&self.conns).iter().map(|c| &**c), now)
    }

    /// Sends one part of a frame, as a byte range of its JPEG, to the
    /// receivers that take parts; with `tiles`, not to those that take
    /// tiles.
    fn send_part(&self, timestamp_ns: u64, part: media::jpeg::Part<'_>, tiles: bool) {
        // Framing reserves what the part needs.
        let mut bytes = self.part_buffers.take(0);
        match proto::encode_video_part(&mut bytes, timestamp_ns, part.index, part.last, part.data) {
            Ok(()) => {
                let item = Item::part(timestamp_ns, part.index, part.last, Arc::new(bytes));
                self.broadcast_to(item, |c| c.video && c.parts && !(tiles && c.tiles));
            }
            Err(e) => log::warn!("{}: frame part not sent: {e}", self.context()),
        }
    }

    /// Sends one strip of a frame in tiles to the receivers that take
    /// tiles, noting at its first part which of them took the frame.
    fn send_tile_part(&self, timestamp_ns: u64, index: u16, last: bool, data: &[u8]) {
        let mut bytes = self.part_buffers.take(0);
        if let Err(e) = proto::encode_tile_part(&mut bytes, timestamp_ns, index, last, data) {
            log::warn!("{}: frame part not sent: {e}", self.context());
            return;
        }
        let item = Item::part(timestamp_ns, index, last, Arc::new(bytes));
        for conn in read_lock(&self.conns).iter().filter(|c| c.video && c.tiles) {
            let took = conn.push(item.clone(), self.context());
            if index == 0 {
                conn.took.store(took, Ordering::Relaxed);
            }
        }
    }

    /// Before a frame in tiles of `len` tiles: the tiles some receiver
    /// may not hold, which the frame must code too.
    fn tiles_begin(&self, len: usize) -> TileMask {
        let mut resend = TileMask::filled(len, false);
        for conn in read_lock(&self.conns).iter().filter(|c| c.video && c.tiles) {
            conn.took.store(false, Ordering::Relaxed);
            let stale = lock(&conn.stale);
            conn.frame_resyncs.store(stale.resyncs, Ordering::Relaxed);
            match &stale.mask {
                Some(mask) if mask.len() == len => resend.add(mask),
                _ => resend = TileMask::filled(len, true),
            }
        }
        resend
    }

    /// After a frame in tiles: a receiver that took it holds every tile
    /// now; one that did not is missing the tiles that `changed`. With
    /// `coded` false (the frame failed partway) none can be sure of any.
    fn tiles_end(&self, changed: &TileMask, coded: bool) {
        for conn in read_lock(&self.conns).iter().filter(|c| c.video && c.tiles) {
            let mut stale = lock(&conn.stale);
            // A TileResync came while the frame was coded: it may not
            // have covered what the receiver lost.
            if stale.resyncs != conn.frame_resyncs.load(Ordering::Relaxed) || !coded {
                stale.mask = None;
                continue;
            }
            if conn.took.load(Ordering::Relaxed) {
                stale.mask = Some(TileMask::filled(changed.len(), false));
            } else if let Some(mask) = stale.mask.as_mut() {
                if mask.len() == changed.len() {
                    mask.add(changed);
                } else {
                    stale.mask = None;
                }
            }
        }
    }

    /// Frames in parts went to receivers that take tiles: their
    /// references hold none of it.
    fn tiles_lost(&self) {
        for conn in read_lock(&self.conns).iter().filter(|c| c.video && c.tiles) {
            lock(&conn.stale).mask = None;
        }
    }
}

/// Which kinds of video receivers a sender has.
#[derive(Clone, Copy, Debug, Default)]
struct Audience {
    /// Some take frames in tiles.
    tiles: bool,
    /// Some take frames in parts but not in tiles.
    strips: bool,
    /// Some take whole frames.
    whole: bool,
}

/// What a receiver's reference may lack.
#[derive(Debug, Default)]
struct Stale {
    /// Tiles it may not hold; None for every tile (it has none yet, or
    /// asked for all with a TileResync).
    mask: Option<TileMask>,
    /// TileResyncs it sent.
    resyncs: u64,
}

/// The link rate strip coding must keep up with: the fastest that receivers
/// taking parts recently reported, when every video receiver takes parts
/// and has reported one. None codes as fast as the crew can (a receiver of
/// whole frames waits for all of its strips).
fn parts_link_bps<'a>(conns: impl IntoIterator<Item = &'a Conn>, now: u64) -> Option<u64> {
    let mut fastest = None;
    for conn in conns.into_iter().filter(|c| c.video) {
        if !conn.parts {
            return None;
        }
        let kbps = lock(&conn.queue).link_kbps(now)?;
        fastest = fastest.max(Some(u64::from(kbps) * 1_000));
    }
    fastest
}

/// For the log: the share of tiles coded between tile counts `before` and
/// `now` ([`Shared::tile_counts`]) and, with a tolerance, of those skipped
/// within it. Empty if no frame went in tiles.
fn tiles_text(now: [u64; 3], before: [u64; 3], tolerance: Tolerance) -> String {
    let [tiles, coded, close] = [0, 1, 2].map(|i| now[i].wrapping_sub(before[i]));
    if tiles == 0 {
        return String::new();
    }
    let share = |n: u64| n as f64 * 100.0 / tiles as f64;
    let mut text = format!(", {:.0}% of tiles coded", share(coded));
    if tolerance != Tolerance::EXACT {
        text += &format!(" ({:.0}% skipped as flicker)", share(close));
    }
    text
}

/// Whether a receiver takes JPEG frames in parts: the one capability check.
fn takes_parts(hello: &Hello) -> bool {
    hello.codecs.contains(&Codec::JpegStrips)
}

/// Whether a receiver takes JPEG frames in tiles (it takes parts too),
/// unless `TELEPORT_TILES=0` turns tiles off here.
fn takes_tiles(hello: &Hello) -> bool {
    takes_parts(hello)
        && hello.codecs.contains(&Codec::JpegTiles)
        && std::env::var_os("TELEPORT_TILES").is_none_or(|v| v != "0")
}

/// Encodes frames in capture order and sends each as soon as it is done, or
/// each part as soon as it is done to receivers that take parts.
fn encode_worker(shared: &Shared, jobs: &Receiver<Job>) {
    let mut encoder = match media::jpeg::Encoder::new() {
        Ok(encoder) => encoder,
        Err(e) => {
            log::error!("JPEG encoder unavailable: {e}");
            return;
        }
    };
    let mut jpeg = Vec::new();
    let mut alpha = Vec::new();
    let ceiling = shared.config.quality;
    let mut governor = shared
        .config
        .adaptive_quality
        .then(|| Governor::new(ceiling));
    // Since when quality is below the ceiling, and the lowest it went.
    let mut lowered: Option<(u64, u8)> = None;
    let mut previous_timestamp: Option<u64> = None;
    // The last frame sent in tiles, which the next is compared with.
    let mut previous: Option<OwnedFrame> = None;
    let mut changed = TileMask::new();
    loop {
        let job = match jobs.recv_timeout(Duration::from_secs(1)) {
            Ok(job) => job,
            // No frame for a second (no receiver takes video, or OBS
            // stalled): the frame kept for tiles is not worth its memory.
            Err(RecvTimeoutError::Timeout) => {
                if let Some(old) = previous.take() {
                    shared.holding.store(false, Ordering::Relaxed);
                    shared.recycle(old);
                }
                // The next frame in tiles starts afresh.
                encoder.reset_tiles();
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // The capture thread can be several frames ahead. Publish a
        // change only after all parts of the preceding frame were queued.
        shared.set_video_info(job.video);
        if let Some(previous) = previous_timestamp.replace(job.timestamp_ns) {
            shared.frame_gap(job.timestamp_ns.wrapping_sub(previous));
        }
        let quality = match governor.as_mut() {
            Some(governor) => {
                let now = clock::now();
                let quality = governor.update(now, shared.network_load(now));
                match (&mut lowered, quality < ceiling) {
                    (None, true) => {
                        log::info!(
                            "{}: network busy, lowering JPEG quality to {quality} (from {ceiling})",
                            shared.context()
                        );
                        lowered = Some((now, quality));
                    }
                    (Some((_, lowest)), true) => *lowest = (*lowest).min(quality),
                    (Some((since, lowest)), false) => {
                        log::info!(
                            "{}: network clear, JPEG quality back to {ceiling} after {} (lowest {lowest})",
                            shared.context(),
                            duration(now.saturating_sub(*since))
                        );
                        lowered = None;
                    }
                    (None, false) => {}
                }
                quality
            }
            None => ceiling,
        };
        shared.quality.store(quality, Ordering::Relaxed);
        let started = std::time::Instant::now();
        // Whether this frame went in tiles, and whether every tile coded.
        let mut tiled: Option<bool> = None;
        let mut sent_parts_to_tiles = false;
        // A panic costs the frame, not the sender (docs/DESIGN.md D7).
        let encode = std::panic::AssertUnwindSafe(|| {
            job.frame.as_frame_ref().and_then(|frame| {
                let audience = shared.audience();
                // A format that can carry alpha travels whole, colour and
                // alpha together, even while opaque: switching paths frame
                // by frame could show frames out of order.
                let in_parts = (audience.tiles || audience.strips) && !frame.format().has_alpha();
                let grid = (in_parts && audience.tiles)
                    .then(|| media::jpeg::Encoder::tile_grid(&frame, TILE_WIDTH))
                    .flatten();
                let whole = audience.whole;
                jpeg.clear();
                encoder.set_link_rate(shared.parts_link_bps(clock::now()));
                let encoded = if let Some(grid) = grid {
                    let resend = shared.tiles_begin(grid.tiles());
                    tiled = Some(false);
                    let legacy = audience.strips || whole;
                    let previous_frame = previous.as_ref().and_then(OwnedFrame::as_frame_ref);
                    let result = encoder.encode_tiles(
                        &frame,
                        quality,
                        TILE_WIDTH,
                        previous_frame.as_ref(),
                        &shared.config.tile_tolerance,
                        Some(&resend),
                        &mut changed,
                        legacy.then_some(&mut jpeg),
                        &mut |t| {
                            shared.send_tile_part(job.timestamp_ns, t.index, t.last, t.tiles);
                            if let Some(data) = t.legacy {
                                let part = media::jpeg::Part {
                                    index: t.index,
                                    last: t.last,
                                    data,
                                };
                                shared.send_part(job.timestamp_ns, part, true);
                            }
                        },
                    );
                    if let Some(coded) = tiled.as_mut() {
                        *coded = result.is_ok();
                    }
                    result.map(|counts| {
                        let [tiles, coded, close] = &shared.tile_counts;
                        tiles.fetch_add(counts.tiles as u64, Ordering::Relaxed);
                        coded.fetch_add(counts.coded as u64, Ordering::Relaxed);
                        close.fetch_add(counts.close as u64, Ordering::Relaxed);
                    })
                } else if in_parts {
                    sent_parts_to_tiles = audience.tiles;
                    let mut send = |part: media::jpeg::Part<'_>| {
                        shared.send_part(job.timestamp_ns, part, false)
                    };
                    if whole {
                        encoder.encode_parts(&frame, quality, &mut jpeg, &mut send)
                    } else {
                        encoder.stream_parts(&frame, quality, &mut jpeg, &mut send)
                    }
                } else {
                    encoder.encode(&frame, quality, &mut jpeg)
                };
                if let Err(e) = encoded {
                    log::warn!("{}: JPEG encode failed: {e}", shared.context());
                    return None;
                }
                if in_parts && !whole {
                    return None;
                }
                // Opaque frames and formats without alpha send none.
                let has_alpha = match encoder.encode_alpha(&frame, quality, &mut alpha) {
                    Ok(has_alpha) => has_alpha,
                    Err(e) => {
                        log::warn!("{}: alpha encode failed: {e}", shared.context());
                        false
                    }
                };
                let mut bytes = Vec::new();
                let encoded = proto::encode_video(
                    &mut bytes,
                    job.timestamp_ns,
                    true,
                    false,
                    &jpeg,
                    if has_alpha { &alpha } else { &[] },
                );
                match encoded {
                    Ok(()) => Some((Arc::new(bytes), in_parts)),
                    Err(e) => {
                        log::warn!("{}: frame not sent: {e}", shared.context());
                        None
                    }
                }
            })
        });
        let whole = std::panic::catch_unwind(encode);
        let took = started.elapsed().as_micros() as u64;
        let average = shared.encode_us.load(Ordering::Relaxed);
        shared.encode_us.store(
            if average == 0 {
                took
            } else {
                (average * 15 + took) / 16
            },
            Ordering::Relaxed,
        );
        let whole = whole.unwrap_or_else(|_| {
            log::error!("{}: JPEG encoder panicked", shared.context());
            if let Ok(fresh) = media::jpeg::Encoder::new() {
                encoder = fresh;
            }
            jpeg = Vec::new();
            None
        });
        match tiled {
            Some(coded) => {
                shared.tiles_end(&changed, coded);
                // The next frame in tiles is compared with this one.
                match previous.replace(job.frame) {
                    Some(old) => shared.recycle(old),
                    None => shared.holding.store(true, Ordering::Relaxed),
                }
            }
            None => {
                if sent_parts_to_tiles {
                    shared.tiles_lost();
                }
                shared.recycle(job.frame);
                if let Some(old) = previous.take() {
                    shared.holding.store(false, Ordering::Relaxed);
                    shared.recycle(old);
                }
                // The next frame in tiles starts afresh.
                encoder.reset_tiles();
            }
        }
        if let Some((bytes, in_parts)) = whole {
            // Receivers that took this frame in parts have it already.
            let item = Item::video(job.timestamp_ns, true, bytes);
            shared.broadcast_to(item, |c| c.video && !(in_parts && c.parts));
        }
    }
}

/// Listening sockets, non-blocking, all on one port. Pinned to an address,
/// just that address. Otherwise IPv4 and IPv6 on every interface, so a
/// receiver on a bare cable reaches it over IPv6 link-local (fe80::), which
/// every OS assigns at once, while IPv4 link-local can take Windows a minute:
/// one dual-stack socket where the OS allows it, else one socket per family
/// (IPv6 only if it can be had).
fn listen(bind: Option<IpAddr>, port: u16) -> io::Result<Vec<TcpListener>> {
    let listeners = match bind {
        Some(ip) => vec![TcpListener::bind((ip, port))?],
        None => match dual_stack(port) {
            Ok(listener) => vec![listener],
            Err(e) => {
                log::debug!("no dual-stack listener ({e}); listening on IPv4 and IPv6 apart");
                let v4 = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))?;
                let port = v4.local_addr()?.port();
                let mut listeners = vec![v4];
                match v6_only(port) {
                    Ok(v6) => listeners.push(v6),
                    Err(e) => log::debug!("no IPv6 listener: {e}"),
                }
                listeners
            }
        },
    };
    for listener in &listeners {
        listener.set_nonblocking(true)?;
    }
    Ok(listeners)
}

/// One socket for IPv4 and IPv6 on `port`, or on a port no other socket
/// has if `port` is 0.
///
/// Binding `[::]:0` does not find such a port on macOS, which gives a
/// dual-stack socket a port after looking at IPv6 sockets only, and gives
/// ports out in order: the next one may be where another program listens
/// over IPv4. That program, bound to the more specific address, then gets
/// the receivers that come over IPv4 and the sender only those over IPv6.
/// So the port is first one the OS gives an IPv4 socket, which no socket
/// that takes IPv4 has, and the bind here fails if an IPv6 socket has it.
fn dual_stack(port: u16) -> io::Result<TcpListener> {
    if port != 0 {
        return v6_listener(port, false, true);
    }
    let mut in_use = None;
    for _ in 0..AUTO_PORT_TRIES {
        match v6_listener(unused_ipv4_port()?, false, false) {
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => in_use = Some(e),
            listener => return listener,
        }
    }
    Err(in_use.unwrap_or_else(|| io::ErrorKind::AddrInUse.into()))
}

/// A port no socket that takes IPv4 is bound to, at any address: the one
/// the OS gives an IPv4 socket that may not share its port. It is free
/// again on return, for the caller to bind.
fn unused_ipv4_port() -> io::Result<u16> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.bind(&SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0).into())?;
    let addr = socket.local_addr()?;
    addr.as_socket()
        .map(|addr| addr.port())
        .ok_or_else(|| io::Error::other("an IPv4 socket has no port"))
}

fn v6_only(port: u16) -> io::Result<TcpListener> {
    v6_listener(port, true, true)
}

/// `reuse` as std's `TcpListener::bind` does on Unix, so a restarted sender
/// gets its fixed port back while old connections linger in TIME_WAIT.
/// Without it the bind fails if any IPv6 socket has the port, even one at
/// another address such as `[::1]`: what a port picked for the sender needs.
fn v6_listener(port: u16, only_v6: bool, reuse: bool) -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(only_v6)?;
    if cfg!(unix) {
        socket.set_reuse_address(reuse)?;
    }
    socket.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
    socket.listen(128)?;
    Ok(socket.into())
}

fn accept_loop(shared: &Arc<Shared>, listeners: &[TcpListener]) {
    while !shared.stop.load(Ordering::Acquire) {
        expire_handshakes(shared);
        let mut accepted = false;
        for listener in listeners {
            match listener.accept() {
                Ok((stream, addr)) => {
                    accepted = true;
                    // An IPv4 peer on the dual-stack socket reads as
                    // ::ffff:a.b.c.d; everything downstream wants a.b.c.d.
                    let addr = SocketAddr::new(addr.ip().to_canonical(), addr.port());
                    accept(shared, stream, addr);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => log::warn!("{}: accept failed: {e}", shared.context()),
            }
        }
        if !accepted {
            crate::util::poll_accept(listeners, ACCEPT_POLL);
        }
    }
}

/// Starts serving one accepted connection on its own thread.
fn accept(shared: &Arc<Shared>, stream: TcpStream, addr: SocketAddr) {
    let key = shared.next_socket.fetch_add(1, Ordering::Relaxed);
    {
        let mut sockets = lock(&shared.sockets);
        let handshaking = sockets.values().filter(|(_, d)| d.is_some()).count();
        if handshaking >= MAX_HANDSHAKING {
            log::debug!("{}: {addr}: too many handshakes; closed", shared.context());
            return;
        }
        let Ok(clone) = stream.try_clone() else {
            return;
        };
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        sockets.insert(key, (clone, Some(Instant::now() + HANDSHAKE_DEADLINE)));
    }
    let thread_shared = shared.clone();
    let spawned = spawn("teleport-conn", move || {
        let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            serve(&thread_shared, stream, addr, key);
        }));
        let socket = lock(&thread_shared.sockets).remove(&key);
        // A panic costs this receiver its connection, which it then makes
        // again (docs/DESIGN.md D7); the shutdown ends its writer.
        if served.is_err() {
            log::error!(
                "{}: {addr}: the connection stopped after a panic",
                thread_shared.context()
            );
            if let Some((socket, _)) = socket {
                hang_up(&socket);
            }
        }
    });
    match spawned {
        Ok(handle) => {
            let mut threads = lock(&shared.conn_threads);
            threads.retain(|t| !t.is_finished());
            threads.push(handle);
        }
        Err(e) => log::warn!("{}: cannot serve {addr}: {e}", shared.context()),
    }
}

/// Handshake, then read until the receiver leaves. Writing happens on the
/// connection's own writer thread.
/// Shuts down sockets whose handshake outlived [`HANDSHAKE_DEADLINE`]; their
/// `serve` then fails its next read and returns.
fn expire_handshakes(shared: &Shared) {
    let now = Instant::now();
    for (socket, deadline) in lock(&shared.sockets).values() {
        if deadline.is_some_and(|d| d <= now) {
            hang_up(socket);
        }
    }
}

fn serve(shared: &Arc<Shared>, stream: TcpStream, addr: SocketAddr, key: u64) {
    let context = shared.context();
    if let Err(e) = configure(&stream) {
        log::warn!("{context}: {addr}: {e}");
        return;
    }
    let mut socket = stream;
    let hello = match proto::read_hello(&mut socket) {
        Ok(Some(hello)) => hello,
        Ok(None) => return,
        Err(e) => {
            log::warn!("{context}: {addr}: handshake failed: {e}");
            return;
        }
    };
    if hello.protocol != PROTOCOL_VERSION {
        log::warn!(
            "{context}: {addr} speaks protocol {} (we speak {PROTOCOL_VERSION})",
            hello.protocol
        );
        let _ = proto::write_message(&mut socket, &bye(ByeReason::ProtocolMismatch));
        return;
    }
    if !hello.codecs.contains(&shared.config.codec) {
        log::warn!(
            "{context}: {addr} ('{}') cannot decode {:?}",
            hello.name,
            shared.config.codec
        );
        let _ = proto::write_message(&mut socket, &bye(ByeReason::NoCommonCodec));
        return;
    }
    let ours = Hello {
        protocol: PROTOCOL_VERSION,
        plugin_version: env!("CARGO_PKG_VERSION").to_owned(),
        id: shared.config.id.clone(),
        name: shared.config.name.clone(),
        codecs: [shared.config.codec, Codec::Subscribe, Codec::Reports]
            .into_iter()
            .chain((!shared.config.has_video).then_some(Codec::NoVideo))
            .collect(),
        auth: auth(&shared.config),
    };
    if let Err(e) = proto::write_message(&mut socket, &Message::Hello(ours.clone())) {
        log::warn!("{context}: {addr}: {e}");
        return;
    }
    let read = match ReadHandle::new(&socket, HANDSHAKE_TIMEOUT) {
        Ok(read) => read,
        Err(e) => {
            log::warn!("{context}: {addr}: {e}");
            return;
        }
    };
    let (mut reader, writer) = match secure(shared, &mut socket, read.clone(), &hello, ours) {
        Ok(halves) => halves,
        Err(e) => {
            log::warn!("{context}: {addr} ('{}'): {e}", hello.name);
            return;
        }
    };
    // The receiver's first message after the handshake is a Ping, or a
    // Subscribe and then a Ping. In Paired mode only the peer that ran this
    // handshake can encrypt them, so a replayed handshake never gets this
    // far (Noise does not stop replays of the first handshake message).
    let mut subscribe = Subscribe {
        video: true,
        tracks: shared.config.audio_tracks,
    };
    let mut subscribed = false;
    let first_ping = loop {
        match proto::read_message(&mut reader) {
            Ok(Some(Message::Ping(ping))) => break (ping.t1, clock::now()),
            Ok(Some(Message::Subscribe(wanted))) if !subscribed => {
                subscribe = wanted;
                subscribed = true;
            }
            Ok(_) => {
                log::warn!("{context}: {addr} did not send a Ping after the handshake");
                return;
            }
            Err(e) => {
                log::warn!("{context}: {addr}: handshake failed: {e}");
                return;
            }
        }
    };
    // The handshake is over. From here the receiver pings every 500 ms, so
    // one not heard from for SILENCE_TIMEOUT has hung, or its path carries
    // nothing: the read below gives up and the connection ends.
    if let Err(e) = read.set_timeout(SILENCE_TIMEOUT) {
        log::warn!("{context}: {addr}: {e}");
        return;
    }
    if let Some((_, deadline)) = lock(&shared.sockets).get_mut(&key) {
        *deadline = None;
    }

    let mut conn = Conn::new(
        addr,
        hello.name.clone(),
        socket.try_clone().ok(),
        (takes_parts(&hello), takes_tiles(&hello)),
        hello.codecs.contains(&Codec::AudioTiming),
        hello.codecs.contains(&Codec::AudioSilence),
        subscribe,
    );
    conn.version = Version::parse(&hello.plugin_version);
    let conn = Arc::new(conn);
    conn.answer_ping(first_ping.0, first_ping.1);
    let writer_thread = {
        let (conn, shared) = (conn.clone(), shared.clone());
        match spawn("teleport-write", move || conn.write_loop(writer, &shared)) {
            Ok(handle) => handle,
            Err(e) => {
                log::warn!("{context}: {addr}: {e}");
                return;
            }
        }
    };

    // Register under the stream lock so the receiver gets the current
    // StreamInfo before any later update or media.
    {
        let stream_info = lock(&shared.stream);
        if let Some(info) = stream_info.as_ref() {
            let mut bytes = Vec::new();
            if proto::encode(&Message::StreamInfo(info.clone()), &mut bytes).is_ok() {
                conn.push(Item::control(Arc::new(bytes)), context);
            }
        }
        if conn.audio_timing {
            let timing = shared.audio_timing();
            if timing.hold_us > 0 || timing.buffering_us > 0 {
                let mut bytes = Vec::new();
                if proto::encode(&Message::AudioTiming(timing), &mut bytes).is_ok() {
                    conn.push(Item::control(Arc::new(bytes)), context);
                }
            }
        }
        shared.send_gop(&conn);
        let mut conns = write_lock(&shared.conns);
        if shared.stop.load(Ordering::Acquire) {
            drop(conns);
            conn.close();
            let _ = writer_thread.join();
            return;
        }
        conns.push(conn.clone());
        shared.refresh_audience(&conns);
    }
    shared.receivers_changed();
    log::info!(
        "{context}: receiver '{}'{} connected from {addr}{}",
        hello.name,
        crate::version::suffix(conn.version),
        if subscribed {
            conn.wanted()
        } else {
            String::new()
        }
    );

    // Read until Bye, EOF or error, answering clock pings.
    loop {
        let message = proto::read_message(&mut reader);
        // Only a message is word from the receiver. The read returns when
        // the connection ends too, and over a path that carries nothing
        // it is this read's timeout or this sender's write timeout that
        // ends it, whichever comes first.
        let now = clock::now();
        if matches!(message, Ok(Some(_))) {
            conn.heard_ns.store(now, Ordering::Relaxed);
        }
        match message {
            Ok(Some(Message::Bye(_)) | None) => break,
            Ok(Some(Message::Ping(ping))) => conn.answer_ping(ping.t1, now),
            Ok(Some(Message::ReceiverReport(report))) => {
                conn.reported(
                    report,
                    shared.frame_interval_ns(),
                    now,
                    shared.config.adaptive_quality,
                );
            }
            Ok(Some(Message::KeyframeRequest)) => {
                let _stream = lock(&shared.stream);
                shared.send_gop(&conn);
            }
            Ok(Some(Message::TileResync)) if conn.tiles => {
                let mut stale = lock(&conn.stale);
                stale.mask = None;
                stale.resyncs += 1;
            }
            Ok(Some(_)) => continue,
            Err(proto::ReadError::Io(e)) if timed_out(&e) => {
                log::info!(
                    "{context}: nothing from {addr} for {} s, ending its connection",
                    SILENCE_TIMEOUT.as_secs()
                );
                break;
            }
            Err(_) => break,
        }
    }

    {
        let mut conns = write_lock(&shared.conns);
        conns.retain(|c| !Arc::ptr_eq(c, &conn));
        shared.refresh_audience(&conns);
    }
    shared.receivers_changed();
    conn.close();
    let _ = writer_thread.join();
    log::info!(
        "{context}: receiver '{}' at {addr} disconnected {}",
        hello.name,
        conn.summary()
    );
}

fn auth(config: &SenderConfig) -> Auth {
    if config.pairing.is_some() {
        Auth::Paired
    } else {
        Auth::Open
    }
}

type Halves = (Box<dyn Read + Send>, Box<dyn Write + Send>);

/// The read and write halves of a connection after the Hello exchange: in
/// Paired mode through the Noise handshake, keyed by the pairing code with
/// both Hellos as prologue (docs/DESIGN.md §10). The read half reads
/// through `read`.
fn secure(
    shared: &Shared,
    socket: &mut TcpStream,
    read: ReadHandle,
    theirs: &Hello,
    ours: Hello,
) -> Result<Halves, String> {
    let clone = |socket: &TcpStream| socket.try_clone().map_err(|e| e.to_string());
    let Some(code) = &shared.config.pairing else {
        return Ok((Box::new(read), Box::new(clone(socket)?)));
    };
    let prologue = crate::util::prologue(theirs, &ours);
    let session = Session::respond(socket, code, &prologue).map_err(|e| e.to_string())?;
    Ok((
        Box::new(session.reader(read)),
        Box::new(session.writer(clone(socket)?)),
    ))
}

fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    crate::util::keepalive(stream)
}

fn bye(reason: ByeReason) -> Message {
    Message::Bye(Bye { reason })
}

/// One cached packet in a [`Gop`]: shares the live encoded buffer until a late
/// joiner or keyframe retry needs the `catch_up`-flagged wire bytes.
struct GopPacket {
    item: Item,
    replay: Option<Arc<Vec<u8>>>,
}

/// Packets since the last keyframe, keyframe first.
#[derive(Default)]
struct Gop {
    packets: Vec<GopPacket>,
    bytes: usize,
}

impl Gop {
    fn clear(&mut self) {
        self.packets.clear();
        self.bytes = 0;
    }
}

#[derive(Clone)]
struct Item {
    timestamp_ns: u64,
    kind: Kind,
    /// Video that decodes on its own (every JPEG frame).
    keyframe: bool,
    /// Cached video for a joining receiver: older than live media by up to a
    /// group of pictures, so it does not count as queued media.
    catch_up: bool,
    /// A part of a frame: its index and whether it is the last.
    part: Option<(u16, bool)>,
    bytes: Arc<Vec<u8>>,
}

/// One connected receiver, as the Tools dialog shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct ReceiverInfo {
    pub addr: SocketAddr,
    pub name: String,
    /// The plugin version it runs, if its Hello says.
    pub version: Option<Version>,
    /// Media queued for it, in milliseconds: the longer of its video and
    /// its audio, each by its own timestamps.
    pub queued_ms: u32,
    /// Video frames dropped because it fell behind.
    pub dropped_frames: u64,
    /// Whether it takes video.
    pub video: bool,
    /// Audio tracks it takes: bit n is OBS mix n + 1.
    pub tracks: u8,
    /// Its latest report, if it sends them.
    pub report: Option<ReceiverReport>,
}

impl ReceiverInfo {
    /// The link to it as its reports estimate it, like "link ~2.3 Gbit/s",
    /// or `None` before an estimate.
    pub fn link_text(&self) -> Option<String> {
        self.report.and_then(|r| link_text(r.capacity_kbps))
    }
}

/// "link ~2.3 Gbit/s" or "link ~640 Mbit/s"; `None` for 0 (unknown).
fn link_text(kbps: u32) -> Option<String> {
    match kbps {
        0 => None,
        1_000_000.. => Some(format!("link ~{:.1} Gbit/s", f64::from(kbps) / 1e6)),
        _ => Some(format!("link ~{:.0} Mbit/s", f64::from(kbps) / 1e3)),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Control,
    Video,
    Audio,
    /// How sound is timed. It says nothing of the video queued before it, so
    /// it goes where sound goes.
    AudioTiming,
}

impl Item {
    fn control(bytes: Arc<Vec<u8>>) -> Item {
        Item {
            timestamp_ns: 0,
            kind: Kind::Control,
            keyframe: false,
            catch_up: false,
            part: None,
            bytes,
        }
    }
    fn audio_timing(bytes: Arc<Vec<u8>>) -> Item {
        Item {
            kind: Kind::AudioTiming,
            ..Item::control(bytes)
        }
    }
    fn video(timestamp_ns: u64, keyframe: bool, bytes: Arc<Vec<u8>>) -> Item {
        Item {
            timestamp_ns,
            kind: Kind::Video,
            keyframe,
            catch_up: false,
            part: None,
            bytes,
        }
    }
    fn part(timestamp_ns: u64, index: u16, last: bool, bytes: Arc<Vec<u8>>) -> Item {
        Item {
            part: Some((index, last)),
            ..Item::video(timestamp_ns, true, bytes)
        }
    }
    /// A part after the first of a frame: it rides on its first part.
    fn continues(&self) -> bool {
        self.part.is_some_and(|(index, _)| index > 0)
    }
    /// Goes ahead of queued video.
    fn sound(&self) -> bool {
        matches!(self.kind, Kind::Audio | Kind::AudioTiming)
    }
    fn audio(timestamp_ns: u64, bytes: Arc<Vec<u8>>) -> Item {
        Item {
            timestamp_ns,
            kind: Kind::Audio,
            keyframe: false,
            catch_up: false,
            part: None,
            bytes,
        }
    }
}

/// One receiver's outgoing queue.
struct Conn {
    addr: SocketAddr,
    name: String,
    version: Option<Version>,
    /// Takes JPEG frames in parts.
    parts: bool,
    /// Takes JPEG frames in tiles.
    tiles: bool,
    /// What its reference may lack.
    stale: Mutex<Stale>,
    /// Its `stale.resyncs` when the frame being coded began.
    frame_resyncs: AtomicU64,
    /// Whether it took the frame in tiles being coded.
    took: AtomicBool,
    /// Takes sender `AudioTiming` telemetry messages.
    audio_timing: bool,
    /// Takes silent audio headers without zero PCM bytes.
    audio_silence: bool,
    /// Takes video, and these audio tracks (bit n is mix n + 1).
    video: bool,
    tracks: u8,
    queue: Mutex<Queue>,
    /// Pings to answer, oldest first: (t1, t2). Answered ahead of media, with
    /// t3 stamped at write time.
    pongs: Mutex<VecDeque<(u64, u64)>>,
    dropped: AtomicU64,
    ready: Condvar,
    closed: AtomicBool,
    socket: Option<TcpStream>,
    lagging: Episode,
    /// Set when video was dropped: later video that is not a keyframe cannot
    /// decode, so it is dropped too until the next keyframe.
    awaiting_keyframe: AtomicBool,
    /// Last time this receiver was sent the cached group of pictures.
    last_gop: Mutex<Option<Instant>>,
    /// When the last message from it arrived.
    heard_ns: AtomicU64,
    /// When it connected, and what was written to it since, for the log.
    connected_at: u64,
    sent_frames: AtomicU64,
    sent_bytes: AtomicU64,
    /// The OS's TCP counters for its socket as of the last minute line.
    tcp: Mutex<TcpLog>,
}

#[derive(Default)]
struct Queue {
    items: VecDeque<Item>,
    /// The latest receiver report, also available at fixed quality.
    report: Option<ReceiverReport>,
    report_at: u64,
    /// Adaptive JPEG samples these under the same lock as the span.
    feedback: governor::Feedback,
    backlog: governor::Backlog,
    /// Queued parts after the first of their frame, which do not count
    /// toward [`MAX_QUEUED_MESSAGES`].
    continuations: usize,
    /// The writer has video to send but is leaving space for sound.
    pacing: bool,
    /// The frame whose parts are being queued, by timestamp: its first part
    /// was kept, so every later one is too.
    taking: Option<u64>,
}

impl Queue {
    fn link_kbps(&self, now: u64) -> Option<u32> {
        let kbps = self.report?.capacity_kbps;
        (kbps > 0 && now.saturating_sub(self.report_at) < LINK_RATE_FRESH_NS).then_some(kbps)
    }

    /// Capture time between the oldest and the newest queued item of a
    /// kind. Each kind by its own timestamps: audio's may run ahead of or
    /// behind video's (a source whose clock restarted).
    fn span_ns(&self, kind: Kind) -> u64 {
        let mut items = self.items.iter().filter(|i| i.kind == kind && !i.catch_up);
        let first = items.next().map(|i| i.timestamp_ns);
        let last = items.next_back().map(|i| i.timestamp_ns);
        match (first, last) {
            (Some(first), Some(last)) => last.saturating_sub(first),
            _ => 0,
        }
    }

    /// Keep control messages and earlier audio in order. Even when the
    /// writer falls behind and stops pacing, sound can pass the remaining
    /// strips of a frame already under way.
    fn audio_slot(&self) -> usize {
        self.items
            .iter()
            .rposition(|i| i.kind != Kind::Video)
            .map_or(0, |i| i + 1)
    }

    /// Take at least one item if present, plus whatever else fits in one
    /// write. Sound can go now even if a strip still needs to wait. Leave
    /// those strips in the queue for the next pacing decision.
    fn take_batch(&mut self, batch: &mut Vec<Item>) {
        const MAX_BATCH_BYTES: usize = 65_519; // Fits one Noise transport chunk.
        debug_assert!(batch.is_empty());
        let Some(first) = self.items.front() else {
            return;
        };
        let sound = first.sound();
        let mut total = 0;
        while batch.len() < MAX_BATCH_ITEMS
            && let Some(next) = self.items.front()
        {
            if !batch.is_empty()
                && ((sound && next.continues()) || total + next.bytes.len() > MAX_BATCH_BYTES)
            {
                break;
            }
            let item = self.items.pop_front().expect("checked front");
            if item.continues() {
                self.continuations -= 1;
            }
            total += item.bytes.len();
            batch.push(item);
        }
    }
}

impl Conn {
    fn new(
        addr: SocketAddr,
        name: String,
        socket: Option<TcpStream>,
        (parts, tiles): (bool, bool),
        audio_timing: bool,
        audio_silence: bool,
        subscribe: Subscribe,
    ) -> Conn {
        Conn {
            addr,
            name,
            version: None,
            parts,
            tiles,
            stale: Mutex::new(Stale::default()),
            frame_resyncs: AtomicU64::new(0),
            took: AtomicBool::new(false),
            audio_timing,
            audio_silence,
            video: subscribe.video,
            tracks: subscribe.tracks,
            queue: Mutex::new(Queue::default()),
            pongs: Mutex::new(VecDeque::new()),
            dropped: AtomicU64::new(0),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
            socket,
            lagging: Episode::new(
                "receiver lagging, dropping video (if this repeats, the network or the receiving PC is too slow for this stream: lower JPEG Quality or bitrate, use 2.5 GbE for JPEG at 1440p and up, or use HEVC)",
            ),
            awaiting_keyframe: AtomicBool::new(false),
            last_gop: Mutex::new(None),
            heard_ns: AtomicU64::new(clock::now()),
            connected_at: clock::now(),
            sent_frames: AtomicU64::new(0),
            sent_bytes: AtomicU64::new(0),
            tcp: Mutex::new(TcpLog::default()),
        }
    }

    fn wants(&self, track: u8) -> bool {
        self.tracks & (1 << track) != 0
    }

    /// What it subscribed to, for the connect log line.
    fn wanted(&self) -> String {
        let tracks: Vec<String> = (0..proto::MAX_AUDIO_TRACKS)
            .filter(|&t| self.wants(t))
            .map(|t| (t + 1).to_string())
            .collect();
        let audio = match tracks.len() {
            0 => "no audio".to_owned(),
            1 => format!("track {}", tracks[0]),
            _ => format!("tracks {}", tracks.join(", ")),
        };
        if self.video {
            format!(" (video, {audio})")
        } else {
            format!(" (audio only, {audio})")
        }
    }

    /// One line for the log when the receiver disconnects.
    fn summary(&self) -> String {
        let tcp = lock(&self.tcp)
            .total(self.tcp_reading())
            .and_then(|t| t.sender_text())
            .map_or(String::new(), |tcp| format!(", {tcp}"));
        format!(
            "after {}: {} frames, {:.1} GB sent, {} dropped{tcp}",
            duration(clock::now().saturating_sub(self.connected_at)),
            self.sent_frames.load(Ordering::Relaxed),
            self.sent_bytes.load(Ordering::Relaxed) as f64 / 1e9,
            self.dropped.load(Ordering::Relaxed),
        )
    }

    /// The OS's TCP counters for this receiver's socket, if it says.
    fn tcp_reading(&self) -> Option<tcpinfo::TcpInfo> {
        self.socket.as_ref().and_then(tcpinfo::read)
    }

    /// Queues an item. Video is dropped while the queue spans more than
    /// [`MAX_QUEUED`] of video; audio and control are always kept up to a
    /// hard message cap. A frame in parts is kept or dropped whole, at its
    /// first part, so a receiver never gets half a frame. Audio goes ahead
    /// of queued video ([`Queue::audio_slot`]); everything else in order.
    /// Returns whether the item was queued.
    fn push(&self, item: Item, context: &str) -> bool {
        let mut queue = lock(&self.queue);
        if item.continues() {
            if queue.taking == Some(item.timestamp_ns) {
                if item.part.is_some_and(|(_, last)| last) {
                    queue.taking = None;
                }
                queue.continuations += 1;
                queue.items.push_back(item);
                if !queue.pacing {
                    self.ready.notify_one();
                }
                return true;
            }
            return false;
        }
        if item.kind == Kind::Video {
            // A new frame: the one before it, if unfinished, is over.
            queue.taking = None;
        }
        // How far a frame is from the oldest frame queued, by video's own
        // timestamps: audio's may run ahead of or behind them (a source
        // whose clock restarted). Against a queued audio packet, a frame
        // stamped before it would span nothing however much video waits,
        // and one stamped well after it too much with none waiting.
        let span = if item.kind == Kind::Video {
            let mut queued = queue.items.iter();
            queued
                .find(|i| i.kind == Kind::Video && !i.catch_up)
                .map_or(0, |oldest| {
                    item.timestamp_ns.saturating_sub(oldest.timestamp_ns)
                })
        } else {
            0
        };
        let lagging = queue.items.len() - queue.continuations >= MAX_QUEUED_MESSAGES
            || span > MAX_QUEUED.as_nanos() as u64;
        if lagging && matches!(item.kind, Kind::Video | Kind::Audio) {
            if item.kind == Kind::Video {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.awaiting_keyframe.store(true, Ordering::Relaxed);
            }
            self.lagging.hit(format_args!("{context} → {}", self.addr));
            return false;
        }
        if item.kind == Kind::Video && self.awaiting_keyframe.load(Ordering::Relaxed) {
            if !item.keyframe {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            self.awaiting_keyframe.store(false, Ordering::Relaxed);
        }
        if item.kind == Kind::Video {
            self.lagging
                .clear(format_args!("{context} → {}", self.addr));
        }
        if item.part == Some((0, false)) {
            queue.taking = Some(item.timestamp_ns);
        }
        if item.sound() {
            let at = queue.audio_slot();
            queue.items.insert(at, item);
        } else {
            queue.items.push_back(item);
        }
        self.ready.notify_one();
        true
    }

    /// Keeps a report and notes what it says for the quality governor.
    fn reported(&self, report: ReceiverReport, frame_interval_ns: u64, now: u64, adaptive: bool) {
        let mut queue = lock(&self.queue);
        queue.report = Some(report);
        queue.report_at = now;
        if adaptive && self.video {
            // Only receivers of strips can estimate link capacity.
            let sent = self.parts.then(|| self.sent_bytes.load(Ordering::Relaxed));
            queue.feedback.record(now, &report, frame_interval_ns, sent);
        }
    }

    /// The worse of recent receiver reports and our own queue.
    fn load(&self, now: u64, frame_interval_ns: u64) -> Load {
        let mut queue = lock(&self.queue);
        let span = queue.span_ns(Kind::Video);
        let local = queue.backlog.load(
            now,
            self.heard_ns.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
            span,
            frame_interval_ns,
        );
        local.max(queue.feedback.load(now))
    }

    /// Milliseconds of media queued (the longer of audio and video)
    /// and the latest report. Release the queue before formatting either.
    fn queue_stats(&self) -> (u32, Option<ReceiverReport>) {
        let queue = lock(&self.queue);
        let ns = queue.span_ns(Kind::Video).max(queue.span_ns(Kind::Audio));
        ((ns / 1_000_000) as u32, queue.report)
    }

    fn answer_ping(&self, t1: u64, t2: u64) {
        {
            let mut pongs = lock(&self.pongs);
            // A receiver pings every 500 ms; one that pings faster than it
            // reads gets its newest answers, not this OBS's memory.
            if pongs.len() >= MAX_PONGS {
                pongs.pop_front();
            }
            pongs.push_back((t1, t2));
        }
        // Take the queue lock so the writer cannot miss the wake-up.
        let _queue = lock(&self.queue);
        self.ready.notify_one();
    }

    fn info(&self) -> ReceiverInfo {
        let (queued_ms, report) = self.queue_stats();
        ReceiverInfo {
            addr: self.addr,
            name: self.name.clone(),
            version: self.version,
            queued_ms,
            dropped_frames: self.dropped.load(Ordering::Relaxed),
            video: self.video,
            tracks: self.tracks,
            report,
        }
    }

    fn write_loop(&self, mut stream: Box<dyn Write + Send>, shared: &Shared) {
        let context = shared.context();
        let mut last_stats = clock::now();
        // The minute log: when it last ran, the totals then, and the
        // largest queue reported since.
        let mut last_log = last_stats;
        let mut logged = (0, 0, 0);
        let mut logged_tiles = shared.tile_counts();
        let mut peak_queue_ms = 0;
        // JPEG quality sampled each stats interval: lowest, sum, samples.
        let mut quality = (u8::MAX, 0u64, 0u64);
        // Reusable batch for draining already-queued items without adding wait.
        let mut batch: Vec<Item> = Vec::with_capacity(MAX_BATCH_ITEMS);
        let with_sound = self.parts && self.tracks & shared.config.audio_tracks != 0;
        let mut pacer = pacing::Pacer::default();
        loop {
            // Pongs first: t3 is stamped now, so queued media cannot skew it.
            while let Some((t1, t2)) = lock(&self.pongs).pop_front() {
                let pong = Message::Pong(Pong {
                    t1,
                    t2,
                    t3: clock::now(),
                });
                if let Err(e) = proto::write_message(&mut stream, &pong) {
                    log::info!("{context}: write to {} failed: {e}", self.addr);
                    self.close();
                    return;
                }
            }
            if clock::now().saturating_sub(last_stats) >= STATS_INTERVAL_NS {
                last_stats = clock::now();
                let (queued_ms, report) = self.queue_stats();
                peak_queue_ms = peak_queue_ms.max(queued_ms);
                let q = shared.quality.load(Ordering::Relaxed);
                quality = (quality.0.min(q), quality.1 + u64::from(q), quality.2 + 1);
                if last_stats.saturating_sub(last_log) >= STATS_LOG_INTERVAL_NS {
                    let totals = (
                        self.sent_frames.load(Ordering::Relaxed),
                        self.sent_bytes.load(Ordering::Relaxed),
                        self.dropped.load(Ordering::Relaxed),
                    );
                    let seconds = last_stats.saturating_sub(last_log) as f64 / 1e9;
                    let mut link = report
                        .and_then(|r| link_text(r.capacity_kbps))
                        .map_or(String::new(), |link| format!(", {link}"));
                    if shared.config.adaptive_quality && self.video && quality.2 > 0 {
                        link += &format!(
                            ", JPEG quality {:.0} (lowest {})",
                            quality.1 as f64 / quality.2 as f64,
                            quality.0
                        );
                    }
                    quality = (u8::MAX, 0, 0);
                    let tiles = shared.tile_counts();
                    if self.video && self.tiles {
                        link += &tiles_text(tiles, logged_tiles, shared.config.tile_tolerance);
                    }
                    logged_tiles = tiles;
                    if let Some(tcp) = lock(&self.tcp)
                        .minute(self.tcp_reading())
                        .and_then(|t| t.sender_text())
                    {
                        link += &format!(", {tcp}");
                    }
                    log::info!(
                        "{context}: to '{}': {:.0} fps, {:.0} Mbit/s, encode {:.1} ms, queue peak {peak_queue_ms} ms, {} dropped ({} total){link}",
                        self.name,
                        (totals.0 - logged.0) as f64 / seconds,
                        (totals.1 - logged.1) as f64 * 8.0 / 1e6 / seconds,
                        shared.encode_us.load(Ordering::Relaxed) as f64 / 1e3,
                        totals.2 - logged.2,
                        totals.2,
                    );
                    (last_log, logged, peak_queue_ms) = (last_stats, totals, 0);
                }
                let stats = Message::SenderStats(SenderStats {
                    queued_ms,
                    dropped_frames: self.dropped.load(Ordering::Relaxed),
                    encode_us: shared.encode_us.load(Ordering::Relaxed) as u32,
                });
                if let Err(e) = proto::write_message(&mut stream, &stats) {
                    log::info!("{context}: write to {} failed: {e}", self.addr);
                    self.close();
                    return;
                }
                if self.audio_timing {
                    let timing = Message::AudioTiming(shared.audio_timing());
                    if let Err(e) = proto::write_message(&mut stream, &timing) {
                        log::info!("{context}: write to {} failed: {e}", self.addr);
                        self.close();
                        return;
                    }
                }
            }
            batch.clear();
            {
                let mut queue = lock(&self.queue);
                loop {
                    if self.closed.load(Ordering::Acquire) {
                        return;
                    }
                    if !lock(&self.pongs).is_empty() {
                        break;
                    }
                    if with_sound && let Some(wait) = pacer.delay(clock::now(), &queue) {
                        // The timeout releases the queue lock. Audio, pings,
                        // close and the next frame can all wake us sooner.
                        queue.pacing = true;
                        let start = clock::now();
                        queue = self
                            .ready
                            .wait_timeout(queue, wait)
                            .unwrap_or_else(|p| p.into_inner())
                            .0;
                        queue.pacing = false;
                        pacer.woke(clock::now().saturating_sub(start), wait);
                        continue;
                    }
                    queue.take_batch(&mut batch);
                    if !batch.is_empty() {
                        if with_sound {
                            pacer.sending(clock::now(), &batch, &queue);
                        }
                        break;
                    }
                    queue = self
                        .ready
                        .wait_timeout(queue, Duration::from_millis(200))
                        .map(|(q, _)| q)
                        .unwrap_or_else(|p| p.into_inner().0);
                    if clock::now().saturating_sub(last_stats) >= STATS_INTERVAL_NS {
                        break;
                    }
                }
            }
            if batch.is_empty() {
                continue;
            }
            let write_result = if batch.len() == 1 {
                stream.write_all(&batch[0].bytes)
            } else {
                write_all_vectored(&mut *stream, &batch)
            };
            if let Err(e) = write_result {
                log::info!("{context}: write to {} failed: {e}", self.addr);
                self.close();
                return;
            }
            let mut bytes_sent = 0u64;
            let mut frames_sent = 0u64;
            for item in batch.drain(..) {
                bytes_sent += item.bytes.len() as u64;
                if item.kind == Kind::Video && !item.continues() {
                    frames_sent += 1;
                }
                // The last connection to write a part returns its buffer.
                if item.part.is_some()
                    && let Some(bytes) = Arc::into_inner(item.bytes)
                {
                    shared.part_buffers.put(bytes);
                }
            }
            self.sent_bytes.fetch_add(bytes_sent, Ordering::Relaxed);
            if frames_sent > 0 {
                self.sent_frames.fetch_add(frames_sent, Ordering::Relaxed);
            }
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(socket) = &self.socket {
            hang_up(socket);
        }
        self.ready.notify_all();
    }
}

const MAX_BATCH_ITEMS: usize = 16;

/// Writes every item in `batch` using `write_vectored` (zero-copy on plain TCP
/// sockets, single-chunk packing on `SecureWriter`), handling partial writes.
fn write_all_vectored(stream: &mut dyn Write, batch: &[Item]) -> io::Result<()> {
    let mut slices = [IoSlice::new(&[]); MAX_BATCH_ITEMS];
    for (slot, item) in slices.iter_mut().zip(batch) {
        *slot = IoSlice::new(&item.bytes);
    }
    let mut bufs: &mut [IoSlice<'_>] = &mut slices[..batch.len()];
    while !bufs.is_empty() {
        match stream.write_vectored(bufs) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write batch to transport",
                ));
            }
            Ok(n) => IoSlice::advance_slices(&mut bufs, n),
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Whether every sample in the first `samples` of each plane is bit-exact
/// `+0.0`, so reconstructing zero-filled bytes on the receiver is bit-exact.
fn is_silent_audio(planes: &[&[f32]], samples: usize) -> bool {
    planes
        .iter()
        .all(|plane| plane.len() >= samples && plane[..samples].iter().all(|s| s.to_bits() == 0))
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name.to_owned()).spawn(f)
}

fn pack_audio_timing(t: AudioTiming) -> u64 {
    (u64::from(t.buffering_us) << 32) | u64::from(t.hold_us)
}

fn unpack_audio_timing(packed: u64) -> AudioTiming {
    AudioTiming {
        hold_us: packed as u32,
        buffering_us: (packed >> 32) as u32,
    }
}

/// Tracks persistent sender-side audio hold (`now - timestamp`) and extra OBS
/// audio buffering (`now - (timestamp + duration)`) over a short wall-clock
/// window.
///
/// Taking the minimum across a 100 ms wall-clock window rejects single stalls,
/// burst flushes, and periodic stalls (which always include clean packets
/// between stalls), while detecting a genuine OBS audio-buffering ratchet
/// within ~100 ms so receivers can adapt before missing deadlines.
#[derive(Default)]
struct AudioLagTracker {
    /// Coalesced buckets of `(now_ns, min_hold_ns, min_buffering_ns)`.
    buckets: VecDeque<(u64, u64, u64)>,
    published: AudioTiming,
    warned_ms: u32,
}

impl AudioLagTracker {
    const WINDOW_NS: u64 = 150_000_000;
    const MIN_SPAN_NS: u64 = 75_000_000;
    const MIN_BUCKETS: usize = 3;
    const GAP_RESET_NS: u64 = 500_000_000;
    const BUCKET_NS: u64 = 5_000_000;
    /// Ignore timestamps over 1.5 s behind wall-clock (e.g. a timestamp jump
    /// or non-live test source); OBS caps `MAX_AUDIO_BUFFERING` at 960 ms.
    const MAX_PLAUSIBLE_LAG_NS: u64 = 1_500_000_000;
    const CHANGE_THRESHOLD_US: u32 = 5_000;
    const WARN_THRESHOLD_MS: u32 = 20;

    fn record(
        &mut self,
        now: u64,
        timestamp_ns: u64,
        frames: u32,
        sample_rate: u32,
    ) -> Option<AudioTiming> {
        if sample_rate == 0 || frames == 0 || now < timestamp_ns {
            return None;
        }
        let hold_ns = now - timestamp_ns;
        if hold_ns > Self::MAX_PLAUSIBLE_LAG_NS {
            return None;
        }
        let duration_ns = u64::from(frames) * 1_000_000_000 / u64::from(sample_rate);
        let buffering_ns = hold_ns.saturating_sub(duration_ns);

        if let Some(&(last_now, ..)) = self.buckets.back()
            && (now < last_now || now - last_now > Self::GAP_RESET_NS)
        {
            self.buckets.clear();
        }
        match self.buckets.back_mut() {
            Some(last) if now - last.0 < Self::BUCKET_NS => {
                last.1 = last.1.min(hold_ns);
                last.2 = last.2.min(buffering_ns);
            }
            _ => self.buckets.push_back((now, hold_ns, buffering_ns)),
        }
        while self.buckets.len() > Self::MIN_BUCKETS
            && self
                .buckets
                .front()
                .is_some_and(|&(first, ..)| now.saturating_sub(first) > Self::WINDOW_NS)
        {
            self.buckets.pop_front();
        }
        let oldest = self.buckets.front()?.0;
        if self.buckets.len() < Self::MIN_BUCKETS || now.saturating_sub(oldest) < Self::MIN_SPAN_NS
        {
            return None;
        }
        let mut min_hold = u64::MAX;
        let mut min_buffering = u64::MAX;
        for &(_, hold, buffering) in &self.buckets {
            min_hold = min_hold.min(hold);
            min_buffering = min_buffering.min(buffering);
        }
        let next = AudioTiming {
            hold_us: u32::try_from(min_hold / 1_000).unwrap_or(u32::MAX),
            buffering_us: u32::try_from(min_buffering / 1_000).unwrap_or(u32::MAX),
        };
        let prev = self.published;
        let changed = next.hold_us.abs_diff(prev.hold_us) >= Self::CHANGE_THRESHOLD_US
            || next.buffering_us.abs_diff(prev.buffering_us) >= Self::CHANGE_THRESHOLD_US
            || (prev.hold_us == 0) != (next.hold_us == 0)
            || (prev.buffering_us == 0) != (next.buffering_us == 0);
        if !changed {
            return None;
        }
        self.published = next;
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use proto::{AudioTiming, ReceiverReport, Subscribe};

    use super::{
        AudioLagTracker, Conn, Item, Kind, LINK_RATE_FRESH_NS, Load, governor, link_text, lock,
        pacing::Pacer, pack_audio_timing, parts_link_bps, tiles_text, unpack_audio_timing,
    };
    use media::jpeg::Tolerance;

    const INTERVAL: u64 = 16_666_667;
    const MS: u64 = 1_000_000;

    #[test]
    fn the_log_gives_the_share_of_tiles_coded_since_the_last_line() {
        let before = [1_000, 400, 100];
        let now = [1_000 + 2_000, 400 + 500, 100 + 1_000];
        assert_eq!(
            tiles_text(now, before, Tolerance::EXACT),
            ", 25% of tiles coded"
        );
        assert_eq!(
            tiles_text(now, before, Tolerance::NOISE),
            ", 25% of tiles coded (50% skipped as flicker)"
        );
        // No frame in tiles since: nothing to say.
        assert_eq!(tiles_text(before, before, Tolerance::NOISE), "");
    }

    fn video_conn() -> Conn {
        Conn::new(
            ([127, 0, 0, 1], 1).into(),
            "test".into(),
            None,
            (true, false),
            true,
            true,
            Subscribe {
                video: true,
                tracks: 1,
            },
        )
    }

    fn conn(parts: bool, video: bool) -> Conn {
        conn_taking((parts, false), video)
    }

    /// A receiver that takes frames in (parts, tiles).
    fn conn_taking(kinds: (bool, bool), video: bool) -> Conn {
        Conn::new(
            ([127, 0, 0, 1], 1).into(),
            "test".into(),
            None,
            kinds,
            true,
            true,
            Subscribe { video, tracks: 1 },
        )
    }

    #[test]
    fn strips_are_paced_to_the_fastest_fresh_link_of_receivers_taking_parts() {
        let report = |kbps| ReceiverReport {
            frames: 30,
            capacity_kbps: kbps,
            ..Default::default()
        };
        let (gigabit, fast) = (conn(true, true), conn(true, true));
        // Nobody has reported: as fast as possible.
        assert_eq!(parts_link_bps([&gigabit, &fast], 0), None);
        gigabit.reported(report(940_000), INTERVAL, 0, false);
        assert_eq!(parts_link_bps([&gigabit, &fast], 0), None);
        fast.reported(report(2_350_000), INTERVAL, 0, false);
        assert_eq!(parts_link_bps([&gigabit, &fast], 0), Some(2_350_000_000));
        // Frames in tiles leave strip by strip too.
        let tiles = conn_taking((true, true), true);
        tiles.reported(report(2_350_000), INTERVAL, 0, false);
        assert_eq!(parts_link_bps([&gigabit, &tiles], 0), Some(2_350_000_000));
        // An audio-only receiver does not count; one taking whole frames
        // waits for every strip, so it unpaces them.
        let audio = conn(false, false);
        assert_eq!(parts_link_bps([&gigabit, &audio], 0), Some(940_000_000));
        let whole = conn(false, true);
        assert_eq!(parts_link_bps([&gigabit, &whole], 0), None);
        // No estimate, or an old one, unpaces them too.
        assert_eq!(parts_link_bps([&gigabit], LINK_RATE_FRESH_NS), None);
        gigabit.reported(report(0), INTERVAL, MS, false);
        assert_eq!(parts_link_bps([&gigabit], MS), None);
    }

    #[test]
    fn utilization_expires_and_cannot_mask_a_drop() {
        let conn = video_conn();
        let report = ReceiverReport {
            frames: 30,
            capacity_kbps: 400_000,
            ..Default::default()
        };
        let now = 500_000_000;
        conn.reported(report, INTERVAL, 0, true);
        assert_eq!(conn.load(0, INTERVAL), Load::Clear);
        conn.sent_bytes.store(24_000_000, Ordering::Relaxed);
        conn.reported(report, INTERVAL, now, true);
        assert_eq!(conn.load(now, INTERVAL), Load::Full);
        let drop = ReceiverReport {
            dropped: 1,
            ..report
        };
        conn.reported(drop, INTERVAL, now + 1, true);
        assert_eq!(conn.load(now + 1, INTERVAL), Load::Busy);
        assert_eq!(conn.load(now + 2, INTERVAL), Load::Full);
        assert_eq!(conn.load(now + governor::HOLD_NS, INTERVAL), Load::Clear);
    }

    #[test]
    fn fixed_quality_keeps_receiver_stats_without_tracking_load() {
        let conn = video_conn();
        let report = ReceiverReport {
            frames: 30,
            dropped: 1,
            transit_p50_us: 10_000,
            ..Default::default()
        };
        conn.reported(report, INTERVAL, 0, false);
        conn.reported(report, INTERVAL, 500 * MS, false);
        assert_eq!(conn.info().report, Some(report));
        assert_eq!(conn.load(500 * MS, INTERVAL), Load::Clear);
    }

    #[test]
    fn congestion_reports_cannot_keep_lowering_quality_on_an_abandoned_path() {
        let conn = video_conn();
        let delayed = ReceiverReport {
            frames: 30,
            transit_p50_us: 10_000,
            ..Default::default()
        };
        conn.reported(delayed, INTERVAL, 0, true);
        // One report can delay a rise but cannot cut quality.
        assert_eq!(conn.load(0, INTERVAL), Load::Full);
        conn.reported(delayed, INTERVAL, 500 * MS, true);
        assert_eq!(conn.load(500 * MS, INTERVAL), Load::Busy);
        assert_eq!(conn.load(1500 * MS, INTERVAL), Load::Clear);
        // A report after the silence starts a fresh pair.
        conn.reported(delayed, INTERVAL, 2000 * MS, true);
        assert_eq!(conn.load(2000 * MS, INTERVAL), Load::Full);
        conn.reported(delayed, INTERVAL, 2500 * MS, true);
        assert_eq!(conn.load(2500 * MS, INTERVAL), Load::Busy);
        conn.reported(ReceiverReport::default(), INTERVAL, 3000 * MS, true);
        assert_eq!(conn.load(3000 * MS, INTERVAL), Load::Clear);
    }

    #[test]
    fn a_drop_report_during_a_long_pause_is_stale_when_capture_resumes() {
        let conn = video_conn();
        let dropped = ReceiverReport {
            dropped: 1,
            ..Default::default()
        };
        conn.reported(dropped, INTERVAL, 0, true);
        assert_eq!(conn.load(3000 * MS, INTERVAL), Load::Clear);
    }

    #[test]
    fn a_stall_that_drains_before_the_next_ping_does_not_lower_quality() {
        let conn = video_conn();
        conn.heard_ns.store(0, Ordering::Relaxed);
        for i in [1, 2, 3] {
            conn.push(Item::video(i * INTERVAL, true, Arc::default()), "test");
        }
        assert_eq!(conn.load(100 * MS, INTERVAL), Load::Clear);
        lock(&conn.queue).items.clear();
        assert_eq!(conn.load(135 * MS, INTERVAL), Load::Clear);
        conn.heard_ns.store(500 * MS, Ordering::Relaxed);
        assert_eq!(conn.load(550 * MS, INTERVAL), Load::Clear);
    }

    #[test]
    fn only_a_sustained_backlog_on_a_live_path_counts() {
        let conn = video_conn();
        conn.heard_ns.store(0, Ordering::Relaxed);
        for i in [1, 2, 3] {
            conn.push(Item::video(i * INTERVAL, true, Arc::default()), "test");
        }
        assert_eq!(conn.load(100 * MS, INTERVAL), Load::Clear);
        conn.heard_ns.store(105 * MS, Ordering::Relaxed);
        assert_eq!(conn.load(120 * MS, INTERVAL), Load::Clear);
        assert_eq!(conn.load(160 * MS, INTERVAL), Load::BackedUp);
        // The connection stays open but the receiver has moved away.
        assert_eq!(conn.load(2200 * MS, INTERVAL), Load::Clear);
    }

    #[test]
    fn sender_drops_wait_for_a_reply_and_expire_on_a_silent_path() {
        let conn = video_conn();
        conn.heard_ns.store(0, Ordering::Relaxed);
        conn.dropped.store(1, Ordering::Relaxed);
        assert_eq!(conn.load(100 * MS, INTERVAL), Load::Clear);
        conn.heard_ns.store(500 * MS, Ordering::Relaxed);
        assert_eq!(conn.load(550 * MS, INTERVAL), Load::Busy);
        assert_eq!(conn.load(570 * MS, INTERVAL), Load::Clear);
        conn.dropped.store(2, Ordering::Relaxed);
        assert_eq!(conn.load(600 * MS, INTERVAL), Load::Clear);
        conn.heard_ns.store(2700 * MS, Ordering::Relaxed);
        assert_eq!(conn.load(2750 * MS, INTERVAL), Load::Clear);
    }

    /// The queue as labels: C for control, A and V with their timestamp,
    /// a part's index after a dot.
    fn queued(conn: &Conn) -> Vec<String> {
        lock(&conn.queue)
            .items
            .iter()
            .map(|i| match (i.kind, i.part) {
                (Kind::Control, _) => "C".to_owned(),
                (Kind::AudioTiming, _) => "T".to_owned(),
                (Kind::Audio, _) => format!("A{}", i.timestamp_ns),
                (Kind::Video, None) => format!("V{}", i.timestamp_ns),
                (Kind::Video, Some((index, _))) => format!("V{}.{index}", i.timestamp_ns),
            })
            .collect()
    }

    #[test]
    fn audio_goes_ahead_of_queued_video_but_not_past_control_or_earlier_audio() {
        let conn = video_conn();
        let push = |item: Item| conn.push(item, "test");
        let bytes = || Arc::new(Vec::new());

        push(Item::control(bytes()));
        push(Item::part(1, 0, false, bytes()));
        push(Item::part(1, 1, true, bytes()));
        push(Item::video(2, true, bytes()));
        push(Item::audio(10, bytes()));
        push(Item::audio(11, bytes()));
        // After the control message, in order among themselves.
        assert_eq!(queued(&conn), ["C", "A10", "A11", "V1.0", "V1.1", "V2"]);

        // The writer has already sent the first strip. Audio still goes
        // ahead of the second, even without capacity reports or pacing.
        lock(&conn.queue).items.drain(..4);
        push(Item::audio(12, bytes()));
        assert_eq!(queued(&conn), ["A12", "V1.1", "V2"]);

        // Control stays in order with video; audio never passes it.
        push(Item::control(bytes()));
        push(Item::video(3, false, bytes()));
        push(Item::audio(13, bytes()));
        assert_eq!(queued(&conn), ["A12", "V1.1", "V2", "C", "A13", "V3"]);

        // A frame still being queued is not split either: audio goes
        // ahead of its first part, not between it and the next.
        push(Item::part(4, 0, false, bytes()));
        push(Item::audio(14, bytes()));
        push(Item::part(4, 1, true, bytes()));
        assert_eq!(
            queued(&conn),
            ["A12", "V1.1", "V2", "C", "A13", "A14", "V3", "V4.0", "V4.1"]
        );
    }

    #[test]
    fn news_of_the_audio_timing_does_not_make_sound_wait_for_a_frame() {
        let conn = video_conn();
        let push = |item: Item| assert!(conn.push(item, "test"));
        let bytes = || Arc::new(Vec::new());
        push(Item::part(1, 0, false, bytes()));
        push(Item::audio(10, bytes()));
        push(Item::part(1, 1, false, bytes()));
        push(Item::part(1, 2, true, bytes()));
        push(Item::audio_timing(bytes()));
        push(Item::audio(11, bytes()));
        assert_eq!(queued(&conn), ["A10", "T", "A11", "V1.0", "V1.1", "V1.2"]);

        // It leaves the strips to the pacing decision, as sound does.
        let mut queue = lock(&conn.queue);
        queue.items.drain(..4);
        queue.items.push_front(Item::audio_timing(bytes()));
        let mut batch = Vec::new();
        queue.take_batch(&mut batch);
        assert_eq!(batch.len(), 1);
    }

    #[test]
    fn paced_writes_can_take_sound_between_strips_without_passing_control() {
        let conn = video_conn();
        let bytes = || Arc::new(Vec::new());
        let push = |item: Item| assert!(conn.push(item, "test"));
        conn.reported(
            ReceiverReport {
                capacity_kbps: 940_000,
                ..Default::default()
            },
            INTERVAL,
            MS,
            false,
        );
        push(Item::part(1, 0, false, Arc::new(vec![0; 256_000])));
        push(Item::part(1, 1, false, bytes()));
        push(Item::part(1, 2, true, bytes()));
        let mut pacer = Pacer::default();
        {
            let mut queue = lock(&conn.queue);
            assert!(pacer.delay(MS, &queue).is_none());
            let first = queue.items.pop_front().unwrap();
            pacer.sending(MS, &[first], &queue);
        }
        push(Item::audio(10, bytes()));
        push(Item::audio(11, bytes()));
        push(Item::control(bytes()));
        push(Item::audio(12, bytes()));
        {
            let mut queue = lock(&conn.queue);
            assert!(pacer.delay(MS, &queue).is_none());
            let mut batch = Vec::new();
            queue.take_batch(&mut batch);
            assert_eq!(batch.len(), 2);
            assert_eq!(batch[0].timestamp_ns, 10);
            assert_eq!(batch[1].timestamp_ns, 11);
            assert!(pacer.delay(MS, &queue).is_some());
            assert_eq!(queue.continuations, 2);
            // Once the bytes have drained we can write the remaining strips.
            assert!(pacer.delay(4 * MS, &queue).is_none());
        }
        assert_eq!(queued(&conn), ["V1.1", "V1.2", "C", "A12"]);
        push(Item::part(2, 0, false, bytes()));
        push(Item::control(bytes()));
        assert!(pacer.delay(2 * MS, &lock(&conn.queue)).is_none());
    }

    #[test]
    fn a_bad_link_estimate_or_coarse_timer_cannot_pace_a_connection_indefinitely() {
        let conn = video_conn();
        let first = [Item::part(1, 0, false, Arc::new(vec![0; 4096]))];
        let mut queue = lock(&conn.queue);
        queue
            .items
            .push_back(Item::part(1, 1, true, Arc::new(Vec::new())));
        let mut pacer = Pacer::default();
        let report = |kbps| ReceiverReport {
            capacity_kbps: kbps,
            ..Default::default()
        };
        for (rate, now) in [(None, 0), (Some(0), 0), (Some(1), LINK_RATE_FRESH_NS)] {
            queue.report = rate.map(report);
            pacer.sending(now, &first, &queue);
            assert!(pacer.delay(now, &queue).is_none());
        }
        queue.report = Some(report(1));
        pacer.sending(0, &first, &queue);
        assert!(pacer.delay(INTERVAL, &queue).is_none());
        // A single late wake releases the rest of that frame. Two in
        // succession turn pacing off, even if the estimate stays fresh.
        for now in [INTERVAL, 2 * INTERVAL] {
            pacer.sending(now, &first, &queue);
            let delay = pacer.delay(now, &queue).unwrap();
            assert!(delay.as_nanos() <= u128::from(MS));
            pacer.woke(5 * MS, delay);
            assert!(pacer.delay(now + 5 * MS, &queue).is_none());
        }
        pacer.sending(3 * INTERVAL, &first, &queue);
        assert!(pacer.delay(3 * INTERVAL, &queue).is_none());
    }

    #[test]
    fn the_link_reads_in_gigabits_from_one_and_is_absent_when_unknown() {
        assert_eq!(link_text(0), None);
        assert_eq!(link_text(941_176).as_deref(), Some("link ~941 Mbit/s"));
        assert_eq!(link_text(2_403_000).as_deref(), Some("link ~2.4 Gbit/s"));
    }

    #[test]
    fn audio_lag_tracker_detects_persistent_obs_buffering_and_ignores_stalls() {
        const RATE: u32 = 48_000;
        const FRAMES: u32 = 1024;
        const BLOCK: u64 = 1_024_000_000_000 / 48_000; // 21.333 ms
        let t0 = 10_000 * MS;
        let mut tracker = AudioLagTracker::default();
        let mut latest = AudioTiming::default();

        // Unbuffered OBS: each packet pushed right after its 21.3 ms window.
        for i in 0..10u64 {
            let ts = t0 + i * BLOCK;
            let now = ts + BLOCK + MS;
            if let Some(t) = tracker.record(now, ts, FRAMES, RATE) {
                latest = t;
            }
        }
        assert!(
            (21_000..=23_000).contains(&latest.hold_us),
            "unbuffered hold: {latest:?}"
        );
        assert!(latest.buffering_us <= 2_000, "unbuffered: {latest:?}");

        // Periodic 100 ms stall that flushes 5 packets in 1 ms then resumes
        // clean delivery: must NOT look like persistent OBS audio buffering.
        let stall_base = t0 + 10 * BLOCK;
        let flush_at = stall_base + 5 * BLOCK + MS;
        for k in 0..5u64 {
            let ts = stall_base + k * BLOCK;
            if let Some(t) = tracker.record(flush_at + k * 100_000, ts, FRAMES, RATE) {
                latest = t;
            }
        }
        assert!(latest.buffering_us <= 2_000, "burst flush: {latest:?}");

        // Genuine OBS +106 ms audio-buffering ratchet: every subsequent
        // packet arrives 106 ms late. Detected within ~180 ms (9 blocks).
        let ratchet_base = t0 + 15 * BLOCK;
        let mut detected_at = None;
        for k in 0..10u64 {
            let ts = ratchet_base + k * BLOCK;
            let now = ts + BLOCK + 106 * MS;
            if let Some(t) = tracker.record(now, ts, FRAMES, RATE) {
                latest = t;
                if t.buffering_us >= 100_000 && detected_at.is_none() {
                    detected_at = Some(k);
                }
            }
        }
        assert!(
            detected_at.is_some_and(|k| k <= 9),
            "ratchet detected at block {detected_at:?}: {latest:?}"
        );
        assert!(
            (126_000..=129_000).contains(&latest.hold_us),
            "ratchet hold: {latest:?}"
        );
        assert!(
            (105_000..=107_000).contains(&latest.buffering_us),
            "ratchet buffering: {latest:?}"
        );

        // Slow/coarse callbacks (e.g. 150 ms apart under heavy scheduler load)
        // must still accumulate MIN_BUCKETS and detect persistent buffering.
        let mut coarse = AudioLagTracker::default();
        let mut coarse_latest = AudioTiming::default();
        for k in 0..4u64 {
            let now = t0 + k * 150 * MS;
            let ts = now - BLOCK - 100 * MS;
            if let Some(t) = coarse.record(now, ts, FRAMES, RATE) {
                coarse_latest = t;
            }
        }
        assert!(
            coarse_latest.buffering_us >= 95_000,
            "coarse callback spacing: {coarse_latest:?}"
        );

        // Timestamp jump outlier (>1.5 s old) is ignored.
        assert_eq!(
            tracker.record(ratchet_base + 20 * BLOCK, t0, FRAMES, RATE),
            None
        );

        // Buffering clears back to 0: reported promptly.
        let clear_base = ratchet_base + 8 * BLOCK;
        let mut cleared = false;
        for k in 0..6u64 {
            let ts = clear_base + k * BLOCK;
            let now = ts + BLOCK + MS;
            if let Some(t) = tracker.record(now, ts, FRAMES, RATE) {
                latest = t;
                if t.buffering_us <= 2_000 {
                    cleared = true;
                }
            }
        }
        assert!(cleared, "should clear back to 0: {latest:?}");

        // Pack/unpack round-trip.
        let sample = AudioTiming {
            hold_us: 127_333,
            buffering_us: 106_000,
        };
        assert_eq!(unpack_audio_timing(pack_audio_timing(sample)), sample);
    }
}

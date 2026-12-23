//! Receiver: finds and connects to one sender, decodes in parallel and hands
//! frames to OBS in order through a [`FrameSink`] (docs/DESIGN.md §5, §8, §9).
//!
//! Threads: one connection thread (connect, handshake, read). Video adds a JPEG and
//! one H.264/HEVC decode thread. A JPEG frame that arrives in parts decodes
//! strip by strip as its parts arrive, on `media::jpeg`'s decode threads, and
//! is shown from the one that finishes it. While a connection streams, a
//! pinger runs beside it. All are done when the [`Receiver`] drops; the
//! socket is shut down first so no read blocks.

use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver as Rx, Sender as Tx, TrySendError, bounded};
mod jpeg;
mod video;
use jpeg::{Parts, decode_worker};
use media::{FrameRef, OwnedFrame};
use proto::announce::Auth;
use proto::clock::{ClockEstimator, ClockPath, Exchange};
use proto::pairing::PairingCode;
use proto::secure::{HandshakeError, Session};
use proto::{
    AudioTiming, Codec, ColorInfo, Hello, Message, PROTOCOL_VERSION, Ping, Pong, StreamInfo,
    Subscribe, Transfer, VideoPart,
};
use video::{close_decoder, send_unless_stopped, stream_decode_worker, warm_up_decoder};

use crate::clock;
use crate::discovery::{Discovery, is_link_local};
use crate::netinfo::{self, Link, Medium};
use crate::stats::{Recorder, Stats};
use crate::util::{
    BufferPool, Episode, ReadHandle, SILENCE_TIMEOUT, STATS_LOG_INTERVAL_NS, hang_up, lock,
    sleep_unless, timed_out,
};
use crate::version::Version;

/// A JPEG frame this much older than the newest shown is a restarted source
/// clock (a device reopened), not a late frame, and is shown.
const TIMESTAMP_RESTART_NS: u64 = 1_000_000_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// Once one path to the sender answers, how long the others get to answer
/// too before the best of those that did is taken. A LAN connects in a few
/// milliseconds; a path that has not answered by then is slow or blocked.
const RACE_GRACE: Duration = Duration::from_millis(250);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const SEARCH_RETRY: Duration = Duration::from_millis(500);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// After a connection that streamed ends, retry this often for
/// [`QUICK_RETRY_FOR`]: a sender restarting (a new codec, a new port
/// announced over mDNS) is back within moments, and the picture is frozen
/// meanwhile.
const QUICK_RETRY: Duration = Duration::from_millis(200);
const QUICK_RETRY_FOR: Duration = Duration::from_secs(5);
/// Retry after a pairing failure; a new code restarts the receiver anyway.
const PAIRING_RETRY: Duration = Duration::from_secs(10);
const PING_INTERVAL: Duration = Duration::from_millis(500);
/// Give the JPEG writer a link estimate after a few frames so sound
/// needn't wait behind unpaced video for the whole first report period.
const FIRST_JPEG_REPORT: Duration = Duration::from_millis(75);
/// The buffer between a connection's socket and its reader (see `handshake`).
const READ_BUFFER: usize = 8 * 1024;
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
    /// Whether to show video. Without it the receiver asks the sender for
    /// audio only, and drops any video an older sender sends anyway,
    /// undecoded.
    pub video: bool,
    /// The audio track to play.
    pub audio: AudioWanted,
    /// How long the sink keeps showing the last frame when the connection
    /// ends or none has started yet: [`FrameSink::clear`] follows only once
    /// this has passed with no new frame shown. Zero clears at once;
    /// [`Duration::MAX`] never clears.
    pub hold: Duration,
}

/// Which of the sender's audio tracks (OBS mix index, 0..6) to play.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioWanted {
    /// No audio.
    None,
    /// This track, or the sender's lowest if it does not send this one; see
    /// [`playing_track`].
    Track(u8),
    /// This track, or nothing.
    Only(u8),
}

impl AudioWanted {
    /// The track to play of those the sender sends (`StreamInfo::audio_tracks`).
    pub fn playing(self, available: u8) -> Option<u8> {
        match self {
            AudioWanted::None => None,
            AudioWanted::Track(track) => playing_track(track, available),
            AudioWanted::Only(track) => {
                (track < proto::MAX_AUDIO_TRACKS && available & (1 << track) != 0).then_some(track)
            }
        }
    }

    /// The tracks to subscribe to: before the sender says which it sends,
    /// `Track` could fall back to any of them.
    fn subscription(self) -> u8 {
        match self {
            AudioWanted::None => 0,
            AudioWanted::Track(_) => ALL_TRACKS,
            AudioWanted::Only(track) if track < proto::MAX_AUDIO_TRACKS => 1 << track,
            AudioWanted::Only(_) => 0,
        }
    }
}

const ALL_TRACKS: u8 = (1 << proto::MAX_AUDIO_TRACKS) - 1;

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
        /// The local link it is reached over.
        link: Link,
        /// A direct cable to the sender that its firewall blocks while
        /// this connection goes another way.
        blocked_cable: Option<SocketAddr>,
        sender: String,
        /// The plugin version the sender runs, if its Hello says.
        version: Option<Version>,
        /// The video codec the sender sends.
        codec: Codec,
        /// First valid clock round trip, before media starts arriving.
        first_rtt_ns: Option<u64>,
        encrypted: bool,
        /// The sender predates audio-only connections and sends video this
        /// receiver drops: update it to save the bandwidth.
        unwanted_video: bool,
        /// The sender may send video: it does not list [`Codec::NoVideo`].
        sends_video: bool,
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
/// Boxed: a [`Status`] is large, and this is the error of every step of a
/// session.
enum Ended {
    Status(Box<Status>),
    WrongSender,
}

fn ended(status: Status) -> Ended {
    Ended::Status(Box::new(status))
}

impl From<io::Error> for Ended {
    fn from(e: io::Error) -> Self {
        ended(Status::Disconnected(e.to_string()))
    }
}

/// Where decoded media goes. Called from engine threads; implementations
/// must not block for long.
pub trait FrameSink: Send + Sync + 'static {
    /// One frame to show at `timestamp_ns` (local clock), with the colour
    /// matrix and transfer function (SDR, PQ or HLG) to show it with.
    fn video(&self, frame: &FrameRef<'_>, timestamp_ns: u64, color: &ColorInfo, transfer: Transfer);
    /// Sinks that queue frames may swap this buffer for a spare. Other
    /// sinks borrow the decoder's pixels for the duration of the call.
    fn video_owned(
        &self,
        frame: &mut OwnedFrame,
        timestamp_ns: u64,
        color: &ColorInfo,
        transfer: Transfer,
    ) {
        if let Some(view) = frame.as_frame_ref() {
            self.video(&view, timestamp_ns, color, transfer);
        }
    }
    /// Delay already selected by the sink for buffered video. Returning
    /// zero keeps the usual catch-up rule. This never asks for a wait.
    fn video_playout_delay_ns(&self) -> u64 {
        0
    }
    fn audio(&self, audio: &AudioFrame<'_>);
    /// Persistent audio hold and extra OBS audio buffering reported by the
    /// sender; zeroed on disconnect/reconnect.
    fn audio_timing(&self, _timing: AudioTiming) {}
    /// Stop showing anything: no frame was shown for
    /// [`ReceiverConfig::hold`] after the connection ended. Until then the
    /// sink keeps its last frame on screen.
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
    /// Set when the reference for frames in tiles lost tiles; the ping
    /// thread sends a TileResync within 50 ms.
    tile_resync: AtomicBool,
    /// Bumped on every (re)connect; frames from an older connection are dropped.
    generation: AtomicU64,
    /// The generation whose H.264/HEVC decoder has caught up: decoded a
    /// picture with nothing queued behind it. Until then the reader waits for
    /// the decoder instead of dropping: opening a hardware decoder can take a
    /// few hundred milliseconds, and dropping the frames that piled up behind
    /// it would cost everything up to the next keyframe.
    stream_started: AtomicU64,
    decode_errors: Episode,
    /// Video dropped because this receiver cannot keep up (docs/DESIGN.md §8).
    behind: Episode,
    /// When video was last dropped for being behind (process clock, ns).
    last_behind_ns: AtomicU64,
    /// Sender clock → local clock: from the sender's Hello on, the estimate
    /// every receiver of that sender shares ([`sender_clock`]).
    clock: Mutex<Arc<Mutex<ClockEstimator>>>,
    /// This connection's own round trips, before any clock correction.
    clock_path: Mutex<ClockPath>,
    /// The newest JPEG frame shown, by generation and timestamp.
    newest_jpeg: Mutex<(u64, u64)>,
    stats: Mutex<Recorder>,
    /// Since when the sink holds its last frame (local clock), or 0 while
    /// frames are being shown; see [`ReceiverConfig::hold`].
    held_since: AtomicU64,
}

/// What the latest StreamInfo said, as the decoders and presenter need it.
#[derive(Clone)]
struct Stream {
    codec: Codec,
    extradata: Arc<Vec<u8>>,
    colour: Arc<(ColorInfo, Transfer)>,
    audio_tracks: u8,
}

impl Default for Stream {
    fn default() -> Self {
        Stream {
            codec: Codec::Jpeg,
            extradata: Arc::new(Vec::new()),
            colour: Arc::new((DEFAULT_COLOR, Transfer::Sdr)),
            audio_tracks: 0,
        }
    }
}

/// Default age at which to skip a frame if a newer one is waiting.
const LATE_NS: u64 = 50_000_000;
/// Bound the extra work even when a slow startup picked a very long delay.
const MAX_PLAYOUT_GRACE_NS: u64 = 100_000_000;

fn skip_age_ns(codec: Codec, delay_ns: u64) -> u64 {
    match codec {
        // These pictures are already decoded to keep the reference chain.
        // Let the pacer use them if their presentation time hasn't passed.
        Codec::Hevc | Codec::H264 => delay_ns.clamp(LATE_NS, MAX_PLAYOUT_GRACE_NS),
        _ => LATE_NS,
    }
}

#[test]
fn only_decoded_streams_can_use_their_remaining_playout_time() {
    let ms = 1_000_000;
    for codec in [Codec::H264, Codec::Hevc] {
        assert_eq!(skip_age_ns(codec, 0), 50 * ms);
        assert_eq!(skip_age_ns(codec, 25 * ms), 50 * ms);
        assert_eq!(skip_age_ns(codec, 70 * ms), 70 * ms);
        assert_eq!(skip_age_ns(codec, 900 * ms), 100 * ms);
    }
    assert_eq!(skip_age_ns(Codec::Jpeg, 70 * ms), 50 * ms);
}

/// JPEG frames waiting for the decoder. Each frame is decoded in strips
/// across the cores (`media::jpeg`), so one decode thread keeps up; more
/// waiting would only add latency.
const JPEG_QUEUE: usize = 2;
/// H.264/HEVC packets waiting for the decoder; a full queue drops to the
/// next keyframe.
const STREAM_QUEUE: usize = 8;
/// An episode of falling behind ends after this long without a drop.
const BEHIND_QUIET_NS: u64 = 2_000_000_000;

impl Shared {
    /// Counts a frame captured at `timestamp_ns` (sender clock) dropped for
    /// being behind.
    fn dropped_behind(&self, timestamp_ns: u64) {
        let capture = self.to_local(timestamp_ns);
        lock(&self.stats).dropped_behind(clock::now(), capture);
        self.last_behind_ns.store(clock::now(), Ordering::Relaxed);
        self.behind.hit(&self.config.name);
    }

    /// Asks the sender to code every tile of its next frame for us.
    fn want_tile_resync(&self) {
        self.tile_resync.store(true, Ordering::Relaxed);
    }

    /// Whether to skip a frame when a newer one is already waiting.
    fn late(&self, timestamp_ns: u64, codec: Codec) -> bool {
        self.to_local(timestamp_ns).is_some_and(|capture| {
            let age = clock::now().saturating_sub(capture);
            age > LATE_NS
                && (codec == Codec::Jpeg
                    || age > skip_age_ns(codec, self.sink.video_playout_delay_ns()))
        })
    }

    /// Whether `job` is [`late`](Self::late) and a newer frame waits in
    /// `queue`; counts it dropped if so.
    fn skip_late(&self, job: &Job, queue: &Rx<Job>) -> bool {
        if job.catch_up || queue.is_empty() {
            return false;
        }
        let late = self.late(job.timestamp_ns, job.codec);
        if late {
            self.dropped_behind(job.timestamp_ns);
        }
        late
    }

    /// Hands a decoded frame to the sink, on the thread that decoded it.
    /// `None` (a failed decode) counts as dropped. Frames from an older
    /// connection and catch-up frames are not shown.
    fn present(&self, meta: Meta, decode_ns: u64, frame: Option<&mut OwnedFrame>) {
        if meta.catch_up || meta.generation != self.generation.load(Ordering::Acquire) {
            return;
        }
        let shown = frame.filter(|f| f.format().is_some());
        let (Some(frame), Some(capture)) = (shown, self.to_local(meta.timestamp_ns)) else {
            lock(&self.stats).dropped(clock::now());
            return;
        };
        // A later StreamInfo can arrive while a frame is decoding.
        let (color, transfer) = meta.colour.as_ref();
        self.held_since.store(0, Ordering::Relaxed);
        let now = clock::now();
        self.sink.video_owned(frame, capture, color, *transfer);
        lock(&self.stats).presented(now, capture, meta.arrived, decode_ns);
        self.caught_up(now);
    }

    /// Hands a borrowed decoded frame directly to the sink, avoiding an
    /// intermediate copy into an [`OwnedFrame`] when the sink displays
    /// immediately (or copies directly into its own pooled pacer buffer).
    fn present_ref(&self, meta: Meta, decode_ns: u64, frame: &FrameRef<'_>) {
        if meta.catch_up || meta.generation != self.generation.load(Ordering::Acquire) {
            return;
        }
        let Some(capture) = self.to_local(meta.timestamp_ns) else {
            lock(&self.stats).dropped(clock::now());
            return;
        };
        // A later StreamInfo can arrive while a frame is decoding.
        let (color, transfer) = meta.colour.as_ref();
        self.held_since.store(0, Ordering::Relaxed);
        let now = clock::now();
        self.sink.video(frame, capture, color, *transfer);
        lock(&self.stats).presented(now, capture, meta.arrived, decode_ns);
        self.caught_up(now);
    }

    /// Shows a decoded JPEG frame unless one newer by less than
    /// [`TIMESTAMP_RESTART_NS`] was shown already; counts it dropped if so.
    /// Whole frames and frames in parts decode on several threads and can
    /// finish out of order. The check and the hand-off happen under one
    /// lock, so frames never go backwards; a larger step back is a source
    /// whose timestamps restarted, and is shown.
    fn present_jpeg(&self, meta: Meta, decode_ns: u64, frame: &mut OwnedFrame) {
        let mut newest = lock(&self.newest_jpeg);
        let (generation, timestamp_ns) = *newest;
        let behind = timestamp_ns.saturating_sub(meta.timestamp_ns);
        if generation == meta.generation && behind > 0 && behind < TIMESTAMP_RESTART_NS {
            drop(newest);
            lock(&self.stats).dropped(clock::now());
            return;
        }
        *newest = (meta.generation, meta.timestamp_ns);
        self.present(meta, decode_ns, Some(frame));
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
                stream.colour = Arc::new((video.color, video.transfer));
            }
            None => {
                stream.colour = Arc::new((DEFAULT_COLOR, Transfer::Sdr));
            }
        }
    }

    /// A frame of `bytes` captured at `timestamp_ns` (sender clock)
    /// arrived whole at `now`.
    fn arrived(&self, now: u64, timestamp_ns: u64, bytes: usize) {
        let capture = self.to_local(timestamp_ns);
        let mut stats = lock(&self.stats);
        stats.arrived(now, bytes);
        if let Some(capture) = capture {
            stats.transit(now, capture);
        }
    }

    /// The first part of a frame captured at `timestamp_ns` (sender clock)
    /// arrived at `now`. Its transit is the frame's wait behind earlier
    /// bytes, whatever the frame's own size: what the sender's quality
    /// governor watches.
    fn first_part(&self, now: u64, timestamp_ns: u64) {
        if let Some(capture) = self.to_local(timestamp_ns) {
            lock(&self.stats).transit(now, capture);
        }
    }

    /// A sender timestamp on the local clock. Media is only read once the
    /// first Pong gave an estimate, so this is `None` only between sessions.
    fn to_local(&self, remote: u64) -> Option<u64> {
        let estimate = lock(&self.clock).clone();
        lock(&estimate).to_local(remote, clock::now())
    }

    /// Starts holding the last frame, unless already holding.
    fn hold(&self) {
        let _ = self.held_since.compare_exchange(
            0,
            clock::now().max(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// Clears the sink once it has held its last frame for the configured
    /// time without a new one.
    fn release_hold(&self) {
        let since = self.held_since.load(Ordering::Relaxed);
        if since == 0 {
            return;
        }
        let held = Duration::from_nanos(clock::now().saturating_sub(since));
        if held >= self.config.hold
            && self
                .held_since
                .compare_exchange(since, 0, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.sink.clear();
        }
    }

    /// Sleeps up to `total` like [`sleep_unless`], releasing the hold when
    /// it expires meanwhile.
    fn idle(&self, total: Duration) {
        let deadline = Instant::now() + total;
        loop {
            self.release_hold();
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || self.stop.load(Ordering::Acquire) {
                return;
            }
            sleep_unless(&self.stop, left.min(HOLD_CHECK));
        }
    }
}

/// How often a hold is checked while nothing else happens.
const HOLD_CHECK: Duration = Duration::from_millis(100);

/// What showing a frame needs to know about it.
struct Meta {
    colour: Arc<(ColorInfo, Transfer)>,
    generation: u64,
    /// Capture time on the sender's clock.
    timestamp_ns: u64,
    /// Local time the frame was read (its last part, for one in parts).
    arrived: u64,
    catch_up: bool,
}

struct Job {
    colour: Arc<(ColorInfo, Transfer)>,
    generation: u64,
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
    work: Work,
}

/// What a [`Job`] asks of its decoder.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Work {
    Frame,
    /// H.264/HEVC only, no picture: open the decoder for this stream now,
    /// so the first keyframe does not wait for it.
    WarmUp,
    /// H.264/HEVC only, no picture: the connection ended, so release the
    /// decoder and its hardware surfaces until the next stream.
    Close,
}

impl Job {
    fn meta(&self) -> Meta {
        Meta {
            colour: self.colour.clone(),
            generation: self.generation,
            timestamp_ns: self.timestamp_ns,
            arrived: self.arrived,
            catch_up: self.catch_up,
        }
    }
}

/// Where `read_media` sends video: JPEG to its decoder, H.264/HEVC to the
/// decoder that must see every packet in order.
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
            tile_resync: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            stream_started: AtomicU64::new(0),
            decode_errors: Episode::new("dropping corrupt frames"),
            behind: Episode::new("receiver behind, dropping video"),
            last_behind_ns: AtomicU64::new(0),
            clock: Mutex::new(Arc::new(Mutex::new(ClockEstimator::new()))),
            clock_path: Mutex::new(ClockPath::default()),
            newest_jpeg: Mutex::new((0, 0)),
            stats: Mutex::new(Recorder::default()),
            // Nothing is shown yet: whatever the sink shows from before
            // this receiver (a restarted source) is held, then cleared.
            held_since: AtomicU64::new(clock::now().max(1)),
        });

        let (jobs_tx, jobs_rx) = bounded::<Job>(JPEG_QUEUE);
        let (stream_tx, stream_rx) = bounded::<Job>(STREAM_QUEUE);
        let mut threads = Vec::new();
        if shared.config.video {
            let jpeg = shared.clone();
            threads.push(spawn("teleport-decode", move || {
                crate::util::keep_running("JPEG decoder", || decode_worker(&jpeg, &jobs_rx))
            })?);
            let shared = shared.clone();
            threads.push(spawn("teleport-video-decode", move || {
                crate::util::keep_running("video decoder", || {
                    stream_decode_worker(&shared, &stream_rx)
                })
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

    /// The audio tracks the sender sends (bit n is mix n + 1), as its last
    /// StreamInfo said; 0 before one arrived.
    pub fn sender_tracks(&self) -> u8 {
        lock(&self.shared.stream).audio_tracks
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
            hang_up(&socket);
        }
        // The connection thread exits first and drops the job senders, which
        // ends the decoders.
        for thread in self.threads.drain(..).rev() {
            let _ = thread.join();
        }
        // No clear: the sink keeps its picture for whatever replaces this
        // receiver, and its owner clears it if nothing will.
    }
}

fn connection_loop(shared: &Arc<Shared>, decoders: Decoders) {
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
        // Nothing will connect; only let the hold run out.
        while !shared.stop.load(Ordering::Acquire) {
            shared.idle(SEARCH_RETRY);
        }
        return;
    }

    // Until when failed attempts retry quickly.
    let mut quick_until: Option<Instant> = None;
    let retry = |quick_until: Option<Instant>, normal: Duration| {
        if quick_until.is_some_and(|until| Instant::now() < until) {
            QUICK_RETRY
        } else {
            normal
        }
    };
    // Do not repeatedly choose a fast stale address over the real sender.
    let mut mismatches = Vec::new();
    while !shared.stop.load(Ordering::Acquire) {
        let mut candidates = reachable(shared, resolve(shared));
        candidates.retain(|a| !mismatches.contains(a));
        if candidates.is_empty() && !mismatches.is_empty() {
            mismatches.clear();
            shared.idle(RECONNECT_DELAY);
            continue;
        }
        if candidates.is_empty() {
            report(Status::Searching);
            shared.idle(retry(quick_until, SEARCH_RETRY));
            continue;
        }
        if let Some(first) = candidates.first() {
            report(Status::Connecting(*first));
        }
        let raced = race(&candidates, shared.config.bind, &shared.stop);
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        shared.release_hold();
        let blocked = blocked_cable(&raced.failed);
        let Some(path) = raced.best else {
            let why = match blocked {
                // The status line adds its own full stop.
                Some(_) => format!(
                    "{} {}",
                    cable_blocked_text(&sender_name(shared)),
                    BLOCKED_HOW.trim_end_matches('.')
                ),
                None => "sender not reachable".into(),
            };
            report(Status::Disconnected(why));
            shared.idle(retry(quick_until, RECONNECT_DELAY));
            continue;
        };
        let route = Route {
            addr: path.addr,
            link: path.link,
            blocked_cable: blocked,
        };
        let addr = route.addr;

        let generation = shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *lock(&shared.stream) = Stream::default();
        shared.keyframe_wanted.store(false, Ordering::Relaxed);
        shared.tile_resync.store(false, Ordering::Relaxed);
        *lock(&shared.clock) = Arc::new(Mutex::new(ClockEstimator::new()));
        *lock(&shared.clock_path) = ClockPath::default();
        lock(&shared.stats).reset();
        shared.sink.audio_timing(AudioTiming::default());
        let mut connected_at = None;
        let session = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session(
                shared,
                path.stream,
                route,
                generation,
                &decoders,
                &mut |status| {
                    if matches!(status, Status::Connected { .. }) {
                        connected_at = Some(Instant::now());
                    }
                    report(status);
                },
            )
        }));
        let ended = match session {
            Ok(Ok(())) => Status::Disconnected("sender closed the connection".into()),
            Ok(Err(Ended::Status(status))) => *status,
            Ok(Err(Ended::WrongSender)) => {
                mismatches.push(addr);
                report(Status::Disconnected(format!(
                    "{addr} belongs to another sender"
                )));
                lock(&shared.socket).take();
                continue;
            }
            // A panic costs the connection, not the receiver (docs/DESIGN.md
            // D7). Shutting the socket down ends the session's pinger.
            Err(_) => {
                if let Some(socket) = lock(&shared.socket).as_ref() {
                    hang_up(socket);
                }
                log::error!(
                    "{}: the connection stopped after a panic",
                    shared.config.name
                );
                Status::Disconnected("internal error".into())
            }
        };
        mismatches.clear();
        let tcp = lock(&shared.socket).as_ref().and_then(crate::tcpinfo::read);
        if let Some(summary) = lock(&shared.stats).session_summary(clock::now(), tcp) {
            log::info!("{}: {summary}", shared.config.name);
        }
        // Invalidate frames still in the decoders, then hold the last one
        // shown: a sender that comes back within the hold replaces it with
        // no blank in between.
        shared.generation.fetch_add(1, Ordering::AcqRel);
        // A JPEG frame being shown holds this lock; once it is free, every
        // later one sees the new generation and is not shown.
        drop(lock(&shared.newest_jpeg));
        lock(&shared.socket).take();
        close_decoder(shared, &decoders);
        if shared.stop.load(Ordering::Acquire) {
            // Stopping, not disconnected: the picture is the owner's to keep.
            return;
        }
        shared.hold();
        shared.release_hold();
        log::info!(
            "{}: disconnected from {addr}: {ended:?}",
            shared.config.name
        );
        // A pairing failure repeats until the user changes the code, which
        // restarts the receiver; retry slowly so the sender's log stays quiet.
        // A connection that streamed for a while is retried at once and
        // then quickly (see [`QUICK_RETRY`]). One that ended sooner waits,
        // so a sender that keeps dropping us is not hammered.
        let streamed = connected_at.is_some_and(|at| at.elapsed() >= RECONNECT_DELAY);
        quick_until = streamed.then(|| Instant::now() + QUICK_RETRY_FOR);
        let delay = match ended {
            Status::PairingRequired { .. } => PAIRING_RETRY,
            _ if streamed => Duration::ZERO,
            _ => RECONNECT_DELAY,
        };
        report(ended);
        shared.idle(delay);
    }
}

/// What to tell the user to do about a blocked cable, on the sender's PC.
pub const BLOCKED_HOW: &str = "On that PC, set the network to Private, or allow OBS Studio through the firewall on public networks.";

/// "The direct cable to 'Studio' is blocked."
pub fn cable_blocked_text(sender: &str) -> String {
    format!("The direct cable to '{sender}' is blocked.")
}

/// The sender's name as announced, else its id.
fn sender_name(shared: &Shared) -> String {
    match &shared.config.target {
        Target::Discovered { id, .. } => shared
            .discovery
            .find(id)
            .map_or_else(|| id.clone(), |peer| peer.announce.name),
        Target::Manual(addr) => addr.clone(),
    }
}

/// The path a session runs over, for its status.
struct Route {
    addr: SocketAddr,
    link: Link,
    blocked_cable: Option<SocketAddr>,
}

/// One connected path to the sender.
struct Path {
    stream: TcpStream,
    addr: SocketAddr,
    link: Link,
    took: Duration,
}

/// What racing the candidates found: the best path that connected (the
/// others are closed), and the addresses that did not with why.
struct Raced {
    best: Option<Path>,
    failed: Vec<(SocketAddr, io::ErrorKind)>,
}

/// Connects to every candidate at once with non-blocking sockets and
/// keeps the best that answers within [`RACE_GRACE`] of the first: wired
/// before Wi-Fi, faster before slower, then quicker to answer. A sender seen
/// over Wi-Fi and over a direct cable is received over the cable, at once
/// and with nothing to set up. Returns early, with nothing, on `stop`.
fn race(candidates: &[SocketAddr], bind: Option<IpAddr>, stop: &AtomicBool) -> Raced {
    let started = Instant::now();
    let mut paths = Vec::new();
    let mut failed = Vec::new();
    let mut pending: Vec<(SocketAddr, socket2::Socket)> = Vec::new();
    let mut decide_at = started + CONNECT_TIMEOUT;

    let mut record_ready = |addr: SocketAddr, stream: TcpStream, decide_at: &mut Instant| {
        let link = stream
            .local_addr()
            .map_or(Link::UNKNOWN, |local| netinfo::link_of(local.ip()));
        if paths.is_empty() {
            *decide_at = (*decide_at).min(Instant::now() + RACE_GRACE);
        }
        paths.push(Path {
            stream,
            addr,
            link,
            took: started.elapsed(),
        });
    };

    for &addr in candidates {
        match start_connect(addr, bind) {
            Ok(Connecting::Ready(stream)) => record_ready(addr, stream, &mut decide_at),
            Ok(Connecting::Pending(socket)) => pending.push((addr, socket)),
            Err(e) => failed.push((addr, e.kind())),
        }
    }

    let mut ready = Vec::new();
    while !pending.is_empty() {
        if stop.load(Ordering::Acquire) {
            return Raced {
                best: None,
                failed: Vec::new(),
            };
        }
        let now = Instant::now();
        if now >= decide_at {
            break;
        }
        let wait = (decide_at - now).min(Duration::from_millis(50));
        let refs: Vec<&socket2::Socket> = pending.iter().map(|(_, s)| s).collect();
        ready.resize(refs.len(), false);
        crate::util::poll_connect(&refs, wait, &mut ready);
        for i in (0..pending.len()).rev() {
            if ready[i] {
                let (addr, socket) = pending.swap_remove(i);
                match finish_connect(socket) {
                    Ok(stream) => record_ready(addr, stream, &mut decide_at),
                    Err(e) => failed.push((addr, e.kind())),
                }
            }
        }
    }
    // Attempts still pending when the race is decided count as timed out.
    for (addr, _) in pending {
        failed.push((addr, io::ErrorKind::TimedOut));
    }
    paths.sort_by_key(|p| rank(p.link, p.took));
    if paths.len() > 1 {
        let others: Vec<String> = paths[1..]
            .iter()
            .map(|p| format!("{} ({})", p.addr, describe_link(p.link)))
            .collect();
        log::debug!(
            "chose {} ({}) over {}",
            paths[0].addr,
            describe_link(paths[0].link),
            others.join(", ")
        );
    }
    for (addr, kind) in &failed {
        log::debug!("{addr}: {kind}");
    }
    Raced {
        best: (!paths.is_empty()).then(|| paths.swap_remove(0)),
        failed,
    }
}

enum Connecting {
    Ready(TcpStream),
    Pending(socket2::Socket),
}

/// Starts a non-blocking TCP connect to `addr`, from `bind` if given.
fn start_connect(addr: SocketAddr, bind: Option<IpAddr>) -> io::Result<Connecting> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    if let Some(ip) = bind {
        socket.bind(&SocketAddr::new(ip, 0).into())?;
    }
    socket.set_nonblocking(true)?;
    match socket.connect(&addr.into()) {
        Ok(()) => {
            socket.set_nonblocking(false)?;
            Ok(Connecting::Ready(socket.into()))
        }
        Err(e) if crate::util::connect_in_progress(&e) => Ok(Connecting::Pending(socket)),
        Err(e) => Err(e),
    }
}

/// Finishes a non-blocking connect once `poll_connect` marks it ready.
fn finish_connect(socket: socket2::Socket) -> io::Result<TcpStream> {
    if let Some(err) = socket.take_error()? {
        return Err(err);
    }
    let _ = socket.peer_addr()?;
    socket.set_nonblocking(false)?;
    Ok(socket.into())
}

/// Sort key of a path: lower is better.
fn rank(link: Link, took: Duration) -> (u8, std::cmp::Reverse<u64>, Duration) {
    (
        medium_rank(link.medium),
        std::cmp::Reverse(link.mbps.unwrap_or(0)),
        took,
    )
}

/// Wired, unknown, Wi-Fi, virtual: lower is better.
fn medium_rank(medium: Medium) -> u8 {
    match medium {
        Medium::Wired => 0,
        Medium::Unknown => 1,
        Medium::Wireless => 2,
        // A VPN tunnel to a sender also reachable directly.
        Medium::Virtual => 3,
    }
}

fn describe_link(link: Link) -> String {
    match link.to_string() {
        text if text.is_empty() => "unknown link".into(),
        text => text,
    }
}

/// A candidate that timed out (a firewall dropping it, not a refusal) at a
/// link-local address on a wired local interface that has only link-local
/// addresses: a direct cable, which Windows calls an unidentified, public
/// network and firewalls. `None` if there is no such candidate.
///
/// On a Windows receiver a refusal also reads as a timeout (Windows
/// retries a refused connect for longer than [`CONNECT_TIMEOUT`]), so a
/// sender older than 1.3.0, which listens on IPv4 only, can look blocked
/// at its IPv6 link-local address.
fn blocked_cable(failed: &[(SocketAddr, io::ErrorKind)]) -> Option<SocketAddr> {
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    failed
        .iter()
        .filter(|(addr, kind)| *kind == io::ErrorKind::TimedOut && is_link_local(addr.ip()))
        .find(|(addr, _)| {
            let local = interfaces.iter().find(|i| match addr {
                SocketAddr::V6(v6) => {
                    i.index == Some(v6.scope_id()) && is_link_local(i.ip()) && i.ip().is_ipv6()
                }
                SocketAddr::V4(_) => i.ip().is_ipv4() && is_link_local(i.ip()),
            });
            local.is_some_and(|local| {
                netinfo::bare_link(local.ip())
                    && !matches!(
                        netinfo::link_of(local.ip()).medium,
                        Medium::Wireless | Medium::Virtual
                    )
            })
        })
        .map(|(addr, _)| *addr)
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

/// The addresses of `addrs` this receiver can connect to: with "Connect
/// From" set, those of its address family.
fn reachable(shared: &Shared, addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    addrs
        .into_iter()
        .filter(|addr| {
            shared
                .config
                .bind
                .is_none_or(|ip| ip.is_ipv4() == addr.is_ipv4())
        })
        .collect()
}

fn session(
    shared: &Arc<Shared>,
    stream: TcpStream,
    route: Route,
    generation: u64,
    decoders: &Decoders,
    report: &mut impl FnMut(Status),
) -> Result<(), Ended> {
    *lock(&shared.socket) = Some(stream.try_clone()?);
    if shared.stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let conn = handshake(&shared.config, stream)?;
    self::stream(shared, conn, route, generation, decoders, report)
}

/// What this receiver says of itself in a handshake.
fn hello(config: &ReceiverConfig) -> Hello {
    Hello {
        protocol: PROTOCOL_VERSION,
        plugin_version: env!("CARGO_PKG_VERSION").to_owned(),
        id: config.id.clone(),
        name: config.name.clone(),
        codecs: if config.video {
            decodable()
        } else {
            // Every codec a sender may send, so it admits an audio-only
            // receiver whatever it sends; video is never decoded.
            vec![
                Codec::Hevc,
                Codec::H264,
                Codec::Jpeg,
                Codec::AudioTiming,
                Codec::AudioSilence,
            ]
        },
        auth: if config.pairing.is_some() {
            Auth::Paired
        } else {
            Auth::Open
        },
    }
}

/// A connection through its handshake and first clock exchange, ready to
/// stream.
struct Handshaken {
    socket: TcpStream,
    /// The handle `reader` reads through: how long its reads wait is set
    /// through this.
    read: ReadHandle,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    sender: Hello,
    encrypted: bool,
    /// The first clock exchange, timed when its Pong was read.
    first: Exchange,
    /// The latest StreamInfo read before that Pong.
    info: Option<StreamInfo>,
}

/// Hello, pairing, subscription and one clock exchange.
fn handshake(config: &ReceiverConfig, stream: TcpStream) -> Result<Handshaken, Ended> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    crate::util::keepalive(&stream)?;
    crate::util::tune_recv_buffer(&stream);
    let mut socket = stream;
    let ours = hello(config);
    proto::write_message(&mut socket, &Message::Hello(ours.clone()))?;
    let sender = match proto::read_message(&mut socket).map_err(read_error)? {
        Some(Message::Hello(hello)) if hello.protocol == PROTOCOL_VERSION => hello,
        Some(Message::Hello(hello)) => {
            return Err(ended(Status::Disconnected(format!(
                "sender speaks protocol {} (we speak {PROTOCOL_VERSION})",
                hello.protocol
            ))));
        }
        Some(Message::Bye(bye)) => {
            return Err(ended(Status::Disconnected(format!(
                "sender refused: {:?}",
                bye.reason
            ))));
        }
        _ => {
            return Err(ended(Status::Disconnected(
                "sender did not answer with Hello".into(),
            )));
        }
    };
    if matches!(&config.target, Target::Discovered { id, .. } if *id != sender.id) {
        return Err(Ended::WrongSender);
    }
    let encrypted = sender.auth == Auth::Paired;
    let read = ReadHandle::new(&socket, HANDSHAKE_TIMEOUT)?;
    let buffered = || buffered(read.clone());
    let (mut reader, mut writer): (Box<dyn Read + Send>, Box<dyn Write + Send>) = match (
        &config.pairing,
        encrypted,
    ) {
        (None, true) => {
            return Err(ended(Status::PairingRequired {
                sender: sender.name,
                rejected: false,
            }));
        }
        (Some(_), false) => {
            return Err(ended(Status::Disconnected(
                    "the sender is unencrypted (Open mode) but this source has a pairing code. Clear the code to accept it"
                        .into(),
                )));
        }
        (None, false) => (Box::new(buffered()), Box::new(socket.try_clone()?)),
        (Some(code), true) => {
            let prologue = crate::util::prologue(&ours, &sender);
            let session = match Session::initiate(&mut socket, code, &prologue) {
                Ok(session) => session,
                Err(HandshakeError::Rejected) => {
                    return Err(ended(Status::PairingRequired {
                        sender: sender.name,
                        rejected: true,
                    }));
                }
                Err(HandshakeError::Io(e)) => return Err(e.into()),
            };
            (
                Box::new(session.reader(buffered())),
                Box::new(session.writer(socket.try_clone()?)),
            )
        }
    };
    // What this receiver wants, before the Ping that registers it with the
    // sender, so nothing else is ever queued for it. Only when it wants less
    // than everything, and only to a sender that understands.
    let subscribe = Subscribe {
        video: config.video,
        tracks: config.audio.subscription(),
    };
    if sender.codecs.contains(&Codec::Subscribe)
        && (!subscribe.video || subscribe.tracks != ALL_TRACKS)
    {
        proto::write_message(&mut writer, &Message::Subscribe(subscribe))?;
    }
    // One clock exchange before any media, so every timestamp handed to
    // OBS is mapped (docs/DESIGN.md §7). Media read meanwhile is dropped.
    proto::write_message(&mut writer, &Message::Ping(Ping { t1: clock::now() }))?;
    let mut info = None;
    let first = loop {
        match proto::read_message(&mut reader).map_err(read_error)? {
            Some(Message::Pong(pong)) => break exchange(pong),
            Some(Message::StreamInfo(latest)) => info = Some(latest),
            Some(_) => {}
            None => {
                return Err(ended(Status::Disconnected(
                    "sender closed the connection".into(),
                )));
            }
        }
    };
    Ok(Handshaken {
        socket,
        read,
        reader,
        writer,
        sender,
        encrypted,
        first,
        info,
    })
}

/// Streams over a connection until it ends.
fn stream(
    shared: &Arc<Shared>,
    conn: Handshaken,
    route: Route,
    generation: u64,
    decoders: &Decoders,
    report: &mut impl FnMut(Status),
) -> Result<(), Ended> {
    let Handshaken {
        socket,
        read,
        mut reader,
        mut writer,
        sender,
        encrypted,
        first,
        info,
    } = conn;
    let addr = route.addr;
    *lock(&shared.clock) = sender_clock(&sender.id);
    if let Some(info) = info {
        shared.set_stream_info(info);
    }
    record_first_exchange(shared, first);
    let subscribed = sender.codecs.contains(&Codec::Subscribe);
    let reports = sender.codecs.contains(&Codec::Reports);
    let early_report = reports
        && shared.config.video
        && shared.config.audio != AudioWanted::None
        && sender.codecs.first() == Some(&Codec::Jpeg)
        && !sender.codecs.contains(&Codec::NoVideo);
    // The sender answers a ping every PING_INTERVAL ahead of its media, so
    // silence this long means it hung with the connection still open:
    // end it and reconnect rather than show "Connected" forever.
    read.set_timeout(SILENCE_TIMEOUT)?;
    let version = Version::parse(&sender.plugin_version);
    log::info!(
        "{}: connected to '{}'{} at {addr} ({})",
        shared.config.name,
        sender.name,
        crate::version::suffix(version),
        describe_link(route.link)
    );
    let first_rtt_ns = lock(&shared.clock_path).rtt_ns();
    report(Status::Connected {
        addr,
        first_rtt_ns,
        link: route.link,
        blocked_cable: route.blocked_cable,
        sender: sender.name.clone(),
        version,
        codec: sender.codecs.first().cloned().unwrap_or(Codec::Jpeg),
        encrypted,
        unwanted_video: !shared.config.video && !subscribed,
        // Senders before the capability may lack video too; they are
        // waited for.
        sends_video: !sender.codecs.contains(&Codec::NoVideo),
    });

    let session_done = Arc::new(AtomicBool::new(false));
    // The report period starts with the media.
    lock(&shared.stats).report(clock::now());
    let pinger = {
        let done = session_done.clone();
        let shared = shared.clone();
        spawn("teleport-ping", move || {
            // Stagger the two half-second messages. A sender waiting for
            // proof that a backed-up path is live can then hear from us
            // every 250 ms without extra round trips or reports.
            let interval = if reports {
                PING_INTERVAL / 2
            } else {
                PING_INTERVAL
            };
            // Split the first wait to send an early estimate. Keep the
            // normal ping and report times, including the first ping.
            let mut startup = early_report
                .then_some([FIRST_JPEG_REPORT, interval - FIRST_JPEG_REPORT])
                .into_iter()
                .flatten();
            let mut report_next = early_report;
            while !done.load(Ordering::Acquire) {
                let wait = startup.next().unwrap_or(interval);
                wait_to_send(&done, &shared.tile_resync, wait);
                if done.load(Ordering::Acquire) {
                    return;
                }
                if shared.tile_resync.swap(false, Ordering::Relaxed) {
                    if proto::write_message(&mut writer, &Message::TileResync).is_err() {
                        return;
                    }
                    continue;
                }
                if report_next {
                    let report = lock(&shared.stats).report(clock::now());
                    if proto::write_message(&mut writer, &Message::ReceiverReport(report)).is_err()
                    {
                        return;
                    }
                    report_next = false;
                    continue;
                }
                if shared.keyframe_wanted.swap(false, Ordering::Relaxed)
                    && proto::write_message(&mut writer, &Message::KeyframeRequest).is_err()
                {
                    return;
                }
                let t1 = clock::now();
                if proto::write_message(&mut writer, &Message::Ping(Ping { t1 })).is_err() {
                    return;
                }
                report_next = reports;
            }
        })?
    };
    let result = read_media(shared, &mut reader, generation, decoders);
    session_done.store(true, Ordering::Release);
    hang_up(&socket);
    let _ = pinger.join();
    Ok(result?)
}

/// Waits up to `total` for the pinger's next message; returns early once
/// `done` or `urgent` is set, seen within 50 ms.
fn wait_to_send(done: &AtomicBool, urgent: &AtomicBool, total: Duration) {
    let deadline = Instant::now() + total;
    while !done.load(Ordering::Acquire) && !urgent.load(Ordering::Relaxed) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

/// The socket as a session reads it, below any decryption. A message's
/// header, fixed fields and first data (or a Noise length and the start of
/// its message), or several small messages, take one read. The buffer is
/// small because a read at least its size into it while empty goes past
/// it: the rest of a large payload lands in the payload's own buffer,
/// copied once.
fn buffered<R: Read>(socket: R) -> BufReader<R> {
    BufReader::with_capacity(READ_BUFFER, socket)
}

/// One clock estimate per sender id in this process, shared by every
/// receiver connected to that sender. Each connection's exchanges are
/// skewed by half the queueing on its own path, and a connection that
/// carries video queues its pongs behind the video on a slow link (24 ms
/// off at 250 Mbit/s, `cargo harness --sync`) while an audio-only one does
/// not. They all read the same sender clock, so pooling their exchanges
/// and trusting the fastest maps a packet to the same local time on each:
/// an audio-only source stays in sync with the video source beside it.
fn sender_clock(sender_id: &str) -> Arc<Mutex<ClockEstimator>> {
    static CLOCKS: Mutex<Vec<(String, Weak<Mutex<ClockEstimator>>)>> = Mutex::new(Vec::new());
    let mut clocks = lock(&CLOCKS);
    clocks.retain(|(_, clock)| clock.strong_count() > 0);
    if let Some(clock) = clocks
        .iter()
        .find(|(id, _)| id == sender_id)
        .and_then(|(_, clock)| clock.upgrade())
    {
        return clock;
    }
    let clock = Arc::new(Mutex::new(ClockEstimator::new()));
    clocks.push((sender_id.to_owned(), Arc::downgrade(&clock)));
    clock
}

/// An offset this far from the shared estimate is another clock: the
/// sender restarted with a new one (a reboot, or another process in tests).
/// Queueing alone moves an exchange by half the sender's media queue at
/// most, a quarter of a second.
const OTHER_CLOCK_NS: u64 = 1_000_000_000;

fn exchange(pong: Pong) -> Exchange {
    Exchange {
        t1: pong.t1,
        t2: pong.t2,
        t3: pong.t3,
        t4: clock::now(),
    }
}

/// The session's first exchange: if it puts the sender's clock elsewhere
/// than the shared estimate does, that estimate is of an older clock and
/// starts over.
fn record_first_exchange(shared: &Shared, exchange: Exchange) {
    {
        let estimate = lock(&shared.clock).clone();
        let mut estimate = lock(&estimate);
        if estimate.disagrees(exchange, OTHER_CLOCK_NS) {
            log::info!(
                "{}: the sender's clock changed; estimating it afresh",
                shared.config.name
            );
            *estimate = ClockEstimator::new();
        }
    }
    add_exchange(shared, exchange);
}

fn record_pong(shared: &Shared, pong: Pong) {
    add_exchange(shared, exchange(pong));
}

fn add_exchange(shared: &Shared, exchange: Exchange) {
    let estimate = lock(&shared.clock).clone();
    let rtt = {
        let mut path = lock(&shared.clock_path);
        lock(&estimate).add_on_path(exchange, &mut path);
        path.rtt_ns()
    };
    let mut stats = lock(&shared.stats);
    stats.rtt_ns = rtt;
    let round_trip = exchange.t4.saturating_sub(exchange.t1);
    stats.exchange(
        exchange.t4,
        round_trip.saturating_sub(exchange.t3.saturating_sub(exchange.t2)),
    );
}

fn read_media(
    shared: &Arc<Shared>,
    reader: &mut impl Read,
    generation: u64,
    decoders: &Decoders,
) -> io::Result<()> {
    let pool = BufferPool::new();
    let mut parts = shared
        .config
        .video
        .then(|| Parts::new(shared, generation, pool.clone()));
    let result = read_messages(shared, reader, generation, decoders, parts.as_mut(), &pool);
    if let Some(parts) = parts {
        parts.finish(shared);
    }
    result
}

fn read_messages(
    shared: &Arc<Shared>,
    reader: &mut impl Read,
    generation: u64,
    decoders: &Decoders,
    mut parts: Option<&mut Parts>,
    pool: &BufferPool,
) -> io::Result<()> {
    let mut last_log = clock::now();
    // H.264/HEVC after a drop: later frames reference the dropped one, so
    // drop until the next keyframe.
    let mut skip_to_keyframe = false;
    // The handshake may already have described the stream.
    if shared.config.video {
        warm_up_decoder(shared, decoders, generation);
    }
    let mut alloc = |len: usize| pool.take(len);
    loop {
        let message = match proto::read_message_with(reader, &mut alloc).map_err(read_error)? {
            Some(message) => message,
            None => return Ok(()),
        };
        match message {
            Message::StreamInfo(info) => {
                shared.set_stream_info(info);
                if shared.config.video {
                    warm_up_decoder(shared, decoders, generation);
                }
            }
            // From an older sender that sends everything.
            Message::Video(v) if !shared.config.video => {
                pool.put(v.data);
                pool.put(v.alpha);
            }
            Message::VideoPart(p) if !shared.config.video => {
                pool.put(p.data);
            }
            Message::Video(video) => {
                let arrived = clock::now();
                if !video.catch_up {
                    shared.arrived(arrived, video.timestamp_ns, video.data.len());
                }
                let (codec, extradata, colour) = {
                    let stream = lock(&shared.stream);
                    (
                        stream.codec,
                        stream.extradata.clone(),
                        stream.colour.clone(),
                    )
                };
                let decoder = match codec {
                    Codec::Jpeg => &decoders.jpeg,
                    Codec::H264 | Codec::Hevc => &decoders.stream,
                    Codec::JpegStrips
                    | Codec::JpegTiles
                    | Codec::Subscribe
                    | Codec::Reports
                    | Codec::NoVideo
                    | Codec::AudioTiming
                    | Codec::AudioSilence
                    | Codec::Unknown(_) => {
                        continue;
                    }
                };
                let stream_codec = codec != Codec::Jpeg;
                if stream_codec && skip_to_keyframe && !video.keyframe {
                    if !video.catch_up {
                        shared.dropped_behind(video.timestamp_ns);
                    }
                    continue;
                }
                let catch_up = video.catch_up;
                let job = Job {
                    colour,
                    generation,
                    timestamp_ns: video.timestamp_ns,
                    arrived,
                    codec,
                    extradata,
                    keyframe: video.keyframe,
                    catch_up: video.catch_up,
                    data: video.data,
                    alpha: video.alpha,
                    work: Work::Frame,
                };
                // Never wait for busy decoders: drop here and keep reading, so
                // video does not pile up in socket buffers and the sender's
                // queue, where nothing can skip it (docs/DESIGN.md §8).
                // The cached group a joiner catches up with is a bounded burst
                // that must decode whole, so it waits for the decoder; so does
                // a stream whose decoder is still opening.
                let opening =
                    stream_codec && shared.stream_started.load(Ordering::Acquire) != generation;
                let sent = if catch_up || opening {
                    send_unless_stopped(shared, decoder, job).map_err(TrySendError::Disconnected)
                } else {
                    decoder.try_send(job)
                };
                match sent {
                    Ok(()) => {
                        skip_to_keyframe = false;
                    }
                    Err(TrySendError::Full(job)) => {
                        if !catch_up {
                            shared.dropped_behind(job.timestamp_ns);
                        }
                        skip_to_keyframe = stream_codec;
                    }
                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                }
            }
            Message::VideoPart(part) => {
                if let Some(parts) = parts.as_deref_mut() {
                    parts.add(shared, part);
                } else {
                    pool.put(part.data);
                }
            }
            Message::Audio(audio) => {
                let available = lock(&shared.stream).audio_tracks;
                if shared.config.audio.playing(available) != Some(audio.track) {
                    pool.put(audio.data);
                    continue;
                }
                if let Some(timestamp_ns) = shared.to_local(audio.timestamp_ns) {
                    lock(&shared.stats).audio(
                        clock::now(),
                        audio.timestamp_ns,
                        audio.frames,
                        audio.sample_rate,
                    );
                    shared.sink.audio(&AudioFrame {
                        timestamp_ns,
                        sample_rate: audio.sample_rate,
                        channels: audio.channels,
                        frames: audio.frames,
                        data: &audio.data,
                    });
                }
                pool.put(audio.data);
            }
            Message::Pong(pong) => record_pong(shared, pong),
            Message::SenderStats(stats) => lock(&shared.stats).sender_stats(clock::now(), stats),
            Message::AudioTiming(timing) => {
                lock(&shared.stats).sender_audio = Some(timing);
                shared.sink.audio_timing(timing);
            }
            Message::Bye(bye) => {
                return Err(io::Error::other(format!("sender left: {:?}", bye.reason)));
            }
            Message::Hello(_)
            | Message::Ping(_)
            | Message::KeyframeRequest
            | Message::TileResync
            | Message::Subscribe(_)
            | Message::ReceiverReport(_) => {}
        }
        if shared.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        // A sender that connects but sends no video (yet) lets a hold run
        // out; Pongs arrive twice a second, so this runs often enough.
        shared.release_hold();
        let now = clock::now();
        if now.saturating_sub(last_log) >= STATS_LOG_INTERVAL_NS {
            last_log = now;
            let tcp = lock(&shared.socket).as_ref().and_then(crate::tcpinfo::read);
            if let Some(line) = lock(&shared.stats).minute(now, tcp) {
                log::info!("{}: {line}", shared.config.name);
            }
        }
    }
}

fn read_error(e: proto::ReadError) -> io::Error {
    match e {
        proto::ReadError::Io(e) if timed_out(&e) => {
            io::Error::new(io::ErrorKind::TimedOut, "the sender stopped answering")
        }
        proto::ReadError::Io(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

/// Codecs this receiver can decode, best first, then the capability to
/// take JPEG frames in parts.
fn decodable() -> Vec<Codec> {
    let mut codecs = match media::video::decoding_available() {
        Ok(()) => vec![Codec::Hevc, Codec::H264, Codec::Jpeg],
        Err(why) => {
            log::info!("H.264/HEVC unavailable, JPEG only: {why}");
            vec![Codec::Jpeg]
        }
    };
    codecs.push(Codec::JpegStrips);
    if tiles_enabled() {
        codecs.push(Codec::JpegTiles);
    }
    codecs.push(Codec::AudioTiming);
    codecs.push(Codec::AudioSilence);
    codecs
}

/// Whether to take JPEG frames in tiles (docs/DESIGN.md §6): on unless
/// `TELEPORT_TILES=0`, for comparing with and without.
pub(crate) fn tiles_enabled() -> bool {
    std::env::var_os("TELEPORT_TILES").is_none_or(|v| v != "0")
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
mod read_tests {
    use super::*;

    /// A socket that holds `bytes` and counts the reads that reach it.
    struct Socket {
        bytes: io::Cursor<Vec<u8>>,
        reads: Arc<AtomicU64>,
    }

    impl Read for Socket {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.bytes.read(buf)
        }
    }

    #[test]
    fn small_messages_share_a_read_of_the_socket() {
        let pong = Message::Pong(Pong {
            t1: 1,
            t2: 2,
            t3: 3,
        });
        let audio = Message::Audio(proto::Audio {
            timestamp_ns: 4,
            track: 0,
            sample_rate: 48_000,
            channels: 2,
            frames: 1024,
            data: vec![7; 2 * 1024 * 4],
        });
        let video = Message::VideoPart(proto::VideoPart {
            timestamp_ns: 5,
            index: 0,
            last: true,
            tiles: false,
            data: (0..200_000u32).map(|i| i as u8).collect(),
        });
        let mut messages = vec![pong.clone(); 100];
        messages.extend([audio, video, pong]);
        let mut bytes = Vec::new();
        for message in &messages {
            proto::encode(message, &mut bytes).unwrap();
        }

        let reads = Arc::new(AtomicU64::new(0));
        let socket = Socket {
            bytes: io::Cursor::new(bytes),
            reads: reads.clone(),
        };
        let mut reader = buffered(socket);
        for message in &messages {
            assert_eq!(
                proto::read_message(&mut reader).unwrap().as_ref(),
                Some(message)
            );
        }
        assert!(proto::read_message(&mut reader).unwrap().is_none());
        // A hundred small messages share a read or two; the rest is a
        // handful more.
        let reads = reads.load(Ordering::Relaxed);
        assert!(reads < 20, "{reads} reads for {} messages", messages.len());
    }
}

#[cfg(test)]
mod race_tests {
    use std::net::TcpListener;

    use super::*;

    fn link(medium: Medium, mbps: Option<u64>) -> Link {
        Link { medium, mbps }
    }

    #[test]
    fn paths_rank_wired_then_faster_then_quicker() {
        let ms = Duration::from_millis;
        let mut paths = [
            ("vpn", rank(link(Medium::Virtual, None), ms(1))),
            ("wifi", rank(link(Medium::Wireless, Some(866)), ms(2))),
            ("unknown", rank(Link::UNKNOWN, ms(3))),
            ("1g", rank(link(Medium::Wired, Some(1000)), ms(1))),
            ("2.5g slow", rank(link(Medium::Wired, Some(2500)), ms(9))),
            ("2.5g", rank(link(Medium::Wired, Some(2500)), ms(4))),
        ];
        paths.sort_by_key(|(_, rank)| *rank);
        let order: Vec<&str> = paths.iter().map(|(name, _)| *name).collect();
        assert_eq!(order, ["2.5g", "2.5g slow", "1g", "unknown", "wifi", "vpn"]);
    }

    #[test]
    fn the_race_takes_a_path_that_answers_and_reports_the_rest() {
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let live = live.local_addr().unwrap();
        let refused = {
            let gone = TcpListener::bind("127.0.0.1:0").unwrap();
            gone.local_addr().unwrap()
        };
        let started = Instant::now();
        let raced = race(&[refused, live], None, &AtomicBool::new(false));
        let best = raced.best.expect("a path");
        assert_eq!(best.addr, live);
        assert_eq!(best.link.medium, Medium::Virtual);
        // Windows retries a refused connect for about a second, so there
        // it is still pending when the race is decided.
        assert_eq!(raced.failed.len(), 1, "{:?}", raced.failed);
        assert_eq!(raced.failed[0].0, refused);
        assert!(
            matches!(
                raced.failed[0].1,
                io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
            ),
            "{:?}",
            raced.failed
        );
        assert!(
            started.elapsed() < CONNECT_TIMEOUT,
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_race_handles_many_candidates_without_corrupting_ready_indices() {
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = live.local_addr().unwrap();
        let refused1 = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let refused2 = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let silent1: SocketAddr = "192.0.2.1:7000".parse().unwrap();
        let silent2: SocketAddr = "192.0.2.2:7000".parse().unwrap();
        for candidates in [
            [refused1, silent1, live_addr, refused2, silent2],
            [refused1, refused2, silent1, silent2, live_addr],
            [silent1, refused1, refused2, live_addr, silent2],
        ] {
            let raced = race(&candidates, None, &AtomicBool::new(false));
            assert_eq!(
                raced.best.map(|p| p.addr),
                Some(live_addr),
                "candidates {candidates:?}"
            );
            assert_eq!(raced.failed.len(), 4, "failed {:?}", raced.failed);
        }
    }

    #[test]
    fn the_race_waits_for_a_better_path_only_briefly() {
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let live = live.local_addr().unwrap();
        // TEST-NET-1: nothing answers; the attempt times out or fails.
        let silent: SocketAddr = "192.0.2.1:7000".parse().unwrap();
        let started = Instant::now();
        let raced = race(&[silent, live], None, &AtomicBool::new(false));
        assert_eq!(raced.best.map(|p| p.addr), Some(live));
        assert!(
            started.elapsed() < RACE_GRACE + Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(raced.failed.len(), 1);
        assert_eq!(raced.failed[0].0, silent);
    }

    #[test]
    fn a_race_with_no_path_ends_within_the_timeout_and_on_stop_at_once() {
        let silent: SocketAddr = "192.0.2.1:7000".parse().unwrap();
        let started = Instant::now();
        let raced = race(&[silent], None, &AtomicBool::new(false));
        assert!(raced.best.is_none());
        assert!(started.elapsed() < CONNECT_TIMEOUT + RACE_GRACE + Duration::from_millis(200));

        let started = Instant::now();
        let raced = race(&[silent], None, &AtomicBool::new(true));
        assert!(raced.best.is_none());
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn only_a_timed_out_link_local_address_can_be_a_blocked_cable() {
        // A refusal is a sender not listening there, not a firewall.
        let refused: SocketAddr = "169.254.3.9:7000".parse().unwrap();
        assert_eq!(
            blocked_cable(&[(refused, io::ErrorKind::ConnectionRefused)]),
            None
        );
        // A routable address is not a cable.
        let lan: SocketAddr = "192.168.1.20:7000".parse().unwrap();
        assert_eq!(blocked_cable(&[(lan, io::ErrorKind::TimedOut)]), None);
        // Scope 0 matches no interface.
        let unscoped: SocketAddr = "[fe80::1]:7000".parse().unwrap();
        assert_eq!(blocked_cable(&[(unscoped, io::ErrorKind::TimedOut)]), None);
    }
}

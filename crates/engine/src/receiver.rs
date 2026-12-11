//! Receiver: finds and connects to one sender, decodes in parallel and hands
//! frames to OBS in order through a [`FrameSink`] (docs/DESIGN.md §5, §8, §9).
//!
//! Threads: one connection thread (connect, handshake, read), one JPEG and
//! one H.264/HEVC decode thread. A JPEG frame that arrives in parts decodes
//! strip by strip as its parts arrive, on `media::jpeg`'s decode threads, and
//! is shown from the one that finishes it. While a connection streams, a
//! pinger and a watcher run beside it; the watcher tries the sender's other
//! paths when the connection goes quiet. All are done when the
//! [`Receiver`] drops; the socket is shut down first so no read blocks.

use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver as Rx, Sender as Tx, TrySendError, bounded};
use media::jpeg::{Canceller, PartDecoder, PartedFrame};
use media::video::{VideoCodec, VideoDecoder};
use media::{FrameRef, OwnedFrame};
use proto::announce::Auth;
use proto::clock::{ClockEstimator, Exchange};
use proto::pairing::PairingCode;
use proto::secure::{HandshakeError, Session};
use proto::{
    Codec, ColorInfo, Hello, Message, PROTOCOL_VERSION, Ping, Pong, StreamInfo, Subscribe,
    Transfer, Video, VideoPart,
};

use crate::clock;
use crate::discovery::{Discovery, is_link_local};
use crate::netinfo::{self, Link, Medium};
use crate::stats::{Recorder, Stats};
use crate::util::{Episode, STATS_LOG_INTERVAL_NS, hang_up, lock, sleep_unless};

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
/// How long a connected sender may send nothing at all, pongs included.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(5);
/// The buffer between a connection's socket and its reader (see `handshake`).
const READ_BUFFER: usize = 8 * 1024;
/// A connection is quiet when its reader has waited this long with nothing
/// arriving while a ping went unanswered for [`PONG_LATE`]: then the
/// sender's other addresses are tried beside it (docs/DESIGN.md §5). Video
/// comes every 17 to 33 ms and audio every 21 ms; a connection with neither
/// still gets a pong within a round trip of each ping.
const FAILOVER_QUIET: Duration = Duration::from_millis(500);
/// The sender answers a ping at once, ahead of its media, so a pong this
/// late on a connection where nothing else arrives either is not coming.
const PONG_LATE: Duration = Duration::from_millis(250);
/// A connection that carried media within [`MEDIA_RECENT`] and has had
/// nothing for this long, with no ping out, is pinged at once rather than
/// at the next [`PING_INTERVAL`], so whether its sender still answers is
/// known [`PONG_LATE`] later, before [`FAILOVER_QUIET`].
const PROBE_AFTER: Duration = Duration::from_millis(200);
const MEDIA_RECENT: Duration = Duration::from_secs(1);
/// How often the watcher looks at a streaming connection.
const WATCH_TICK: Duration = Duration::from_millis(50);
/// After no other path answered, how long before they are tried again
/// while the connection stays quiet.
const FAILOVER_RETRY: Duration = Duration::from_secs(1);
/// While a connection streams over a path whose medium ranks below the
/// best (Wi-Fi, say), the sender's other addresses are tried this often
/// for a better one to move to (docs/DESIGN.md §5).
const UPGRADE_EVERY: Duration = Duration::from_secs(10);
/// A better path streams beside the one in use this long before the
/// receiver moves to it.
const STANDBY_SETTLE: Duration = Duration::from_secs(1);
/// What a path on standby keeps of the media it read, to hand to the
/// session that moves to it: whatever the path in use had not shown yet.
const STANDBY_KEEP: Duration = Duration::from_millis(300);
/// More than this kept (a long group of pictures) and it starts over.
const STANDBY_MAX_BYTES: usize = 64 << 20;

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
        /// A direct cable to the sender that its firewall blocks (see
        /// [`blocked_cable`]), while this connection goes another way.
        blocked_cable: Option<SocketAddr>,
        sender: String,
        /// The video codec the sender sends.
        codec: Codec,
        encrypted: bool,
        /// The sender predates audio-only connections and sends video this
        /// receiver drops: update it to save the bandwidth.
        unwanted_video: bool,
        /// The sender may send video: it does not list [`Codec::NoVideo`].
        sends_video: bool,
        /// This connection took over from one over this link, which went
        /// quiet while the sender answered here (docs/DESIGN.md §5).
        failed_over: Option<Link>,
        /// This connection replaced one over this link, which still
        /// worked, because this path ranks better (docs/DESIGN.md §5). The
        /// stream went on where that one stopped, so the delay picked for
        /// it carries over.
        moved_from: Option<Link>,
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
    fn audio(&self, audio: &AudioFrame<'_>);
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
    /// This connection's own exchanges, for its round trip in the stats.
    own_clock: Mutex<ClockEstimator>,
    /// The newest JPEG frame shown, by generation and timestamp.
    newest_jpeg: Mutex<(u64, u64)>,
    stats: Mutex<Recorder>,
    /// Since when the sink holds its last frame (local clock), or 0 while
    /// frames are being shown; see [`ReceiverConfig::hold`].
    held_since: AtomicU64,
    /// The newest video frame and audio packet handed to the sink, by
    /// their timestamps on the sender's clock.
    shown_ns: AtomicU64,
    heard_ns: AtomicU64,
    /// The generation of a session that replaced a working one
    /// (docs/DESIGN.md §5), or 0: it neither shows video nor plays audio at
    /// or before what that one handed to the sink.
    moved: AtomicU64,
}

/// Whether `ts` is at or just before `floor`: a timestamp well before it is
/// a source whose clock restarted, as for [`TIMESTAMP_RESTART_NS`].
fn at_or_before(ts: u64, floor: u64) -> bool {
    ts <= floor && floor - ts < TIMESTAMP_RESTART_NS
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

/// A frame this late is not shown when a newer one is already waiting, so a
/// receiver that falls behind catches up to live instead of queueing.
const LATE_NS: u64 = 50_000_000;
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
        lock(&self.stats).dropped_behind(capture);
        self.last_behind_ns.store(clock::now(), Ordering::Relaxed);
        self.behind.hit(&self.config.name);
    }

    /// Whether a frame captured at `timestamp_ns` (sender clock) is late
    /// enough to skip when a newer one waits: the one rule for dropping to
    /// catch up, for every codec and for frames in parts.
    fn late(&self, timestamp_ns: u64) -> bool {
        self.to_local(timestamp_ns)
            .is_some_and(|capture| clock::now().saturating_sub(capture) > LATE_NS)
    }

    /// Whether `job` is [`late`](Self::late) and a newer frame waits in
    /// `queue`; counts it dropped if so.
    fn skip_late(&self, job: &Job, queue: &Rx<Job>) -> bool {
        if job.catch_up || queue.is_empty() {
            return false;
        }
        let late = self.late(job.timestamp_ns);
        if late {
            self.dropped_behind(job.timestamp_ns);
        }
        late
    }

    /// Hands a decoded frame to the sink, on the thread that decoded it.
    /// `None` (a failed decode) counts as dropped. Frames from an older
    /// connection and catch-up frames are not shown.
    fn present(&self, meta: Meta, decode_ns: u64, frame: Option<&mut OwnedFrame>) {
        if meta.catch_up
            || meta.generation != self.generation.load(Ordering::Acquire)
            || self.shown_before(meta.generation, meta.timestamp_ns, false)
        {
            return;
        }
        let shown = frame.filter(|f| f.format().is_some());
        let (Some(frame), Some(capture)) = (shown, self.to_local(meta.timestamp_ns)) else {
            lock(&self.stats).dropped();
            return;
        };
        let (color, transfer) = {
            let stream = lock(&self.stream);
            (
                stream.color.clone().unwrap_or(DEFAULT_COLOR),
                stream.transfer,
            )
        };
        self.held_since.store(0, Ordering::Relaxed);
        let now = clock::now();
        self.sink.video_owned(frame, capture, &color, transfer);
        self.shown_ns.store(meta.timestamp_ns, Ordering::Relaxed);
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
            lock(&self.stats).dropped();
            return;
        }
        *newest = (meta.generation, meta.timestamp_ns);
        self.present(meta, decode_ns, Some(frame));
    }

    /// Whether the session of `generation` replaced one that already
    /// handed the sink this frame (or, with `audio`, this audio packet), or
    /// one after it.
    fn shown_before(&self, generation: u64, timestamp_ns: u64, audio: bool) -> bool {
        if self.moved.load(Ordering::Acquire) != generation {
            return false;
        }
        let newest = if audio {
            &self.heard_ns
        } else {
            &self.shown_ns
        };
        at_or_before(timestamp_ns, newest.load(Ordering::Relaxed))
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
#[derive(Clone, Copy)]
struct Meta {
    generation: u64,
    /// Capture time on the sender's clock.
    timestamp_ns: u64,
    /// Local time the frame was read (its last part, for one in parts).
    arrived: u64,
    catch_up: bool,
}

struct Job {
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
            generation: AtomicU64::new(0),
            stream_started: AtomicU64::new(0),
            decode_errors: Episode::new("dropping corrupt frames"),
            behind: Episode::new("receiver behind, dropping video"),
            last_behind_ns: AtomicU64::new(0),
            clock: Mutex::new(Arc::new(Mutex::new(ClockEstimator::new()))),
            own_clock: Mutex::new(ClockEstimator::new()),
            newest_jpeg: Mutex::new((0, 0)),
            stats: Mutex::new(Recorder::default()),
            // Nothing is shown yet: whatever the sink shows from before
            // this receiver (a restarted source) is held, then cleared.
            held_since: AtomicU64::new(clock::now().max(1)),
            shown_ns: AtomicU64::new(0),
            heard_ns: AtomicU64::new(0),
            moved: AtomicU64::new(0),
        });

        let (jobs_tx, jobs_rx) = bounded::<Job>(JPEG_QUEUE);
        let (stream_tx, stream_rx) = bounded::<Job>(STREAM_QUEUE);
        let mut threads = Vec::new();
        if shared.config.video {
            let shared = shared.clone();
            threads.push(spawn("teleport-decode", move || {
                crate::util::keep_running("JPEG decoder", || decode_worker(&shared, &jobs_rx))
            })?);
        }
        if shared.config.video {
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
    // A path that answered while the last connection was quiet: the next
    // session runs over it, with no race of its own.
    let mut handover: Option<Handover> = None;
    // Do not repeatedly choose a fast stale address over the real sender.
    let mut mismatches = Vec::new();
    while !shared.stop.load(Ordering::Acquire) {
        let (opening, route) = match handover.take() {
            Some(Handover { conn, route }) => (Opening::Handshaken(Box::new(conn)), route),
            None => {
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
                    failed_over: None,
                    moved_from: None,
                };
                (Opening::Connected(path.stream), route)
            }
        };
        let addr = route.addr;

        let generation = shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *lock(&shared.stream) = Stream::default();
        shared.keyframe_wanted.store(false, Ordering::Relaxed);
        // A connection that takes over from a quiet one, or moves to a
        // better path, keeps the shared estimate of the sender's clock
        // alive (docs/DESIGN.md §7): it is settled, and the next session
        // picks it up by the sender's id.
        // Otherwise it would be the only holder, and the new connection's
        // first exchange, over a path whose round trip may be longer, would
        // start a new one.
        if route.failed_over.is_none() && route.moved_from.is_none() {
            *lock(&shared.clock) = Arc::new(Mutex::new(ClockEstimator::new()));
        }
        // A session that replaces a working one goes on from what that one
        // handed the sink; the generation above keeps out anything of the
        // old one's still being decoded.
        let moved = if route.moved_from.is_some() {
            generation
        } else {
            0
        };
        shared.moved.store(moved, Ordering::Release);
        *lock(&shared.own_clock) = ClockEstimator::new();
        lock(&shared.stats).reset();
        let mut connected_at = None;
        let session = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session(
                shared,
                opening,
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
            Ok(Ok(None)) => Status::Disconnected("sender closed the connection".into()),
            Ok(Ok(Some(next))) => {
                let status = Status::Disconnected(match next.route.moved_from {
                    Some(_) => format!("moved to {}, a better path", next.route.addr),
                    None => format!("nothing from the sender; moved to {}", next.route.addr),
                });
                handover = Some(next);
                status
            }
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
        if handover.is_some() {
            // To the rest of the receiver this is a connection that ended
            // and one that starts: the last frame is held meanwhile. The
            // status line goes from this connection to the next.
            quick_until = Some(Instant::now() + QUICK_RETRY_FOR);
            continue;
        }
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
    /// The link of the path it took over from, which went quiet.
    failed_over: Option<Link>,
    /// The link of the working path it replaced, which ranks below.
    moved_from: Option<Link>,
}

/// How a session's connection starts: connected, or through its
/// handshake already (a path that answered while the last one was quiet).
enum Opening {
    Connected(TcpStream),
    Handshaken(Box<Handshaken>),
}

/// A path that answered while the connection in use was quiet, through
/// its handshake: the session that follows runs over it.
struct Handover {
    conn: Handshaken,
    route: Route,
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

/// Connects to every candidate at once and
/// keeps the best that answers within [`RACE_GRACE`] of the first: wired
/// before Wi-Fi, faster before slower, then quicker to answer. A sender seen
/// over Wi-Fi and over a direct cable is received over the cable, at once
/// and with nothing to set up. Returns early, with nothing, on `stop`.
fn race(candidates: &[SocketAddr], bind: Option<IpAddr>, stop: &AtomicBool) -> Raced {
    let started = Instant::now();
    let (tx, rx) = bounded(candidates.len().max(1));
    for &addr in candidates {
        let tx = tx.clone();
        // Each attempt ends within CONNECT_TIMEOUT; one still running when
        // the race is decided finishes alone and its socket is dropped.
        let spawned = spawn("teleport-connect", move || {
            let _ = tx.send((addr, connect(addr, bind), started.elapsed()));
        });
        if let Err(e) = spawned {
            log::warn!("cannot try {addr}: {e}");
        }
    }
    drop(tx);

    let mut paths = Vec::new();
    let mut failed = Vec::new();
    let mut decide_at = started + CONNECT_TIMEOUT + RACE_GRACE;
    loop {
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
        match rx.recv_timeout((decide_at - now).min(Duration::from_millis(50))) {
            Ok((addr, Ok(stream), took)) => {
                let link = stream
                    .local_addr()
                    .map_or(Link::UNKNOWN, |local| netinfo::link_of(local.ip()));
                if paths.is_empty() {
                    decide_at = decide_at.min(Instant::now() + RACE_GRACE);
                }
                paths.push(Path {
                    stream,
                    addr,
                    link,
                    took,
                });
            }
            Ok((addr, Err(e), _)) => failed.push((addr, e.kind())),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Attempts still running when the race is decided count as timed out.
    for &addr in candidates {
        if !paths.iter().any(|p| p.addr == addr) && !failed.iter().any(|(a, _)| *a == addr) {
            failed.push((addr, io::ErrorKind::TimedOut));
        }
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
    opening: Opening,
    route: Route,
    generation: u64,
    decoders: &Decoders,
    report: &mut impl FnMut(Status),
) -> Result<Option<Handover>, Ended> {
    let conn = match opening {
        Opening::Connected(stream) => {
            *lock(&shared.socket) = Some(stream.try_clone()?);
            if shared.stop.load(Ordering::Acquire) {
                return Ok(None);
            }
            handshake(&Asks::of(&shared.config), stream)?
        }
        Opening::Handshaken(conn) => {
            *lock(&shared.socket) = Some(conn.socket.try_clone()?);
            if shared.stop.load(Ordering::Acquire) {
                return Ok(None);
            }
            *conn
        }
    };
    stream(shared, conn, route, generation, decoders, report)
}

/// What this receiver says and asks for in a handshake: plain data, so a
/// path can be tried on a thread that holds nothing of the receiver's.
#[derive(Clone)]
struct Asks {
    expected_id: Option<String>,
    hello: Hello,
    pairing: Option<PairingCode>,
    subscribe: Subscribe,
}

impl Asks {
    fn of(config: &ReceiverConfig) -> Asks {
        Asks {
            expected_id: match &config.target {
                Target::Manual(_) => None,
                Target::Discovered { id, .. } => Some(id.clone()),
            },
            hello: Hello {
                protocol: PROTOCOL_VERSION,
                plugin_version: env!("CARGO_PKG_VERSION").to_owned(),
                id: config.id.clone(),
                name: config.name.clone(),
                codecs: if config.video {
                    decodable()
                } else {
                    // Every codec a sender may send, so it admits an
                    // audio-only receiver whatever it sends; video is never
                    // decoded.
                    vec![Codec::Hevc, Codec::H264, Codec::Jpeg]
                },
                auth: if config.pairing.is_some() {
                    Auth::Paired
                } else {
                    Auth::Open
                },
            },
            pairing: config.pairing,
            subscribe: Subscribe {
                video: config.video,
                tracks: config.audio.subscription(),
            },
        }
    }
}

/// A connection through its handshake and first clock exchange, ready to
/// stream.
struct Handshaken {
    socket: TcpStream,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    liveness: Arc<Liveness>,
    sender: Hello,
    encrypted: bool,
    /// The first clock exchange, timed when its Pong was read.
    first: Exchange,
    /// The latest StreamInfo read before that Pong.
    info: Option<StreamInfo>,
    /// What a path on standby read before the session over it started, in
    /// order: read again first, from where the session before stopped.
    replay: Vec<Message>,
}

/// Hello, pairing, subscription and one clock exchange. It changes nothing
/// of the receiver's, so a path can be tried this far beside a session
/// that is streaming.
fn handshake(asks: &Asks, stream: TcpStream) -> Result<Handshaken, Ended> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    crate::util::keepalive(&stream)?;
    let mut socket = stream;
    let ours = &asks.hello;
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
    if asks.expected_id.as_ref().is_some_and(|id| *id != sender.id) {
        return Err(Ended::WrongSender);
    }
    let encrypted = sender.auth == Auth::Paired;
    let liveness = Arc::new(Liveness::default());
    let watched = |socket: &TcpStream| -> io::Result<BufReader<Watched<TcpStream>>> {
        Ok(watch(socket.try_clone()?, &liveness))
    };
    let (mut reader, mut writer): (Box<dyn Read + Send>, Box<dyn Write + Send>) = match (
        &asks.pairing,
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
        (None, false) => (Box::new(watched(&socket)?), Box::new(socket.try_clone()?)),
        (Some(code), true) => {
            let prologue = crate::util::prologue(ours, &sender);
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
                Box::new(session.reader(watched(&socket)?)),
                Box::new(session.writer(socket.try_clone()?)),
            )
        }
    };
    // What this receiver wants, before the Ping that registers it with the
    // sender, so nothing else is ever queued for it. Only when it wants less
    // than everything, and only to a sender that understands.
    let subscribe = asks.subscribe;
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
        reader,
        writer,
        liveness,
        sender,
        encrypted,
        first,
        info,
        replay: Vec::new(),
    })
}

/// Streams over a connection until it ends. Returns the path to go on
/// over if its watcher found one that answered while this one was quiet.
fn stream(
    shared: &Arc<Shared>,
    conn: Handshaken,
    route: Route,
    generation: u64,
    decoders: &Decoders,
    report: &mut impl FnMut(Status),
) -> Result<Option<Handover>, Ended> {
    let Handshaken {
        socket,
        mut reader,
        mut writer,
        liveness,
        sender,
        encrypted,
        first,
        info,
        replay,
    } = conn;
    let addr = route.addr;
    *lock(&shared.clock) = sender_clock(&sender.id);
    if let Some(info) = info {
        shared.set_stream_info(info);
    }
    record_first_exchange(shared, first);
    if route.moved_from.is_some() {
        reader = Box::new(Resume::new(shared.clone(), replay, reader));
    }
    let subscribed = sender.codecs.contains(&Codec::Subscribe);
    let reports = sender.codecs.contains(&Codec::Reports);
    // The sender answers a ping every PING_INTERVAL ahead of its media, so
    // silence this long means it hung with the connection still open:
    // end it and reconnect rather than show "Connected" forever.
    socket.set_read_timeout(Some(SILENCE_TIMEOUT))?;
    log::info!(
        "{}: connected to '{}' at {addr} ({})",
        shared.config.name,
        sender.name,
        describe_link(route.link)
    );
    report(Status::Connected {
        addr,
        link: route.link,
        blocked_cable: route.blocked_cable,
        sender: sender.name.clone(),
        codec: sender.codecs.first().cloned().unwrap_or(Codec::Jpeg),
        encrypted,
        unwanted_video: !shared.config.video && !subscribed,
        // Senders before the capability may lack video too; they are
        // waited for.
        sends_video: !sender.codecs.contains(&Codec::NoVideo),
        failed_over: route.failed_over,
        moved_from: route.moved_from,
    });

    let session_done = Arc::new(AtomicBool::new(false));
    // The report period starts with the media.
    lock(&shared.stats).report(clock::now());
    let pinger = {
        let done = session_done.clone();
        let shared = shared.clone();
        let liveness = liveness.clone();
        spawn("teleport-ping", move || {
            while !done.load(Ordering::Acquire) {
                // A probe for the watcher is a ping alone.
                let probe = liveness.wait_to_ping(&done, PING_INTERVAL);
                if shared.keyframe_wanted.swap(false, Ordering::Relaxed)
                    && proto::write_message(&mut writer, &Message::KeyframeRequest).is_err()
                {
                    return;
                }
                let t1 = clock::now();
                liveness.ping_sent(t1);
                let ping = Message::Ping(Ping { t1 });
                if done.load(Ordering::Acquire) || proto::write_message(&mut writer, &ping).is_err()
                {
                    return;
                }
                if reports && !probe {
                    let report = lock(&shared.stats).report(clock::now());
                    if proto::write_message(&mut writer, &Message::ReceiverReport(report)).is_err()
                    {
                        return;
                    }
                }
            }
        })?
    };
    let moved = Arc::new(Mutex::new(None));
    let watcher = match socket.try_clone() {
        Ok(clone) => {
            let watch = Watch {
                shared: shared.clone(),
                liveness: liveness.clone(),
                done: session_done.clone(),
                addr,
                link: route.link,
                socket: clone,
                moved: moved.clone(),
            };
            spawn("teleport-watch", move || {
                // A panic costs the failover of this connection, not the
                // connection (docs/DESIGN.md D7).
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| watch_path(&watch)))
                    .is_err()
                {
                    log::error!(
                        "{}: the path watcher stopped after a panic",
                        watch.shared.config.name
                    );
                }
            })
            .inspect_err(|e| log::warn!("{}: cannot watch the path: {e}", shared.config.name))
            .ok()
        }
        Err(_) => None,
    };
    let result = read_media(shared, &mut reader, generation, decoders, &liveness);
    session_done.store(true, Ordering::Release);
    hang_up(&socket);
    let _ = pinger.join();
    if let Some(watcher) = watcher {
        let _ = watcher.join();
    }
    if let Some(next) = lock(&moved).take() {
        return Ok(Some(next));
    }
    result?;
    Ok(None)
}

/// Whether a streaming connection has gone quiet, from what its reader and
/// pinger note, for its watcher.
#[derive(Default)]
struct Liveness {
    /// Since when (local clock) the reader waits in a read that has not
    /// returned; 0 while it is not waiting.
    waiting_since: AtomicU64,
    /// When video or audio last arrived (local clock).
    media_ns: AtomicU64,
    /// When the pings not answered yet were sent, oldest first.
    pings: Mutex<VecDeque<u64>>,
    /// The watcher wants a ping now; the pinger waits on `probed`.
    probe: Mutex<bool>,
    probed: Condvar,
}

/// Unanswered pings kept: the oldest is the one that counts.
const MAX_UNANSWERED: usize = 32;

impl Liveness {
    fn media(&self, now: u64) {
        self.media_ns.store(now, Ordering::Relaxed);
    }

    fn ping_sent(&self, t1: u64) {
        let mut pings = lock(&self.pings);
        if pings.len() < MAX_UNANSWERED {
            pings.push_back(t1);
        }
    }

    /// The pong for the ping sent at `t1` arrived; it answers every ping
    /// before it too.
    fn ponged(&self, t1: u64) {
        lock(&self.pings).retain(|&sent| sent > t1);
    }

    /// Waits until the next ping is due: `interval` from now, or sooner if
    /// the watcher asks for one. Returns early once `done`. Whether it was
    /// asked.
    fn wait_to_ping(&self, done: &AtomicBool, interval: Duration) -> bool {
        let deadline = Instant::now() + interval;
        let mut asked = lock(&self.probe);
        loop {
            if std::mem::take(&mut *asked) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline || done.load(Ordering::Acquire) {
                return false;
            }
            // `done` is not signalled here: look again every 50 ms.
            asked = self
                .probed
                .wait_timeout(asked, (deadline - now).min(Duration::from_millis(50)))
                .map_or_else(|poisoned| poisoned.into_inner().0, |(guard, _)| guard);
        }
    }

    /// Asks for a ping now if the connection has carried media lately, has
    /// had nothing for [`PROBE_AFTER`], and has no ping out: so a path that
    /// died is known to have before [`FAILOVER_QUIET`], whenever the
    /// regular ping falls.
    fn probe_if_quiet(&self, now: u64) {
        let since = self.waiting_since.load(Ordering::Acquire);
        let media = self.media_ns.load(Ordering::Relaxed);
        if since == 0
            || now.saturating_sub(since) < PROBE_AFTER.as_nanos() as u64
            || now.saturating_sub(media) > MEDIA_RECENT.as_nanos() as u64
            || !lock(&self.pings).is_empty()
        {
            return;
        }
        *lock(&self.probe) = true;
        self.probed.notify_all();
    }

    /// How long the connection has been quiet at `now`: how long its
    /// reader has waited with nothing arriving, once a ping has gone
    /// unanswered for [`PONG_LATE`]; zero before. Time the reader spends
    /// elsewhere (waiting for a decoder) is not quiet: whatever arrived
    /// meanwhile is read at once when it reads again.
    fn quiet(&self, now: u64) -> Duration {
        let since = self.waiting_since.load(Ordering::Acquire);
        let overdue = lock(&self.pings)
            .front()
            .is_some_and(|&sent| now.saturating_sub(sent) >= PONG_LATE.as_nanos() as u64);
        if since == 0 || !overdue {
            return Duration::ZERO;
        }
        Duration::from_nanos(now.saturating_sub(since))
    }
}

/// The socket as a session reads it, below any decryption: watched, then
/// buffered above the watch, which so sees only reads that reach the
/// kernel. A message's header, fixed fields and first data (or a Noise
/// length and the start of its message), or several small messages, take
/// one read. The buffer is small because a read at least its size into it
/// while empty goes past it: the rest of a large payload lands in the
/// payload's own buffer, copied once.
fn watch<R: Read>(socket: R, liveness: &Arc<Liveness>) -> BufReader<Watched<R>> {
    BufReader::with_capacity(
        READ_BUFFER,
        Watched {
            inner: socket,
            liveness: liveness.clone(),
        },
    )
}

/// A socket that notes in its [`Liveness`] while a read waits. Below any
/// decryption, so every byte counts, and below the read buffer, so only a
/// read that reaches the kernel waits.
struct Watched<R> {
    inner: R,
    liveness: Arc<Liveness>,
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.liveness
            .waiting_since
            .store(clock::now().max(1), Ordering::Release);
        let read = self.inner.read(buf);
        self.liveness.waiting_since.store(0, Ordering::Release);
        read
    }
}

/// What the watcher of a streaming connection works with.
struct Watch {
    shared: Arc<Shared>,
    liveness: Arc<Liveness>,
    /// Set when the session ends.
    done: Arc<AtomicBool>,
    addr: SocketAddr,
    link: Link,
    /// The connection's socket, shut down to end the session when another
    /// path takes over.
    socket: TcpStream,
    /// Where the path that takes over goes.
    moved: Arc<Mutex<Option<Handover>>>,
}

/// Watches a streaming connection (docs/DESIGN.md §5). Once it has been
/// quiet for [`FAILOVER_QUIET`], tries the sender's other addresses beside
/// it, each through its handshake. The first through while this
/// connection is still quiet takes over: it goes to `moved` and this
/// connection is shut down, which ends its session. If this connection
/// delivers again first, the tries are dropped with whatever they
/// connected. A sender with no other address is left to
/// [`SILENCE_TIMEOUT`], as before.
fn watch_path(w: &Watch) {
    let name = &w.shared.config.name;
    let mut trying: Option<Attempt> = None;
    let mut next_try = Instant::now();
    // Whether this quiet spell was logged.
    let mut told = false;
    let mut asks = None;
    let mut better = Upgrade {
        next: Instant::now() + UPGRADE_EVERY,
        attempt: None,
        standby: None,
    };
    while !w.done.load(Ordering::Acquire) {
        let tried = match &trying {
            Some(attempt) => attempt.next(WATCH_TICK),
            None => {
                sleep_unless(&w.done, WATCH_TICK);
                Tried::Waiting
            }
        };
        let now = clock::now();
        w.liveness.probe_if_quiet(now);
        let quiet = w.liveness.quiet(now);
        if quiet < FAILOVER_QUIET {
            if trying.take().is_some() {
                log::info!(
                    "{name}: {} delivers again; stopped trying other paths",
                    w.addr
                );
            }
            told = false;
            let asks = asks.get_or_insert_with(|| Asks::of(&w.shared.config));
            if let Some(next) = move_up(w, &mut better, asks) {
                if w.done.load(Ordering::Acquire) {
                    return;
                }
                *lock(&w.moved) = Some(next);
                hang_up(&w.socket);
                return;
            }
            continue;
        }
        match tried {
            Tried::Waiting => {}
            Tried::Failed => {
                trying = None;
                log::info!("{name}: no other path to the sender answered");
            }
            Tried::Answered(answer) => {
                if w.done.load(Ordering::Acquire) {
                    return;
                }
                log::info!(
                    "{name}: nothing from {} ({}) for {} ms; moving to {} ({})",
                    w.addr,
                    describe_link(w.link),
                    quiet.as_millis(),
                    answer.addr,
                    describe_link(answer.link)
                );
                *lock(&w.moved) = Some(Handover {
                    conn: answer.conn,
                    route: Route {
                        addr: answer.addr,
                        link: answer.link,
                        blocked_cable: None,
                        failed_over: Some(w.link),
                        moved_from: None,
                    },
                });
                hang_up(&w.socket);
                return;
            }
        }
        if trying.is_none() && Instant::now() >= next_try {
            next_try = Instant::now() + FAILOVER_RETRY;
            let others: Vec<SocketAddr> = reachable(&w.shared, resolve(&w.shared))
                .into_iter()
                .filter(|addr| *addr != w.addr)
                .collect();
            if others.is_empty() {
                continue;
            }
            if !told {
                told = true;
                log::info!(
                    "{name}: nothing from {} for {} ms; trying the sender's other {} address(es)",
                    w.addr,
                    quiet.as_millis(),
                    others.len()
                );
            }
            let asks = asks.get_or_insert_with(|| Asks::of(&w.shared.config));
            trying = Some(Attempt::start(asks, &others, w.shared.config.bind, None));
        }
    }
}

/// A working connection's search for a better path to move to.
struct Upgrade {
    /// When the sender's other addresses are next tried.
    next: Instant,
    attempt: Option<Attempt>,
    standby: Option<Standby>,
}

/// Coming back (docs/DESIGN.md §5): while the connection is on a path whose
/// medium ranks below wired, tries the sender's other addresses every
/// [`UPGRADE_EVERY`], going through the handshake only with those over a
/// better-ranked local link. One that answers streams beside this
/// connection as a [`Standby`] for [`STANDBY_SETTLE`], then is handed over
/// with what it read. Returns it then; the caller ends this connection.
fn move_up(w: &Watch, up: &mut Upgrade, asks: &Asks) -> Option<Handover> {
    let name = &w.shared.config.name;
    if let Some(standby) = &mut up.standby {
        if standby.ready() {
            // The reader stops at its next message, a frame or so away:
            // the sooner this connection ends, the less of the stream both
            // read.
            standby.hand_over();
            let deadline = Instant::now() + WATCH_TICK;
            while !standby.handed() && !standby.dead() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        if standby.dead() {
            log::info!(
                "{name}: {} ({}) stopped answering; staying on {}",
                standby.addr,
                describe_link(standby.link),
                w.addr
            );
            up.standby = None;
            up.next = Instant::now() + UPGRADE_EVERY;
            return None;
        }
        if standby.handed() {
            up.next = Instant::now() + UPGRADE_EVERY;
            let standby = up.standby.take()?;
            let (addr, link) = (standby.addr, standby.link);
            let conn = standby.into_handshaken()?;
            log::info!(
                "{name}: moving from {} ({}) to {addr} ({}), a better path",
                w.addr,
                describe_link(w.link),
                describe_link(link)
            );
            return Some(Handover {
                conn,
                route: Route {
                    addr,
                    link,
                    blocked_cable: None,
                    failed_over: None,
                    moved_from: Some(w.link),
                },
            });
        }
        return None;
    }
    if let Some(attempt) = &up.attempt {
        match attempt.next(Duration::ZERO) {
            Tried::Waiting => {}
            Tried::Failed => {
                up.attempt = None;
                up.next = Instant::now() + UPGRADE_EVERY;
            }
            Tried::Answered(answer) => {
                up.attempt = None;
                log::info!(
                    "{name}: {} ({}) answers; streaming over it beside {} ({}) before moving to it",
                    answer.addr,
                    describe_link(answer.link),
                    w.addr,
                    describe_link(w.link)
                );
                match Standby::start(&w.shared, *answer) {
                    Ok(standby) => up.standby = Some(standby),
                    Err(e) => {
                        log::warn!("{name}: cannot stream over the better path: {e}");
                        up.next = Instant::now() + UPGRADE_EVERY;
                    }
                }
            }
        }
        return None;
    }
    if Instant::now() < up.next || medium_rank(w.link.medium) == 0 {
        return None;
    }
    up.next = Instant::now() + UPGRADE_EVERY;
    let others: Vec<SocketAddr> = reachable(&w.shared, resolve(&w.shared))
        .into_iter()
        .filter(|addr| *addr != w.addr)
        .collect();
    if !others.is_empty() {
        up.attempt = Some(Attempt::start(
            asks,
            &others,
            w.shared.config.bind,
            Some(w.link),
        ));
    }
    None
}

/// A better path streaming beside the connection in use, until the
/// receiver moves to it: a thread reads it and keeps the last
/// [`STANDBY_KEEP`] of media, another pings it so the sender keeps it and
/// its pongs feed the clock estimate. Asked to hand over, the reader stops
/// at the next message. Dropping it closes the connection.
struct Standby {
    addr: SocketAddr,
    link: Link,
    started: Instant,
    socket: TcpStream,
    liveness: Arc<Liveness>,
    sender: Hello,
    encrypted: bool,
    first: Exchange,
    state: Arc<StandbyState>,
    reader: Option<JoinHandle<Option<Box<dyn Read + Send>>>>,
    pinger: Option<JoinHandle<Option<Box<dyn Write + Send>>>>,
}

#[derive(Default)]
struct StandbyState {
    /// The reader stops at the next message and hands itself over.
    hand_over: AtomicBool,
    /// Set once it has.
    handed: AtomicBool,
    /// The connection ended.
    dead: AtomicBool,
    /// The pinger stops.
    quiet: AtomicBool,
    kept: Mutex<Kept>,
}

/// Media a standby path read lately, as [`STANDBY_KEEP`] says.
#[derive(Default)]
struct Kept {
    messages: VecDeque<KeptMessage>,
    bytes: usize,
    info: Option<StreamInfo>,
}

struct KeptMessage {
    at: Instant,
    /// A frame that decodes alone begins here: a JPEG frame's first part,
    /// a whole JPEG, an H.264/HEVC keyframe.
    start: bool,
    message: Message,
}

impl Kept {
    fn keep(&mut self, message: Message, now: Instant) {
        let start = match &message {
            Message::Video(v) => v.keyframe,
            Message::VideoPart(p) => p.index == 0,
            _ => false,
        };
        self.bytes += kept_bytes(&message);
        self.messages.push_back(KeptMessage {
            at: now,
            start,
            message,
        });
        let Some(cutoff) = now.checked_sub(STANDBY_KEEP) else {
            return;
        };
        // From the latest start old enough on, so what is kept begins
        // where a frame can be decoded and reaches back that far.
        let from = self
            .messages
            .iter()
            .rposition(|m| m.start && m.at <= cutoff)
            .unwrap_or(0);
        let mut dropped: Vec<KeptMessage> = self.messages.drain(..from).collect();
        // With no start (audio alone), by age.
        while self
            .messages
            .front()
            .is_some_and(|m| !m.start && m.at <= cutoff && matches!(m.message, Message::Audio(_)))
        {
            dropped.extend(self.messages.pop_front());
        }
        for m in dropped {
            self.bytes -= kept_bytes(&m.message);
        }
        if self.bytes > STANDBY_MAX_BYTES {
            self.messages.clear();
            self.bytes = 0;
        }
    }

    /// Whether what is kept can be handed over now: no video, or a start
    /// read lately, so the session that goes on from it decodes little
    /// that the session before showed already.
    fn ready(&self, now: Instant) -> bool {
        let mut video = self.messages.iter().filter(|m| is_video(&m.message));
        video.clone().next().is_none()
            || video.any(|m| m.start && now.duration_since(m.at) <= STANDBY_KEEP)
    }
}

fn kept_bytes(message: &Message) -> usize {
    match message {
        Message::Video(v) => v.data.len() + v.alpha.len(),
        Message::VideoPart(p) => p.data.len(),
        Message::Audio(a) => a.data.len(),
        _ => 0,
    }
}

fn is_video(message: &Message) -> bool {
    matches!(message, Message::Video(_) | Message::VideoPart(_))
}

impl Standby {
    fn start(shared: &Arc<Shared>, answer: Answer) -> io::Result<Standby> {
        let Answer {
            addr, link, conn, ..
        } = answer;
        let Handshaken {
            socket,
            mut reader,
            mut writer,
            liveness,
            sender,
            encrypted,
            first,
            info,
            replay: _,
        } = conn;
        socket.set_read_timeout(Some(SILENCE_TIMEOUT))?;
        let state = Arc::new(StandbyState::default());
        lock(&state.kept).info = info;
        let reading = {
            let (shared, state, liveness) = (shared.clone(), state.clone(), liveness.clone());
            std::thread::Builder::new()
                .name("teleport-standby".into())
                .spawn(move || {
                    // A panic costs the standby path, not the receiver
                    // (docs/DESIGN.md D7).
                    let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        read_standby(&shared, &mut reader, &state, &liveness)
                    }));
                    match read {
                        Ok(true) => {
                            state.handed.store(true, Ordering::Release);
                            Some(reader)
                        }
                        _ => {
                            state.dead.store(true, Ordering::Release);
                            None
                        }
                    }
                })?
        };
        let pinging = {
            let (state, liveness) = (state.clone(), liveness.clone());
            std::thread::Builder::new()
                .name("teleport-standby-ping".into())
                .spawn(move || {
                    let pinged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        while !state.quiet.load(Ordering::Acquire) {
                            sleep_unless(&state.quiet, PING_INTERVAL);
                            if state.quiet.load(Ordering::Acquire) {
                                break;
                            }
                            let t1 = clock::now();
                            liveness.ping_sent(t1);
                            proto::write_message(&mut writer, &Message::Ping(Ping { t1 }))?;
                        }
                        Ok::<_, io::Error>(())
                    }));
                    match pinged {
                        Ok(Ok(())) => Some(writer),
                        _ => {
                            state.dead.store(true, Ordering::Release);
                            None
                        }
                    }
                })
        };
        let pinger = match pinging {
            Ok(pinger) => pinger,
            Err(e) => {
                hang_up(&socket);
                let _ = reading.join();
                return Err(e);
            }
        };
        Ok(Standby {
            addr,
            link,
            started: Instant::now(),
            socket,
            liveness,
            sender,
            encrypted,
            first,
            state,
            reader: Some(reading),
            pinger: Some(pinger),
        })
    }

    fn dead(&self) -> bool {
        self.state.dead.load(Ordering::Acquire)
    }

    fn handed(&self) -> bool {
        self.state.handed.load(Ordering::Acquire)
    }

    /// Settled, carrying media, and holding a frame to go on from.
    fn ready(&self) -> bool {
        let now = clock::now();
        let media = self.liveness.media_ns.load(Ordering::Relaxed);
        self.started.elapsed() >= STANDBY_SETTLE
            && media != 0
            && now.saturating_sub(media) < STANDBY_KEEP.as_nanos() as u64
            && lock(&self.state.kept).ready(Instant::now())
    }

    fn hand_over(&self) {
        self.state.hand_over.store(true, Ordering::Release);
    }

    /// The connection, ready for a session to go on over it from what it
    /// kept, once [`Self::handed`]; `None` if its pinger failed meanwhile.
    fn into_handshaken(mut self) -> Option<Handshaken> {
        self.state.quiet.store(true, Ordering::Release);
        let reader = self.reader.take()?.join().ok()??;
        let writer = self.pinger.take()?.join().ok()??;
        let socket = self.socket.try_clone().ok()?;
        let kept = std::mem::take(&mut *lock(&self.state.kept));
        Some(Handshaken {
            socket,
            reader,
            writer,
            liveness: self.liveness.clone(),
            sender: self.sender.clone(),
            encrypted: self.encrypted,
            first: self.first,
            info: kept.info,
            replay: kept.messages.into_iter().map(|m| m.message).collect(),
        })
    }
}

impl Drop for Standby {
    fn drop(&mut self) {
        self.state.quiet.store(true, Ordering::Release);
        if self.reader.is_some() {
            // Not handed over: close it, which ends the reader.
            hang_up(&self.socket);
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(pinger) = self.pinger.take() {
            let _ = pinger.join();
        }
    }
}

/// Reads a standby path until asked to hand over (true) or it ends.
fn read_standby(
    shared: &Shared,
    reader: &mut Box<dyn Read + Send>,
    state: &StandbyState,
    liveness: &Liveness,
) -> bool {
    loop {
        if state.hand_over.load(Ordering::Acquire) {
            return true;
        }
        let message = match proto::read_message(reader) {
            Ok(Some(message)) => message,
            Ok(None) | Err(_) => return false,
        };
        let now = Instant::now();
        match message {
            Message::Pong(pong) => {
                liveness.ponged(pong.t1);
                // The same sender's clock: one more path's exchanges.
                let estimate = lock(&shared.clock).clone();
                lock(&estimate).add(exchange(pong));
            }
            Message::StreamInfo(info) => lock(&state.kept).info = Some(info),
            Message::Bye(_) => return false,
            message @ (Message::Video(_) | Message::VideoPart(_) | Message::Audio(_)) => {
                liveness.media(clock::now());
                lock(&state.kept).keep(message, now);
            }
            _ => {}
        }
    }
}

/// The stream of a session that moved to a better path: what the standby
/// path kept, then the rest as it arrives, without what the session before
/// handed the sink already, so the decoders spend no time on it. Video at or
/// before the last frame shown is left out (JPEG) or decoded and not shown
/// (H.264/HEVC, from the first keyframe on, as later frames need it); so is
/// audio at or before the last packet played. Once a newer frame passes,
/// the rest is read as it comes.
struct Resume<R> {
    inner: R,
    shared: Arc<Shared>,
    codec: Codec,
    /// One message, re-encoded, being read out.
    pending: io::Cursor<Vec<u8>>,
    keyframe_seen: bool,
    caught_up: bool,
}

impl<R: Read> Resume<R> {
    fn new(
        shared: Arc<Shared>,
        kept: Vec<Message>,
        inner: R,
    ) -> Resume<io::Chain<io::Cursor<Vec<u8>>, R>> {
        let codec = lock(&shared.stream).codec;
        let mut bytes = Vec::new();
        for message in &kept {
            let _ = proto::encode(message, &mut bytes);
        }
        Resume {
            inner: io::Cursor::new(bytes).chain(inner),
            shared,
            codec,
            pending: io::Cursor::new(Vec::new()),
            keyframe_seen: false,
            caught_up: false,
        }
    }

    /// The message as the session should read it, or `None` to leave it
    /// out.
    fn resume(&mut self, mut message: Message) -> Option<Message> {
        let shown = self.shared.shown_ns.load(Ordering::Relaxed);
        let heard = self.shared.heard_ns.load(Ordering::Relaxed);
        let video = self.shared.config.video;
        match &mut message {
            Message::Audio(a) => {
                if at_or_before(a.timestamp_ns, heard) {
                    return None;
                }
                self.caught_up |= !video;
            }
            Message::Video(v) if matches!(self.codec, Codec::H264 | Codec::Hevc) => {
                self.keyframe_seen |= v.keyframe;
                if !self.keyframe_seen {
                    return None;
                }
                if at_or_before(v.timestamp_ns, shown) {
                    v.catch_up = true;
                } else {
                    self.caught_up = true;
                }
            }
            Message::Video(Video { timestamp_ns, .. })
            | Message::VideoPart(VideoPart { timestamp_ns, .. }) => {
                if at_or_before(*timestamp_ns, shown) {
                    return None;
                }
                self.caught_up = true;
            }
            _ => {}
        }
        Some(message)
    }
}

impl<R: Read> Read for Resume<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.pending.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            if self.caught_up {
                return self.inner.read(buf);
            }
            let Some(message) = proto::read_message(&mut self.inner).map_err(read_error)? else {
                return Ok(0);
            };
            if let Some(message) = self.resume(message) {
                let mut bytes = Vec::new();
                proto::encode(&message, &mut bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
                self.pending = io::Cursor::new(bytes);
            }
        }
    }
}

/// The sender's other addresses being tried beside a quiet connection:
/// each connects and runs the handshake on a thread of its own, and the
/// first through is taken (any path beats a dead one, so there is no
/// [`RACE_GRACE`]). Dropping it ends the tries: the sockets that connected
/// are shut down, so a handshake waiting on one returns at once.
struct Attempt {
    answers: Rx<Answer>,
    cancel: Arc<AtomicBool>,
    /// Each try's socket once connected, by candidate.
    sockets: Arc<Mutex<Vec<Option<TcpStream>>>>,
}

/// A path that answered, through its handshake.
struct Answer {
    index: usize,
    addr: SocketAddr,
    link: Link,
    conn: Handshaken,
}

enum Tried {
    Waiting,
    /// Every path failed.
    Failed,
    Answered(Box<Answer>),
}

impl Attempt {
    /// With `better_than`, only paths over a local link whose medium ranks
    /// better go on to the handshake; the others are closed once connected,
    /// before the sender hears anything.
    fn start(
        asks: &Asks,
        candidates: &[SocketAddr],
        bind: Option<IpAddr>,
        better_than: Option<Link>,
    ) -> Attempt {
        let (tx, answers) = bounded(candidates.len().max(1));
        let cancel = Arc::new(AtomicBool::new(false));
        let sockets = Arc::new(Mutex::new(
            (0..candidates.len()).map(|_| None).collect::<Vec<_>>(),
        ));
        for (index, &addr) in candidates.iter().enumerate() {
            let (tx, cancel, sockets, asks) =
                (tx.clone(), cancel.clone(), sockets.clone(), asks.clone());
            // As in `race`, a try holds nothing of the receiver's and ends
            // within CONNECT_TIMEOUT of being dropped, so it is not joined.
            // It does not log: it may outlive the receiver by that much.
            let spawned = spawn("teleport-try", move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Some(answer) =
                        try_path(index, addr, bind, better_than, &asks, &cancel, &sockets)
                    {
                        let _ = tx.send(answer);
                    }
                }));
            });
            if let Err(e) = spawned {
                log::warn!("cannot try {addr}: {e}");
            }
        }
        Attempt {
            answers,
            cancel,
            sockets,
        }
    }

    /// Waits up to `wait` for a path to answer.
    fn next(&self, wait: Duration) -> Tried {
        match self.answers.recv_timeout(wait) {
            Ok(answer) => {
                // Taken: no longer this attempt's to shut down.
                if let Some(socket) = lock(&self.sockets).get_mut(answer.index) {
                    socket.take();
                }
                Tried::Answered(Box::new(answer))
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Tried::Waiting,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Tried::Failed,
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        for socket in lock(&self.sockets).iter().flatten() {
            hang_up(socket);
        }
    }
}

/// Connects to `addr` and runs the handshake, unless cancelled meanwhile.
fn try_path(
    index: usize,
    addr: SocketAddr,
    bind: Option<IpAddr>,
    better_than: Option<Link>,
    asks: &Asks,
    cancel: &AtomicBool,
    sockets: &Mutex<Vec<Option<TcpStream>>>,
) -> Option<Answer> {
    let stream = connect(addr, bind).ok()?;
    let link = stream
        .local_addr()
        .map_or(Link::UNKNOWN, |local| netinfo::link_of(local.ip()));
    if better_than.is_some_and(|than| medium_rank(link.medium) >= medium_rank(than.medium)) {
        return None;
    }
    {
        // Under the lock the canceller shuts sockets down with: either this
        // one is shut down with them, or it sees the cancel.
        let mut sockets = lock(sockets);
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        *sockets.get_mut(index)? = Some(stream.try_clone().ok()?);
    }
    let conn = handshake(asks, stream).ok()?;
    Some(Answer {
        index,
        addr,
        link,
        conn,
    })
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
    lock(&estimate).add(exchange);
    let mut own = lock(&shared.own_clock);
    own.add(exchange);
    let rtt = own.rtt_ns();
    drop(own);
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
    stream: &mut dyn Read,
    generation: u64,
    decoders: &Decoders,
    liveness: &Liveness,
) -> io::Result<()> {
    let mut parts = shared.config.video.then(|| Parts::new(shared, generation));
    let result = read_messages(
        shared,
        stream,
        generation,
        decoders,
        parts.as_mut(),
        liveness,
    );
    if let Some(parts) = parts {
        parts.finish(shared);
    }
    result
}

fn read_messages(
    shared: &Arc<Shared>,
    stream: &mut dyn Read,
    generation: u64,
    decoders: &Decoders,
    mut parts: Option<&mut Parts>,
    liveness: &Liveness,
) -> io::Result<()> {
    let mut last_log = clock::now();
    // H.264/HEVC after a drop: later frames reference the dropped one, so
    // drop until the next keyframe.
    let mut skip_to_keyframe = false;
    // The handshake may already have described the stream.
    if shared.config.video {
        warm_up_decoder(shared, decoders, generation);
    }
    loop {
        let message = match proto::read_message(stream).map_err(read_error)? {
            Some(message) => message,
            None => return Ok(()),
        };
        if matches!(
            message,
            Message::Video(_) | Message::VideoPart(_) | Message::Audio(_)
        ) {
            liveness.media(clock::now());
        }
        match message {
            Message::StreamInfo(info) => {
                shared.set_stream_info(info);
                if shared.config.video {
                    warm_up_decoder(shared, decoders, generation);
                }
            }
            // From an older sender that sends everything.
            Message::Video(_) | Message::VideoPart(_) if !shared.config.video => {}
            Message::Video(video) => {
                let arrived = clock::now();
                if !video.catch_up {
                    shared.arrived(arrived, video.timestamp_ns, video.data.len());
                }
                let (codec, extradata) = {
                    let stream = lock(&shared.stream);
                    (stream.codec, stream.extradata.clone())
                };
                let decoder = match codec {
                    Codec::Jpeg => &decoders.jpeg,
                    Codec::H264 | Codec::Hevc => &decoders.stream,
                    Codec::JpegStrips
                    | Codec::Subscribe
                    | Codec::Reports
                    | Codec::NoVideo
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
                }
            }
            Message::Audio(audio) => {
                let available = lock(&shared.stream).audio_tracks;
                if shared.config.audio.playing(available) != Some(audio.track)
                    || shared.shown_before(generation, audio.timestamp_ns, true)
                {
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
                    shared.heard_ns.store(audio.timestamp_ns, Ordering::Relaxed);
                }
            }
            Message::Pong(pong) => {
                liveness.ponged(pong.t1);
                record_pong(shared, pong);
            }
            Message::SenderStats(stats) => lock(&shared.stats).sender = Some(stats),
            Message::Bye(bye) => {
                return Err(io::Error::other(format!("sender left: {:?}", bye.reason)));
            }
            Message::Hello(_)
            | Message::Ping(_)
            | Message::KeyframeRequest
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
        proto::ReadError::Io(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            io::Error::new(io::ErrorKind::TimedOut, "the sender stopped answering")
        }
        proto::ReadError::Io(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

/// Decodes JPEG frames in arrival order and shows each as soon as it is done.
fn decode_worker(shared: &Shared, jobs: &Rx<Job>) {
    let mut decoder = match media::jpeg::Decoder::new() {
        Ok(decoder) => decoder,
        Err(e) => {
            log::error!("JPEG decoder unavailable: {e}");
            return;
        }
    };
    // The sink returns a reusable buffer after each handoff.
    let mut frame = OwnedFrame::new();
    for job in jobs.iter() {
        if job.generation != shared.generation.load(Ordering::Acquire)
            || shared.skip_late(&job, jobs)
        {
            continue;
        }
        let started = Instant::now();
        // A panic costs the frame, not the receiver (docs/DESIGN.md D7).
        let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decoder.decode(&job.data, &mut frame)?;
            // Bad alpha costs the transparency, not the frame.
            if !job.alpha.is_empty()
                && let Err(e) = decoder.decode_alpha(&job.alpha, &mut frame)
            {
                shared
                    .decode_errors
                    .hit(format_args!("{}: alpha: {e}", shared.config.name));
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
        let decode_ns = started.elapsed().as_nanos() as u64;
        match decoded {
            Ok(()) => {
                shared.decode_errors.clear(&shared.config.name);
                shared.present_jpeg(job.meta(), decode_ns, &mut frame);
            }
            Err(e) => {
                shared
                    .decode_errors
                    .hit(format_args!("{}: {e}", shared.config.name));
                shared.present(job.meta(), decode_ns, None);
            }
        }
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
    codecs
}

/// Frame buffers for JPEG frames in parts: one can finish decoding while
/// the next arrives. A frame that starts while both decode is dropped.
const PART_FRAMES: usize = 2;

/// JPEG frames arriving in parts, on the connection thread: each part goes
/// to its strip's decoder at once, and the decode thread that finishes a
/// frame shows it.
struct Parts {
    decoder: Option<PartDecoder>,
    /// Frame buffers not decoding.
    free: (Tx<OwnedFrame>, Rx<OwnedFrame>),
    /// The frame whose parts are arriving.
    current: Option<Incoming>,
    /// The last frame whose parts all arrived, by timestamp, while it may
    /// still be decoding: given up if it is late once the next one has
    /// arrived too, as a late whole frame is when a newer one waits.
    previous: Option<(u64, Canceller)>,
    /// The frame whose bytes are being counted.
    tally: Option<Tally>,
    generation: u64,
}

/// A frame arriving in parts, for the stats.
struct Tally {
    timestamp_ns: u64,
    /// Bytes of its first part and of every part since.
    first_bytes: usize,
    bytes: usize,
    /// When its first part arrived.
    first_at: u64,
}

struct Incoming {
    timestamp_ns: u64,
    frame: PartedFrame,
    /// When its last part arrived, for the stats.
    arrived: Arc<AtomicU64>,
}

impl Parts {
    fn new(shared: &Shared, generation: u64) -> Parts {
        let decoder = PartDecoder::new()
            .inspect_err(|e| {
                log::error!(
                    "{}: JPEG decoder for parts unavailable: {e}",
                    shared.config.name
                )
            })
            .ok();
        let free = bounded(PART_FRAMES);
        for _ in 0..PART_FRAMES {
            let _ = free.0.try_send(OwnedFrame::new());
        }
        Parts {
            decoder,
            free,
            current: None,
            previous: None,
            tally: None,
            generation,
        }
    }

    fn add(&mut self, shared: &Arc<Shared>, part: VideoPart) {
        let now = clock::now();
        match &mut self.tally {
            Some(tally) if tally.timestamp_ns == part.timestamp_ns => {
                tally.bytes += part.data.len();
            }
            tally => {
                *tally = Some(Tally {
                    timestamp_ns: part.timestamp_ns,
                    first_bytes: part.data.len(),
                    bytes: part.data.len(),
                    first_at: now,
                });
                shared.first_part(now, part.timestamp_ns);
            }
        }
        if part.last
            && let Some(tally) = self.tally.take()
        {
            lock(&shared.stats).arrived(now, tally.bytes);
            lock(&shared.stats).train(
                now,
                tally.bytes - tally.first_bytes,
                now.saturating_sub(tally.first_at),
            );
        }
        if part.index == 0 {
            self.start(shared, part, now);
            return;
        }
        // Its frame was dropped at its first part, already counted.
        let Some(incoming) = self.current.as_mut() else {
            return;
        };
        if incoming.timestamp_ns != part.timestamp_ns {
            self.abandon(shared, "a part of another frame arrived before the last");
            return;
        }
        let timestamp_ns = incoming.timestamp_ns;
        if part.last {
            incoming.arrived.store(now, Ordering::Relaxed);
        }
        if let Err(e) = incoming.frame.add(part.index, part.last, part.data) {
            self.abandon(shared, &e.to_string());
            return;
        }
        if part.last {
            let incoming = self.current.take().expect("checked above");
            self.arrived(shared, timestamp_ns, incoming.frame.canceller());
        }
    }

    /// A frame's last part was added: the frame before it, if late and
    /// still decoding, gives way to it.
    fn arrived(&mut self, shared: &Shared, timestamp_ns: u64, frame: Canceller) {
        if let Some((before, canceller)) = self.previous.replace((timestamp_ns, frame))
            && shared.late(before)
            && canceller.cancel()
        {
            shared.dropped_behind(before);
        }
    }

    fn start(&mut self, shared: &Arc<Shared>, part: VideoPart, now: u64) {
        if self.current.is_some() {
            self.abandon(shared, "a frame ended without its last part");
        }
        let (Some(decoder), Ok(frame)) = (self.decoder.as_mut(), self.free.1.try_recv()) else {
            // Both frame buffers are decoding: never wait (docs/DESIGN.md §8).
            shared.dropped_behind(part.timestamp_ns);
            return;
        };
        let meta = Meta {
            generation: self.generation,
            timestamp_ns: part.timestamp_ns,
            arrived: now,
            catch_up: false,
        };
        let arrived = Arc::new(AtomicU64::new(now));
        let done = {
            let (shared, free, arrived) = (shared.clone(), self.free.0.clone(), arrived.clone());
            move |mut frame: OwnedFrame, result: Result<Duration, media::jpeg::Error>| {
                let meta = Meta {
                    arrived: arrived.load(Ordering::Relaxed),
                    ..meta
                };
                // A panic costs the frame, not its buffer (docs/DESIGN.md D7).
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match result {
                    // Counted where it was given up.
                    Err(media::jpeg::Error::Abandoned) => {}
                    Err(e) => {
                        shared
                            .decode_errors
                            .hit(format_args!("{}: {e}", shared.config.name));
                        shared.present(meta, 0, None);
                    }
                    Ok(decode) => {
                        shared.decode_errors.clear(&shared.config.name);
                        shared.present_jpeg(meta, decode.as_nanos() as u64, &mut frame);
                    }
                }));
                let _ = free.try_send(frame);
            }
        };
        let Some(frame) = decoder.start(part.data, part.last, frame, done) else {
            return;
        };
        if part.last {
            self.arrived(shared, part.timestamp_ns, frame.canceller());
        } else {
            self.current = Some(Incoming {
                timestamp_ns: part.timestamp_ns,
                frame,
                arrived,
            });
        }
    }

    /// Gives up the frame whose parts are arriving, and counts it dropped.
    fn abandon(&mut self, shared: &Shared, why: &str) {
        if self.current.take().is_some() {
            lock(&shared.stats).dropped();
            shared.decode_errors.hit(format_args!(
                "{}: incomplete frame: {why}",
                shared.config.name
            ));
        }
    }

    /// Gives up the frame still arriving and waits until no frame is
    /// decoding, so none is shown after the session ends.
    fn finish(mut self, shared: &Shared) {
        self.current = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        for _ in 0..PART_FRAMES {
            let left = deadline.saturating_duration_since(Instant::now());
            if self.free.1.recv_timeout(left).is_err() {
                log::warn!(
                    "{}: a frame in parts never finished decoding",
                    shared.config.name
                );
                return;
            }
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
    reported_hardware: Option<bool>,
}

/// Decodes H.264/HEVC packets in order with one decoder per stream. After an
/// error it drops packets until a keyframe and asks the sender for the
/// current group of pictures.
/// Decodes H.264/HEVC packets in order and shows each picture as soon as it
/// is out.
/// Asks the H.264/HEVC decoder to open for the stream as described, before
/// its first packet: a hardware decoder can take a few hundred milliseconds
/// to open (about 230 ms for NVDEC through VA-API).
fn warm_up_decoder(shared: &Shared, decoders: &Decoders, generation: u64) {
    // A full queue means the decoder is already busy with this stream.
    if let Some(job) = stream_control(shared, generation, Work::WarmUp) {
        let _ = decoders.stream.try_send(job);
    }
}

/// Releases the H.264/HEVC decoder of a connection that ended. Without this
/// an idle receiver keeps it, and a hardware decoder's GPU surfaces, until
/// the next H.264/HEVC stream.
fn close_decoder(shared: &Shared, decoders: &Decoders) {
    if !shared.config.video {
        return;
    }
    let generation = shared.generation.load(Ordering::Acquire);
    // Waits behind the ended stream's queued packets, which the decoder
    // skips; it is gone only if the receiver is stopping.
    if let Some(job) = stream_control(shared, generation, Work::Close) {
        let _ = send_unless_stopped(shared, &decoders.stream, job);
    }
}

/// Waits for room in a decoder's queue, but gives up once the receiver is
/// stopping: OBS's thread is then waiting to join this one.
fn send_unless_stopped(shared: &Shared, decoder: &Tx<Job>, mut job: Job) -> Result<(), Job> {
    loop {
        match decoder.send_timeout(job, Duration::from_millis(50)) {
            Ok(()) => return Ok(()),
            Err(crossbeam_channel::SendTimeoutError::Timeout(back)) => {
                if shared.stop.load(Ordering::Acquire) {
                    return Err(back);
                }
                job = back;
            }
            Err(crossbeam_channel::SendTimeoutError::Disconnected(back)) => return Err(back),
        }
    }
}

/// A job without a picture for the H.264/HEVC decoder; `None` when the
/// stream is not H.264/HEVC.
fn stream_control(shared: &Shared, generation: u64, work: Work) -> Option<Job> {
    let (codec, extradata) = {
        let stream = lock(&shared.stream);
        (stream.codec, stream.extradata.clone())
    };
    matches!(codec, Codec::H264 | Codec::Hevc).then(|| Job {
        generation,
        timestamp_ns: 0,
        arrived: clock::now(),
        codec,
        extradata,
        keyframe: false,
        catch_up: true,
        data: Vec::new(),
        alpha: Vec::new(),
        work,
    })
}

fn stream_decode_worker(shared: &Shared, jobs: &Rx<Job>) {
    let mut open: Option<OpenDecoder> = None;
    let mut awaiting_keyframe = true;
    let mut ask = KeyframeAsk::new();
    // The stream a decoder last failed to open for: retried on its next
    // keyframe, not on every packet.
    let mut failed_open: Option<(u64, Codec, Arc<Vec<u8>>)> = None;
    // The sink returns a reusable buffer after each handoff.
    let mut picture = OwnedFrame::new();
    for job in jobs.iter() {
        if job.work == Work::Close {
            open = None;
            failed_open = None;
            awaiting_keyframe = true;
            continue;
        }
        let mut shown = false;
        // Decoded, but the decoder holds the picture back for now (opening,
        // or a packet with no picture): neither shown nor dropped.
        let mut held = false;
        let mut decode_ns = 0;
        // Jobs from an older connection are neither shown nor counted.
        let current = job.generation == shared.generation.load(Ordering::Acquire);
        if current {
            let reusable = open.as_ref().is_some_and(|o| {
                o.generation == job.generation
                    && o.codec == job.codec
                    && o.extradata == job.extradata
            });
            if job.work == Work::WarmUp {
                if !reusable {
                    // Close the old decoder before opening the next.
                    drop(open.take());
                    awaiting_keyframe = true;
                    open = open_decoder(shared, &job);
                    failed_open = open
                        .is_none()
                        .then(|| (job.generation, job.codec, job.extradata.clone()));
                }
                continue;
            }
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
                let mut out = false;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    o.decoder.decode(&job.data, &mut |decoded| {
                        if job.catch_up {
                            return;
                        }
                        picture.copy_from(decoded);
                        out = true;
                    })
                }));
                decode_ns = started.elapsed().as_nanos() as u64;
                match result {
                    Ok(Ok(count)) => {
                        let hardware = o.decoder.is_hardware();
                        if count > 0 && o.reported_hardware != Some(hardware) {
                            o.reported_hardware = Some(hardware);
                            let how = if hardware { "hardware" } else { "software" };
                            log::info!(
                                "{}: decoding {codec:?} in {how}",
                                shared.config.name,
                                codec = o.codec
                            );
                        }
                        if jobs.is_empty() {
                            shared
                                .stream_started
                                .store(job.generation, Ordering::Release);
                        }
                        shared.decode_errors.clear(&shared.config.name);
                        ask.decoded();
                        shown = out;
                        held = !out;
                    }
                    Ok(Err(e)) => {
                        shared
                            .decode_errors
                            .hit(format_args!("{}: {e}", shared.config.name));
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
        // Later packets reference this one, so it is always decoded; when
        // it is late it is just not shown.
        if current && !held && !shared.skip_late(&job, jobs) {
            shared.present(job.meta(), decode_ns, shown.then_some(&mut picture));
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
        Ok(decoder) => Some(OpenDecoder {
            reported_hardware: None,
            generation: job.generation,
            codec: job.codec,
            extradata: job.extradata.clone(),
            decoder,
        }),
        Err(e) => {
            shared
                .decode_errors
                .hit(format_args!("{}: {e}", shared.config.name));
            None
        }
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

#[cfg(test)]
mod watch_tests {
    use super::*;

    /// A socket that holds `bytes` and counts the reads that reach it,
    /// checking each is noted as waiting.
    struct Socket {
        bytes: io::Cursor<Vec<u8>>,
        liveness: Arc<Liveness>,
        reads: Arc<AtomicU64>,
    }

    impl Read for Socket {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert_ne!(self.liveness.waiting_since.load(Ordering::Acquire), 0);
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.bytes.read(buf)
        }
    }

    #[test]
    fn only_reads_that_reach_the_socket_count_as_waiting() {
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
            data: (0..200_000u32).map(|i| i as u8).collect(),
        });
        let mut messages = vec![pong.clone(); 100];
        messages.extend([audio, video, pong]);
        let mut bytes = Vec::new();
        for message in &messages {
            proto::encode(message, &mut bytes).unwrap();
        }

        let liveness = Arc::new(Liveness::default());
        let reads = Arc::new(AtomicU64::new(0));
        let socket = Socket {
            bytes: io::Cursor::new(bytes),
            liveness: liveness.clone(),
            reads: reads.clone(),
        };
        let mut reader = watch(socket, &liveness);
        for message in &messages {
            assert_eq!(
                proto::read_message(&mut reader).unwrap().as_ref(),
                Some(message)
            );
            assert_eq!(liveness.waiting_since.load(Ordering::Acquire), 0);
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

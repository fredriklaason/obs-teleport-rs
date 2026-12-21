//! A stream that runs for as long as asked: the engine of `--soak` and
//! `--chaos`. One thread pushes video and audio on their schedules the way
//! OBS's video and audio threads do; the sink tallies what arrives into
//! windows without keeping anything per frame for the whole run, so memory
//! stays flat over hours.
//!
//! Every frame's push time and timestamp sit in a ring of [`RING`] slots,
//! keyed by the index stamped on the frame, so the sink can measure
//! latency, clock offset and loss from what it reads off each frame.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use engine::media::encode::{EncodeConfig, VideoEncoder};
use engine::media::{FrameRef, PixelFormat};
use engine::proto::{Codec, ColorInfo, Transfer, VideoInfo};
use engine::{
    Announcer, AudioFrame, Discovery, FrameSink, Receiver, ReceiverConfig, Sender, SenderConfig,
    Status, Target,
};

use crate::audio::{self, Received};
use crate::link::{Faults, Link};
use crate::pattern::{self, Pattern};
use crate::scenario::Scenario;

/// Frames remembered: 16 384 is 4.5 minutes at 60 fps, far longer than any
/// frame takes to arrive.
const RING: usize = 16_384;
/// A frame pushed this many frames before the newest shown one, or this
/// many before the newest pushed one when nothing shows, and not shown is
/// counted lost.
const LOST_BEHIND_SHOWN: u64 = 120;
const LOST_BEHIND_PUSHED: u64 = 600;
/// Frame stamps carry 24 bits, so a run pushes at most this many frames
/// before an index would be read back as an older one.
pub const STAMP_FRAMES: u64 = 1 << 24;

/// `8h`, `30m`, `90s` or plain seconds.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let (number, unit) = match s.char_indices().find(|(_, c)| c.is_ascii_alphabetic()) {
        Some((i, _)) => s.split_at(i),
        None => (s, "s"),
    };
    let n: f64 = number
        .parse()
        .map_err(|_| format!("{s}: expected a duration like 8h, 30m or 60s"))?;
    let seconds = match unit {
        "s" => n,
        "m" => n * 60.0,
        "h" => n * 3600.0,
        _ => return Err(format!("{s}: the unit must be s, m or h")),
    };
    if !(seconds > 0.0 && seconds.is_finite()) {
        return Err(format!("{s}: must be longer than zero"));
    }
    Duration::try_from_secs_f64(seconds).map_err(|_| format!("{s}: duration too large"))
}

/// Resident memory of this process, in bytes.
pub fn rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Some(pages * u64::try_from(page).ok()?)
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: proc_pidinfo fills at most `size` bytes of `info`.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        (got == size).then_some(info.pti_resident_size)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    None
}

/// Bytes this process has allocated and not freed, as its allocator counts
/// them. Resident memory does not fall when memory is freed: the allocator
/// keeps the pages for the next allocation, so it shows the most a run held
/// at once. This falls with every free, and what a leak holds stays in it.
/// Read on macOS and with glibc.
pub fn heap_bytes() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: with no zone named, malloc_zone_statistics sums every
        // zone's counts into `stats`, which is plain data.
        let mut stats: libc::malloc_statistics_t = unsafe { std::mem::zeroed() };
        unsafe { libc::malloc_zone_statistics(std::ptr::null_mut(), &raw mut stats) };
        Some(stats.size_in_use as u64)
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: mallinfo2 has no preconditions; it locks and sums every
        // arena. Large blocks are mapped on their own and counted apart.
        let info = unsafe { libc::mallinfo2() };
        Some((info.uordblks + info.hblkhd) as u64)
    }
    #[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
    None
}

/// CPU time this process has used, user and system, in seconds. Child
/// processes (`--load`) are not counted.
pub fn cpu_seconds() -> Option<f64> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // SAFETY: getrusage fills `usage` and has no other preconditions.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) } != 0 {
            return None;
        }
        let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        Some(seconds(usage.ru_utime) + seconds(usage.ru_stime))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    None
}

pub fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

#[derive(Clone, Copy, Default)]
struct Slot {
    /// Index + 1; 0 for an empty slot.
    key: u64,
    pushed_ns: u64,
    /// The timestamp the frame was pushed with, on the true clock.
    timestamp_ns: u64,
    shown: bool,
    picture: Option<Picture>,
    full_range: bool,
}

/// How long the harness receiver holds its last frame: the plugin's
/// default, so a chaos run shows whether a fault would blank the picture.
pub const RECEIVER_HOLD: Duration = Duration::from_secs(5);

/// What arrived in one window of time.
#[derive(Clone, Debug, Default)]
pub struct Window {
    pub max_audio_age_ms: f64,
    pub wrong_picture: u64,
    pub video_arrivals: Arrivals,
    pub audio_arrivals: Arrivals,
    pub pushed: u64,
    pub shown: u64,
    /// Pushed after the first frame shown and never shown.
    pub lost: u64,
    /// Shown after a later frame of the same connection.
    pub reordered: u64,
    pub repeated: u64,
    pub unreadable: u64,
    /// Shown between a disconnect and the next connect.
    pub shown_disconnected: u64,
    /// Times the receiver blanked the picture: its hold ran out.
    pub cleared: u64,
    pub latency_ms: Vec<f64>,
    pub audio_packets: u64,
    /// Packets missing between two received ones of a connection.
    pub audio_gaps: u64,
    pub audio_damaged: u64,
    pub audio_unreadable: u64,
    pub audio_reordered: u64,
    /// Largest step between consecutive packets' mapped timestamps beyond
    /// their spacing.
    pub audio_max_step_ms: f64,
    /// Mapped minus true capture time: the receiver's clock offset error,
    /// from audio and from video.
    pub audio_offset: Stat,
    pub video_offset: Stat,
}

/// Include the quiet window's boundaries, even when delivery stops entirely.
#[derive(Clone, Debug, Default)]
pub struct Arrivals {
    first: Option<Instant>,
    last: Option<Instant>,
    longest: Duration,
}
impl Arrivals {
    pub fn record(&mut self, at: Instant) {
        self.first.get_or_insert(at);
        if let Some(last) = self.last.replace(at) {
            self.longest = self.longest.max(at.saturating_duration_since(last));
        }
    }
    pub fn worst(&self, start: Instant, end: Instant) -> Duration {
        self.longest
            .max(self.first.unwrap_or(end).saturating_duration_since(start))
            .max(end.saturating_duration_since(self.last.unwrap_or(start)))
    }
}

/// Mean and extremes of a stream of values, in constant space.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stat {
    pub n: u64,
    pub sum: f64,
    pub max_abs: f64,
}

impl Stat {
    pub fn add(&mut self, v: f64) {
        self.n += 1;
        self.sum += v;
        self.max_abs = self.max_abs.max(v.abs());
    }

    pub fn mean(&self) -> Option<f64> {
        (self.n > 0).then(|| self.sum / self.n as f64)
    }
}

#[derive(Default)]
struct SinkState {
    ring: Vec<Slot>,
    /// Next index the loss count looks at.
    lost_cursor: u64,
    newest_pushed: Option<u64>,
    newest_shown: Option<u64>,
    first_shown: Option<u64>,
    connected: bool,
    connections: u64,
    /// Newest index shown on this connection.
    conn_highest: Option<u64>,
    /// Next audio packet expected on this connection, and the previous
    /// one's index and mapped timestamp.
    audio_next: Option<u64>,
    audio_previous: Option<(u64, u64)>,
    window: Window,
    watch: Option<Recovery>,
    status: Option<Status>,
    /// Audio packet `n`'s true capture time is `audio_t0 + offset_ns(n)`.
    audio_t0: u64,
}

/// A queued frame or an isolated audio packet cannot prove recovery.
struct Recovery {
    from: u64,
    max_age_ns: u64,
    video: Option<Instant>,
    audio: Option<Instant>,
    consecutive: u32,
}

impl Recovery {
    fn audio(&mut self, capture: u64, contiguous: bool, age: u64) {
        if age > self.max_age_ns {
            self.consecutive = 0;
            return;
        }
        if self.audio.is_some() || capture < self.from {
            return;
        }
        self.consecutive = if contiguous { self.consecutive + 1 } else { 1 };
        if self.consecutive == 3 {
            self.audio = Some(Instant::now());
        }
    }

    fn complete(&self) -> Option<Instant> {
        Some(self.video?.max(self.audio?))
    }
}

impl SinkState {
    fn slot(&mut self, index: u64) -> &mut Slot {
        &mut self.ring[index as usize % RING]
    }

    /// Counts frames old enough to have arrived and never shown.
    fn count_lost(&mut self) {
        let Some(pushed) = self.newest_pushed else {
            return;
        };
        let by_pushed = pushed.saturating_sub(LOST_BEHIND_PUSHED);
        let by_shown = self
            .newest_shown
            .map_or(0, |s| s.saturating_sub(LOST_BEHIND_SHOWN));
        let until = by_pushed.max(by_shown).min(pushed);
        while self.lost_cursor < until {
            let index = self.lost_cursor;
            self.lost_cursor += 1;
            let slot = *self.slot(index);
            if slot.key == index + 1 && !slot.shown && self.first_shown.is_some_and(|f| index > f) {
                self.window.lost += 1;
            }
        }
    }
}

pub struct LiveSink {
    state: Mutex<SinkState>,
    changed: Condvar,
    pub slow_ms: std::sync::atomic::AtomicU64,
}

impl LiveSink {
    fn new(audio_t0: u64) -> Arc<LiveSink> {
        Arc::new(LiveSink {
            state: Mutex::new(SinkState {
                ring: vec![Slot::default(); RING],
                audio_t0,
                ..SinkState::default()
            }),
            changed: Condvar::new(),
            slow_ms: Default::default(),
        })
    }

    fn pushed(
        &self,
        index: u64,
        pushed_ns: u64,
        timestamp_ns: u64,
        picture: Picture,
        full_range: bool,
    ) {
        let mut s = self.state.lock().unwrap();
        s.count_lost();
        if s.newest_pushed.is_none() {
            s.lost_cursor = index;
        }
        *s.slot(index) = Slot {
            key: index + 1,
            pushed_ns,
            timestamp_ns,
            shown: false,
            picture: Some(picture),
            full_range,
        };
        s.newest_pushed = Some(index);
        s.window.pushed += 1;
    }

    /// The window so far, and a new one started.
    pub fn take_window(&self) -> Window {
        let mut s = self.state.lock().unwrap();
        s.count_lost();
        std::mem::take(&mut s.window)
    }

    /// Wait for both fresh video and three consecutive new audio packets.
    pub fn watch(&self, from: u64) {
        self.watch_with_age(from, u64::MAX)
    }

    pub fn watch_with_age(&self, from: u64, max_age_ns: u64) {
        self.state.lock().unwrap().watch = Some(Recovery {
            from,
            max_age_ns,
            video: None,
            audio: None,
            consecutive: 0,
        });
    }

    pub fn watched(&self) -> Option<Instant> {
        self.state.lock().unwrap().watch.as_ref()?.complete()
    }

    pub fn cleared_in_window(&self) -> u64 {
        self.state.lock().unwrap().window.cleared
    }

    pub fn connections(&self) -> u64 {
        self.state.lock().unwrap().connections
    }

    /// The address the receiver is connected to, while it is.
    pub fn connected_to(&self) -> Option<std::net::SocketAddr> {
        match &self.state.lock().unwrap().status {
            Some(Status::Connected { addr, .. }) => Some(*addr),
            _ => None,
        }
    }

    /// Waits until the receiver reports Connected.
    fn wait_connected(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut s = self.state.lock().unwrap();
        while !s.connected {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("never connected: {:?}", s.status));
            }
            s = self.changed.wait_timeout(s, left).unwrap().0;
        }
        Ok(())
    }
}

impl FrameSink for LiveSink {
    fn video(&self, frame: &FrameRef<'_>, timestamp_ns: u64, color: &ColorInfo, _: Transfer) {
        let slow = self.slow_ms.load(std::sync::atomic::Ordering::Relaxed);
        if slow > 0 {
            std::thread::sleep(Duration::from_millis(slow))
        }
        let now = engine::clock::now();
        let at = Instant::now();
        let index = pattern::read_stamp(frame).map(u64::from);
        let mut s = self.state.lock().unwrap();
        if !s.connected {
            s.window.shown_disconnected += 1;
        }
        let Some(index) = index else {
            s.window.unreadable += 1;
            return;
        };
        let slot = *s.slot(index);
        if slot.key != index + 1 {
            s.window.unreadable += 1;
            return;
        }
        if let Some(p) = slot.picture
            && (frame.width() != p.width
                || frame.height() != p.height
                || color.full_range != slot.full_range
                || frame.format().has_alpha() != (p.format == PixelFormat::Bgra))
        {
            s.window.wrong_picture += 1;
        }
        if slot.shown {
            s.window.repeated += 1;
            return;
        }
        s.slot(index).shown = true;
        s.window.shown += 1;
        s.window.video_arrivals.record(at);
        if s.conn_highest.is_some_and(|h| index < h) {
            s.window.reordered += 1;
        }
        s.conn_highest = s.conn_highest.max(Some(index));
        s.newest_shown = s.newest_shown.max(Some(index));
        s.first_shown.get_or_insert(index);
        s.window
            .latency_ms
            .push(now.saturating_sub(slot.pushed_ns) as f64 / 1e6);
        s.window
            .video_offset
            .add((timestamp_ns as f64 - slot.timestamp_ns as f64) / 1e6);
        if let Some(watch) = &mut s.watch
            && slot.pushed_ns >= watch.from
            && now.saturating_sub(slot.pushed_ns) <= watch.max_age_ns
        {
            watch.video.get_or_insert(at);
        }
    }

    fn audio(&self, frame: &AudioFrame<'_>) {
        let received = audio::read(frame);
        let mut s = self.state.lock().unwrap();
        s.window.audio_packets += 1;
        let n = match received {
            Received::Intact(n) => n,
            Received::Damaged(n) => {
                s.window.audio_damaged += 1;
                n
            }
            Received::Unreadable => {
                s.window.audio_unreadable += 1;
                return;
            }
        };
        match s.audio_next {
            Some(next) if n < next => {
                s.window.audio_reordered += 1;
                return;
            }
            Some(next) => s.window.audio_gaps += n - next,
            None => {}
        }
        s.window.audio_arrivals.record(Instant::now());
        let truth = s.audio_t0 + audio::offset_ns(n);
        let age = engine::clock::now().saturating_sub(truth);
        s.window.max_audio_age_ms = s.window.max_audio_age_ms.max(age as f64 / 1e6);
        let contiguous = s.audio_next == Some(n);
        if let Some(watch) = &mut s.watch {
            watch.audio(truth, contiguous, age);
        }
        s.audio_next = Some(n + 1);
        s.window
            .audio_offset
            .add((frame.timestamp_ns as f64 - truth as f64) / 1e6);
        if let Some((pn, pts)) = s.audio_previous
            && n == pn + 1
        {
            let spacing = (audio::offset_ns(n) - audio::offset_ns(pn)) as f64;
            let step = (frame.timestamp_ns as f64 - pts as f64 - spacing).abs() / 1e6;
            s.window.audio_max_step_ms = s.window.audio_max_step_ms.max(step);
        }
        s.audio_previous = Some((n, frame.timestamp_ns));
    }

    fn clear(&self) {
        self.state.lock().unwrap().window.cleared += 1;
    }

    fn status(&self, status: &Status) {
        let mut s = self.state.lock().unwrap();
        // The receiver reports the end of a connection after it stopped
        // showing that connection's frames.
        s.connected = matches!(status, Status::Connected { .. });
        if matches!(status, Status::Connected { .. }) {
            s.connected = true;
            s.connections += 1;
            s.conn_highest = None;
            s.audio_next = None;
            s.audio_previous = None;
        }
        s.status = Some(status.clone());
        self.changed.notify_all();
    }
}

/// The picture being sent: its format and size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Picture {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
}

/// Sender, link, receiver and the push schedule.
pub struct Live {
    pub scenario: Scenario,
    pub discovery: Arc<Discovery>,
    pub sink: Arc<LiveSink>,
    pub faults: Option<Arc<Faults>>,
    // Field order is drop order: the receiver goes first, then the links,
    // then the sender.
    receiver: Option<Receiver>,
    link: Option<Link>,
    /// In `--chaos`, a second path to the sender through the same faults,
    /// announced under [`Live::paths_id`] with `link` as the remembered
    /// address, so the receiver knows both.
    other_path: Option<(Link, Announcer)>,
    sender: Option<Sender>,
    pub picture: Picture,
    patterns: Vec<(Picture, Pattern)>,
    encoder: Option<(VideoEncoder, VideoInfo)>,
    /// Timestamp of each frame by index, for packets the encoder returns
    /// later.
    encoded_at: Vec<(u64, u64)>,
    start: Instant,
    t0: u64,
    interval: Duration,
    /// Video falls due every `interval` from frame `video_base.1` on,
    /// which is due at `video_base.0`: the rate can change mid-run.
    video_base: (Instant, u64),
    next_video: u64,
    next_audio: u64,
    /// Hold delivery without changing capture timestamps.
    pub audio_delay: Duration,
    pub fanout: bool,
    pub pause_video: bool,
    pub mute_audio: bool,
    pub audio_offset_ns: i64,
    pub still: bool,
    pub full_range: bool,
    /// Added to every video timestamp: a source whose clock restarted.
    pub video_offset_ns: i64,
    /// Video timestamps move by up to this much either way.
    pub jitter_ns: u64,
    jitter_state: u64,
    pub pushed_frames: u64,
    /// The sender adapts its JPEG quality to the network.
    adaptive_quality: bool,
}

impl Live {
    /// Starts a sender and a receiver for `scenario`, through a link at
    /// `link_mbps` if given (always with `chaos`), with [`Live::faults`]
    /// whenever there is a link.
    pub fn start(
        scenario: &Scenario,
        discovery: &Arc<Discovery>,
        link_mbps: Option<f64>,
        chaos: bool,
        adaptive_quality: bool,
    ) -> Result<Live, String> {
        let t0 = engine::clock::now();
        let mut live = Live {
            scenario: scenario.clone(),
            discovery: discovery.clone(),
            sink: LiveSink::new(t0),
            faults: None,
            receiver: None,
            link: None,
            other_path: None,
            sender: None,
            picture: Picture {
                format: scenario.format,
                width: scenario.width,
                height: scenario.height,
            },
            patterns: Vec::new(),
            encoder: None,
            encoded_at: vec![(u64::MAX, 0); 256],
            start: Instant::now(),
            t0,
            interval: Duration::from_secs_f64(1.0 / f64::from(scenario.fps)),
            video_base: (Instant::now(), 0),
            next_video: 0,
            next_audio: 0,
            audio_delay: Duration::ZERO,
            fanout: false,
            pause_video: false,
            mute_audio: false,
            audio_offset_ns: 0,
            still: false,
            full_range: false,
            video_offset_ns: 0,
            jitter_ns: 0,
            jitter_state: 0x9E37_79B9_7F4A_7C15,
            pushed_frames: 0,
            adaptive_quality,
        };
        live.start_sender()?;
        let upstream = ([127, 0, 0, 1], live.sender_port()).into();
        if chaos || link_mbps.is_some() {
            let faults = Faults::new(upstream);
            let mbps = link_mbps.unwrap_or(CHAOS_LINK_MBPS);
            live.link = Some(
                Link::with_faults(faults.clone(), mbps, "127.0.0.1:0")
                    .map_err(|e| format!("link: {e}"))?,
            );
            if chaos {
                live.other_path = live.announce_other_path(&faults, mbps)?;
            }
            live.faults = Some(faults);
        }
        live.start_receiver()?;
        live.open_encoder()?;
        // Push from now on; the schedule starts here.
        live.start = Instant::now();
        live.video_base = (live.start, 0);
        live.t0 = engine::clock::now();
        live.sink.state.lock().unwrap().audio_t0 = live.t0;
        Ok(live)
    }

    pub fn sender_port(&self) -> u16 {
        self.sender.as_ref().map_or(0, Sender::port)
    }

    fn start_sender(&mut self) -> Result<(), String> {
        let s = &self.scenario;
        let sender = Sender::listen(
            SenderConfig {
                id: self.paths_id(),
                name: format!("harness {}", s.name),
                port: 0,
                bind: None,
                pairing: None,
                codec: s.encoder.map_or(Codec::Jpeg, |e| e.codec().0),
                quality: s.quality,
                adaptive_quality: self.adaptive_quality,
                has_video: true,
                audio_tracks: if self.fanout { 0x3f } else { 1 },
                tile_tolerance: Default::default(),
            },
            |_| {},
        )
        .map_err(|e| format!("sender: {e}"))?;
        self.sender = Some(sender);
        Ok(())
    }

    /// The id the second path is announced under.
    fn paths_id(&self) -> String {
        format!(
            "harness-{}-paths-{}",
            self.scenario.name,
            std::process::id()
        )
    }

    /// A second link through `faults`, on every address, announced under
    /// [`Live::paths_id`]. `None`, and chaos goes without the path faults,
    /// where discovery does not find it.
    fn announce_other_path(
        &self,
        faults: &Arc<Faults>,
        mbps: f64,
    ) -> Result<Option<(Link, Announcer)>, String> {
        let link =
            Link::with_faults(faults.clone(), mbps, "[::]:0").map_err(|e| format!("link: {e}"))?;
        let id = self.paths_id();
        let announce = engine::proto::announce::Announce {
            id: id.clone(),
            name: id.clone(),
            protocol: engine::proto::PROTOCOL_VERSION,
            auth: engine::proto::announce::Auth::Open,
            codecs: vec![self.scenario.encoder.map_or(Codec::Jpeg, |e| e.codec().0)],
            has_audio: true,
            has_video: true,
            version: env!("CARGO_PKG_VERSION").into(),
        };
        let announcer = self
            .discovery
            .announce(&announce, link.port(), None)
            .map_err(|e| format!("announce: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while self
            .discovery
            .find(&id)
            .is_none_or(|p| p.addresses.is_empty())
        {
            if Instant::now() > deadline {
                eprintln!("harness: discovery did not find the second path; no path faults");
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(Some((link, announcer)))
    }

    /// The links the receiver can reach the sender over: the one it starts
    /// on, and in `--chaos` a second.
    pub fn paths(&self) -> Vec<&Link> {
        self.link
            .iter()
            .chain(self.other_path.as_ref().map(|(link, _)| link))
            .collect()
    }

    /// The path the receiver is connected over, if it is.
    pub fn path_in_use(&self) -> Option<&Link> {
        let addr = self.sink.connected_to()?;
        self.paths().into_iter().find(|l| l.port() == addr.port())
    }

    /// Silences the path the receiver is connected over, both ways, and
    /// returns its port; `None` if it is not connected over one.
    pub fn silence_path_in_use(&self) -> Option<u16> {
        let path = self.path_in_use()?;
        path.set_silent(true);
        Some(path.port())
    }

    /// Lets every path carry again.
    pub fn revive_paths(&self) {
        for path in self.paths() {
            path.set_silent(false);
        }
    }

    /// How many receivers the sender serves.
    pub fn sender_receivers(&self) -> usize {
        self.sender.as_ref().map_or(0, Sender::receiver_count)
    }

    fn start_receiver(&mut self) -> Result<(), String> {
        let port = self.link.as_ref().map_or(self.sender_port(), Link::port);
        let target = match &self.other_path {
            Some(_) => Target::Discovered {
                id: self.paths_id(),
                remembered: Some(([127, 0, 0, 1], port).into()),
            },
            None => Target::Manual(format!("127.0.0.1:{port}")),
        };
        let receiver = Receiver::start(
            ReceiverConfig {
                id: "harness-receiver".into(),
                name: "harness receiver".into(),
                target,
                bind: None,
                pairing: None,
                video: true,
                audio: engine::AudioWanted::Track(0),
                hold: RECEIVER_HOLD,
            },
            self.sink.clone(),
            self.discovery.clone(),
        )
        .map_err(|e| format!("receiver: {e}"))?;
        self.receiver = Some(receiver);
        Ok(())
    }

    /// Waits for the handshake on both ends.
    pub fn wait_connected(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        self.sink.wait_connected(timeout)?;
        while self
            .sender
            .as_ref()
            .is_some_and(|s| s.receiver_count() == 0)
        {
            if Instant::now() > deadline {
                return Err("the sender never saw the receiver".into());
            }
            self.tick(Instant::now() + Duration::from_millis(5));
        }
        Ok(())
    }

    /// A fresh FFmpeg encoder for the current picture, for H.264/HEVC
    /// scenarios: its first packet is a keyframe.
    fn open_encoder(&mut self) -> Result<(), String> {
        let Some(e) = self.scenario.encoder else {
            return Ok(());
        };
        self.drain_encoder();
        let encoder = VideoEncoder::new(&EncodeConfig {
            codec: e.codec().1,
            encoder: e.name.into(),
            width: self.picture.width,
            height: self.picture.height,
            fps: self.scenario.fps,
            bitrate_bps: i64::from(e.mbps) * 1_000_000,
            options: e
                .options
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        })?;
        let info = VideoInfo {
            width: self.picture.width,
            height: self.picture.height,
            color: crate::scenario::color(),
            transfer: Transfer::Sdr,
            extradata: encoder.extradata().to_vec(),
        };
        self.encoder = Some((encoder, info));
        Ok(())
    }

    /// Sends what the encoder still holds and closes it.
    fn drain_encoder(&mut self) {
        if let Some((mut encoder, info)) = self.encoder.take()
            && let Ok(packets) = encoder.finish()
        {
            for p in packets {
                self.push_packet(&info, &p.data, p.keyframe, p.pts as u64);
            }
        }
    }

    fn push_packet(&self, info: &VideoInfo, data: &[u8], keyframe: bool, index: u64) {
        let (key, timestamp) = self.encoded_at[index as usize % self.encoded_at.len()];
        if key != index {
            return;
        }
        if let Some(sender) = &self.sender {
            sender.push_packet(info, data, keyframe, timestamp);
        }
    }

    /// Stops the receiver and starts a new one, as when OBS reloads the
    /// source.
    pub fn restart_receiver(&mut self) -> Result<(), String> {
        self.receiver.take();
        self.start_receiver()
    }

    pub fn stop_sender(&mut self) {
        self.drain_encoder();
        self.sender.take();
    }

    /// Stops the sender and starts a new one on another port, as when OBS
    /// restarts the output; the link follows it.
    pub fn restart_sender(&mut self) -> Result<(), String> {
        self.stop_sender();
        self.start_sender()?;
        if let Some(faults) = &self.faults {
            faults.set_upstream(([127, 0, 0, 1], self.sender_port()).into());
        }
        self.open_encoder()
    }

    /// Sends `picture` from the next frame on.
    pub fn set_picture(&mut self, picture: Picture) -> Result<(), String> {
        if picture == self.picture {
            return Ok(());
        }
        self.drain_encoder();
        self.picture = picture;
        self.open_encoder()
    }

    /// Frees the test card in every picture but the current one: harness
    /// memory, not the engine's.
    pub fn forget_other_patterns(&mut self) {
        let current = self.picture;
        self.patterns.retain(|(p, _)| *p == current);
    }

    /// Now on the push clock.
    pub fn now_ns(&self) -> u64 {
        engine::clock::now()
    }

    /// Pushes video at `fps` from the next frame on; audio keeps its own
    /// schedule. Each frame is still stamped with the time it was pushed.
    pub fn set_video_fps(&mut self, fps: f64) {
        self.interval = Duration::from_secs_f64(1.0 / fps);
        self.video_base = (Instant::now(), self.next_video);
    }

    /// Index of the next video frame due, pushed or skipped.
    pub fn next_video_index(&self) -> u64 {
        self.next_video
    }

    /// Time since the schedule started.
    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    /// Pushes video and audio as they fall due until `until`. A frame more
    /// than one interval overdue is skipped, as OBS skips a frame it
    /// rendered too late; audio is never skipped.
    pub fn tick(&mut self, until: Instant) {
        loop {
            let (base_at, base_index) = self.video_base;
            let video_due = base_at + self.interval * (self.next_video - base_index) as u32;
            let audio_due = self.start
                + self.audio_delay
                + Duration::from_nanos(audio::offset_ns(self.next_audio));
            let due = video_due.min(audio_due);
            if due > until {
                wait(until);
                return;
            }
            wait(due);
            if audio_due <= video_due {
                self.push_audio();
            } else {
                if !self.pause_video
                    && Instant::now().saturating_duration_since(video_due) < self.interval
                {
                    self.push_video();
                }
                self.next_video += 1;
            }
        }
    }

    fn push_audio(&mut self) {
        let n = self.next_audio;
        self.next_audio += 1;
        if let Some(sender) = &self.sender {
            if self.fanout {
                for track in 1..6 {
                    let value = crate::fanout::marker(track, n);
                    let plane = [value; 1024];
                    let right = [-value; 1024];
                    sender.push_audio(
                        track,
                        &[&plane, &right],
                        1024,
                        audio::RATE,
                        self.t0 + audio::offset_ns(n),
                    );
                }
            }
            if !self.mute_audio {
                audio::push(
                    sender,
                    n,
                    (self.t0 + audio::offset_ns(n)).saturating_add_signed(self.audio_offset_ns),
                );
            }
        }
    }

    fn push_video(&mut self) {
        let index = self.next_video;
        let now = engine::clock::now();
        let jitter = if self.jitter_ns == 0 {
            0
        } else {
            // xorshift: jitter needs no seed of its own.
            let mut x = self.jitter_state;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.jitter_state = x;
            (x % (2 * self.jitter_ns + 1)) as i64 - self.jitter_ns as i64
        };
        let timestamp = now.saturating_add_signed(self.video_offset_ns + jitter);
        self.sink.pushed(
            index,
            now,
            timestamp,
            self.picture,
            self.full_range && self.encoder.is_none(),
        );
        self.pushed_frames += 1;
        let picture = self.picture;
        // Only the card contains actual transparency. Opaque BGRA has
        // no alpha plane on the wire and would never test alpha changes.
        let scene = if picture.format == PixelFormat::Bgra {
            crate::pattern::Scene::Card
        } else {
            self.scenario.scene
        };
        let pattern = match self.patterns.iter().position(|(p, _)| *p == picture) {
            Some(i) => &mut self.patterns[i].1,
            None => {
                self.patterns.push((
                    picture,
                    Pattern::new(scene, picture.format, picture.width, picture.height),
                ));
                &mut self.patterns.last_mut().expect("just pushed").1
            }
        };
        let frame = pattern.frame_at(index, if self.still { 0 } else { index });
        match &mut self.encoder {
            None => {
                if let Some(sender) = &self.sender {
                    let mut color = crate::scenario::color();
                    if self.full_range {
                        color.full_range = true;
                        color.range_min = [0.; 3];
                        color.range_max = [1.; 3];
                    }
                    sender.push_video(&frame, timestamp, &color);
                }
            }
            Some((encoder, info)) => {
                let slots = self.encoded_at.len();
                self.encoded_at[index as usize % slots] = (index, timestamp);
                match encoder.encode(&frame, index as i64) {
                    Ok(packets) => {
                        let info = info.clone();
                        for p in packets {
                            self.push_packet(&info, &p.data, p.keyframe, p.pts as u64);
                        }
                    }
                    Err(e) => eprintln!("harness: encode failed: {e}"),
                }
            }
        }
    }

    /// The sender's JPEG quality of the latest frame.
    pub fn quality(&self) -> Option<u8> {
        self.sender.as_ref().map(Sender::quality)
    }

    /// The link capacity the receiver's latest report estimated.
    pub fn link_estimate_mbps(&self) -> Option<f64> {
        self.sender
            .as_ref()?
            .receivers()
            .first()?
            .report
            .map(|r| f64::from(r.capacity_kbps) / 1e3)
            .filter(|&mbps| mbps > 0.0)
    }

    /// The engine's statistics and queues right now.
    pub fn probe(&self) -> Probe {
        let stats = self.receiver.as_ref().and_then(Receiver::stats);
        Probe {
            mbit_per_s: stats.as_ref().map(|s| s.mbit_per_s),
            receive_ms: stats.as_ref().map(|s| s.receive_ms),
            sender_queue_ms: self
                .sender
                .as_ref()
                .and_then(|s| s.receivers().iter().map(|r| r.queued_ms).max()),
            sender_dropped: self.sender.as_ref().map_or(0, Sender::dropped_frames),
            receiver_dropped: stats.as_ref().map(|s| s.dropped_frames),
            engine_audio_gaps: stats.as_ref().map(|s| s.audio_gaps),
            rss: rss_bytes(),
        }
    }
}

/// `--chaos` runs over a gigabit link unless `--link` says otherwise: the
/// bandwidth fault needs a rate to cut.
pub const CHAOS_LINK_MBPS: f64 = 940.0;

#[derive(Clone, Copy, Debug, Default)]
pub struct Probe {
    pub mbit_per_s: Option<f64>,
    pub receive_ms: Option<f64>,
    pub sender_queue_ms: Option<u32>,
    pub sender_dropped: u64,
    /// Frames the receiver dropped, plus those its sender reported
    /// dropping on this connection.
    pub receiver_dropped: Option<u64>,
    pub engine_audio_gaps: Option<u64>,
    pub rss: Option<u64>,
}

/// Sleeps until `until`; a millisecond late is fine here.
fn wait(until: Instant) {
    if let Some(left) = until.checked_duration_since(Instant::now()) {
        std::thread::sleep(left);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_windows_include_stalls_at_either_edge_and_no_delivery() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut arrivals = Arrivals::default();
        assert_eq!(arrivals.worst(start, start + ms(500)), ms(500));
        arrivals.record(start + ms(120));
        assert_eq!(arrivals.worst(start, start + ms(500)), ms(380));
        arrivals.record(start + ms(340));
        assert_eq!(arrivals.worst(start, start + ms(500)), ms(220));
        assert_eq!(arrivals.worst(start - ms(120), start + ms(500)), ms(240));
    }

    #[test]
    fn recovery_needs_fresh_video_and_consecutive_audio_after_the_fault() {
        let mut recovery = Recovery {
            from: 100,
            max_age_ns: 50,
            video: None,
            audio: None,
            consecutive: 0,
        };
        recovery.audio(100, true, 80);
        recovery.audio(101, true, 80);
        recovery.audio(102, true, 80);
        assert!(recovery.audio.is_none());
        recovery.audio(97, true, 0);
        recovery.audio(98, true, 0);
        recovery.audio(99, true, 0);
        recovery.audio(100, true, 0);
        recovery.audio(101, true, 0);
        assert!(recovery.audio.is_none());
        recovery.audio(104, false, 0);
        recovery.audio(105, true, 0);
        assert!(recovery.audio.is_none());
        recovery.audio(106, true, 0);
        assert!(recovery.complete().is_none());
        let shown = Instant::now();
        recovery.video = Some(shown);
        assert_eq!(recovery.complete(), Some(shown));
    }

    #[test]
    fn durations_read_with_or_without_a_unit() {
        assert_eq!(parse_duration("8h"), Ok(Duration::from_secs(8 * 3600)));
        assert_eq!(parse_duration("30m"), Ok(Duration::from_secs(1800)));
        assert_eq!(parse_duration("90"), Ok(Duration::from_secs(90)));
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("5d").is_err());
    }
}

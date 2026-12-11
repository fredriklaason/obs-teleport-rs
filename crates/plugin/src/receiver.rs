//! Receiver sources: "Teleport RS" shows a stream from another OBS, video
//! and one audio track; "Teleport RS Audio Track" plays one audio track of
//! it alone, over a connection that carries no video, so each track can
//! have its own mixer fader.

use std::ffi::CStr;
use std::marker::PhantomData;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::Duration;

use engine::media::{FrameRef, OwnedFrame};
use engine::proto::{ColorInfo, Transfer};
use engine::{AudioFrame, AudioWanted, FrameSink, ReceiverConfig, Status, Target};
use obs::{
    DataRef, InfoKind, InputSource, Level, Monitoring, Properties, RawAudioTap, SourceRef,
    SourceSignal, TextKind, sys,
};

mod status;
use status::describe;

use crate::bridge;
use crate::lifecycle::Lifecycle;
use crate::lineup::{self, Lineup};
use engine::audio_timeline::{Lead, Mixed};
use engine::pacer::{self, Basis, Pacer, Timing};

const STREAM: &CStr = c"stream";
const REFRESH: &CStr = c"refresh";
const STATUS: &CStr = c"status";
const ADVANCED: &CStr = c"advanced";
const MANUAL_ADDRESS: &CStr = c"manual-address";
const UNBUFFERED: &CStr = c"unbuffered";
const INTERFACE: &CStr = c"interface";
const PAIRING_CODE: &CStr = c"pairing-code";
/// OBS audio track to play, 1–6; 0 for none (video only).
const AUDIO_TRACK: &CStr = c"audio-track";
/// Play Only on This PC: ticked while the source is in no stream (no track
/// ticked in Advanced Audio Properties, or OBS 32's Monitor Only).
const MONITOR_ONLY: &CStr = c"monitor-only";
/// The tracks to tick again when Play Only on This PC is unticked.
const RESTORE_TRACKS: &CStr = c"monitor-only-tracks";
/// What to show while the sender is gone: "0", "5" (seconds) or "forever".
const HOLD: &CStr = c"hold";
const HOLD_FOREVER: &str = "forever";
const HOLDS: &[(&str, &str)] = &[
    ("Keep its last frame for 5 s, then nothing", "5"),
    ("Keep its last frame until it returns", HOLD_FOREVER),
    ("Show nothing", "0"),
];
const DEFAULT_HOLD: &str = "5";
/// Stable receiver id, generated once and kept in the settings.
const RECEIVER_ID: &CStr = c"receiver-id";
/// The sender id and address last connected to, tried when discovery has not
/// (yet) found that sender, for example across a subnet.
const REMEMBERED_ID: &CStr = c"remembered-id";
const REMEMBERED_ADDRESS: &CStr = c"remembered-address";

/// Which receiver source: video and audio, or one audio track alone.
pub trait Kind: Send + Sync + 'static {
    const ID: &'static CStr;
    const NAME: &'static CStr;
    const VIDEO: bool;
}

/// "Teleport RS": video and one audio track.
pub struct Av;

impl Kind for Av {
    const ID: &'static CStr = c"obs-teleport-rs-source";
    const NAME: &'static CStr = c"Teleport RS";
    const VIDEO: bool = true;
}

/// "Teleport RS Audio Track": one audio track, no video on the wire.
pub struct AudioTrack;

impl Kind for AudioTrack {
    const ID: &'static CStr = c"obs-teleport-rs-audio-source";
    const NAME: &'static CStr = c"Teleport RS Audio Track";
    const VIDEO: bool = false;
}

pub struct Receiver<K: Kind> {
    // Dropped first: finishes queued swaps, so the engine stops on the thread
    // that destroys the source.
    lifecycle: Lifecycle,
    sink: Arc<Sink>,
    id: String,
    running: Arc<Mutex<Option<Running>>>,
    /// Keep [`MONITOR_ONLY`] in step with the source's audio settings, and
    /// take back what [`Lineup`] added when the user deletes the source.
    _signals: Vec<SourceSignal>,
    kind: PhantomData<K>,
}

/// Every receiving source in this OBS, for the echo check. A source leaves
/// in its `Drop`, before OBS frees it, and the check runs under this lock,
/// so it never reads a freed source.
static SINKS: Mutex<Vec<Arc<Sink>>> = Mutex::new(Vec::new());

impl<K: Kind> Drop for Receiver<K> {
    fn drop(&mut self) {
        lock(&SINKS).retain(|sink| !Arc::ptr_eq(sink, &self.sink));
        // Before OBS frees the source. The engine, stopped next, may still
        // deliver; a stopped pacer ignores it.
        if let Some(pacer) = &self.sink.pacer {
            pacer.stop();
        }
    }
}

/// The tracks of `sink`'s audio that go back to the PC it receives from:
/// it plays on this PC's stream mix (not Monitor Only), on tracks that this
/// OBS's Teleport RS output sends to a receiver at that PC's address.
/// `sent` holds (receiver address, tracks sent to it).
fn echo_tracks(sink: &Sink, sent: &[(IpAddr, u8)]) -> u8 {
    let Some(from) = *lock(&sink.connected) else {
        return 0;
    };
    let sent_back = sent
        .iter()
        .filter(|(ip, _)| *ip == from.ip())
        .fold(0, |bits, (_, tracks)| bits | tracks);
    let mixers = sink.source.audio_mixers();
    if sent_back == 0 || out_of_stream(mixers, sink.source.monitoring()) {
        return 0;
    }
    // Only the six tracks Teleport RS sends exist in `sent_back`.
    (mixers & u32::from(sent_back)) as u8
}

/// (source name, tracks) of every receiving source whose audio goes back to
/// the PC it comes from: that PC's stream hears it twice.
pub fn echoes(sent: &[(IpAddr, u8)]) -> Vec<(String, u8)> {
    if sent.is_empty() {
        return Vec::new();
    }
    lock(&SINKS)
        .iter()
        .filter_map(|sink| {
            let tracks = echo_tracks(sink, sent);
            (tracks != 0).then(|| (sink.source.name(), tracks))
        })
        .collect()
}

/// "Track 1" or "Tracks 1 and 3".
pub fn tracks_text(tracks: u8) -> String {
    let numbers: Vec<String> = (0..8)
        .filter(|n| tracks & (1 << n) != 0)
        .map(|n| (n + 1).to_string())
        .collect();
    match numbers.as_slice() {
        [one] => format!("Track {one}"),
        [rest @ .., last] => format!("Tracks {} and {last}", rest.join(", ")),
        [] => "no track".into(),
    }
}

/// OBS's six audio tracks, as audio mixer bits.
const TRACK_MIXERS: u32 = 0x3F;

/// Whether a source with these tracks and monitoring stays out of this
/// OBS's stream, recordings and Teleport RS output: no track ticked, or
/// OBS 32's Monitor Only.
fn out_of_stream(mixers: u32, monitoring: Monitoring) -> bool {
    mixers & TRACK_MIXERS == 0 || monitoring == Monitoring::MonitorOnly
}

/// Applies the Play Only on This PC box when it differs from the source:
/// ticked turns monitoring on and unticks every track, remembering them;
/// unticked ticks them again and turns monitoring off. They differ only
/// when the user just changed the box: a change made in Advanced Audio
/// Properties moves the box through [`follow_audio_settings`].
fn apply_monitoring(source: SourceRef, settings: DataRef<'_>) {
    let wanted = settings.bool(MONITOR_ONLY);
    let mixers = source.audio_mixers();
    if wanted == out_of_stream(mixers, source.monitoring()) {
        return;
    }
    // Each change moves the box through the signals; the last one leaves
    // it as wanted.
    if wanted {
        settings.set_int(RESTORE_TRACKS, mixers.into());
        source.set_monitoring(true);
        source.set_audio_mixers(0);
    } else {
        let restore = u32::try_from(settings.int(RESTORE_TRACKS)).unwrap_or(0);
        source.set_audio_mixers(if restore & TRACK_MIXERS == 0 {
            TRACK_MIXERS
        } else {
            restore
        });
        source.set_monitoring(false);
    }
}

/// Keeps the box in step with the source's tracks and monitoring, however
/// they change. OBS emits both signals before storing the new value, so
/// each reads its own value from the signal and the other from the source.
fn follow_audio_settings(source: SourceRef) -> Vec<SourceSignal> {
    let set_box = move |out: bool| source.settings().view().set_bool(MONITOR_ONLY, out);
    [
        SourceSignal::connect(source, c"audio_mixers", move |data| {
            if let Some(mixers) = data.int(c"mixers") {
                set_box(out_of_stream(mixers as u32, source.monitoring()));
            }
        }),
        SourceSignal::connect(source, c"audio_monitoring", move |data| {
            if let Some(monitoring) = data.monitoring() {
                set_box(out_of_stream(source.audio_mixers(), monitoring));
            }
        }),
    ]
    .into_iter()
    .flatten()
    .collect()
}

struct Running {
    choice: Choice,
    receiver: engine::Receiver,
}

/// What the user picked; a change restarts the receiver.
#[derive(Clone, PartialEq)]
struct Choice {
    stream: String,
    manual: String,
    interface: String,
    pairing: String,
    audio: AudioWanted,
    hold: Duration,
}

impl Choice {
    /// Whether both show the same sender, so a switch between them keeps
    /// the picture until the new receiver replaces or clears it.
    fn same_target(&self, other: &Choice) -> bool {
        (&self.stream, &self.manual) == (&other.stream, &other.manual)
    }
}

/// The hold setting as a duration.
fn hold(settings: DataRef<'_>) -> Duration {
    match settings.string(HOLD).as_str() {
        HOLD_FOREVER => Duration::MAX,
        seconds => Duration::from_secs(seconds.parse().unwrap_or(5)),
    }
}

/// A picture owns its published delay until it changes sender or is
/// destroyed. A reconnect keeps it available while the new path settles.
fn followed_delay(track: &Sink) -> Option<u64> {
    let sinks = lock(&SINKS);
    let key = lock(&track.published);
    for picture in sinks.iter().filter(|s| s.video) {
        let other = lock(&picture.published);
        if key.0 == other.0 && other.1.is_some() {
            return other.1;
        }
    }
    // A track already playing should release a deleted picture's delay.
    // A fresh track still waits for the picture to settle.
    track.delay().map(|_| 0)
}

/// Where the pacer hands frames: this OBS source.
struct SourceOutput {
    source: SourceRef,
    submitted: Arc<AtomicU64>,
}

impl pacer::Output for SourceOutput {
    fn video(&self, frame: &FrameRef<'_>, timestamp: u64, color: &ColorInfo, transfer: Transfer) {
        if bridge::output_video(self.source, frame, timestamp, color, transfer) {
            self.submitted.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn clear(&self) {
        self.source.clear();
    }

    fn ticks(&self) -> Option<(u64, u64)> {
        obs::render_ticks()
    }

    fn now(&self) -> u64 {
        obs::os_gettime_ns()
    }
}

/// Where the engine delivers media: through the pacer into the OBS source.
struct Sink {
    source: SourceRef,
    /// The source shows video.
    video: bool,
    /// "Show frames as soon as they arrive": no delay.
    immediate: AtomicBool,
    /// The connected sender may send video; one that sends none (an audio
    /// filter) plays at once, with nothing to wait for.
    sends_video: AtomicBool,
    /// Selected sender id or manual address and the last picture delay.
    published: Mutex<(String, Option<u64>)>,
    /// This connection's delay.
    timing: Mutex<Timing>,
    /// Where OBS plays this source's next audio sample. Never reset: OBS
    /// keeps its own for the source's life, across connections.
    timeline: Mutex<bridge::AudioOutput>,
    /// How far OBS's mixer has got, for `timeline` and `lead`.
    mixer: MixerWatch,
    /// How far ahead of its timestamp audio with no delay is stamped, so
    /// OBS has it before it mixes it. Per connection.
    lead: Mutex<Lead>,
    pacer: Option<Pacer>,
    submitted: Arc<AtomicU64>,
    /// Whether OBS shows a frame of ours: the last one is held while the
    /// sender is gone.
    showing: AtomicBool,
    status: Mutex<Option<Status>>,
    /// Address of the current connection, for `save`.
    connected: Mutex<Option<SocketAddr>>,
    /// The microphone and camera of this PC that play this delay too; a
    /// picture source's only.
    sync: Lineup,
}

/// How far OBS's mixer has got, from a tap on track 1's mix: the end of
/// the last window it mixed, a window's length, and how far behind the time
/// it finished that end was: OBS's audio buffering, the least over the last
/// second or two, as its audio thread sometimes wakes a little late. Each
/// source holds its own, so it goes with the source, before the plugin
/// unloads.
struct MixerWatch {
    until: Arc<AtomicU64>,
    window: Arc<AtomicU64>,
    lag: Arc<AtomicU64>,
    _tap: Option<RawAudioTap>,
}

impl MixerWatch {
    /// A mixer that has said nothing for this long is not running (OBS's
    /// audio stopped or reset), and its last window is not used.
    const STALE_NS: u64 = 1_000_000_000;

    fn new() -> MixerWatch {
        let (until, window, lag) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        let tap = {
            let (until, window, lag) = (until.clone(), window.clone(), lag.clone());
            let least = Mutex::new(LeastLag::default());
            RawAudioTap::new(0, move |mixed| {
                let rate = u64::from(mixed.info().sample_rate);
                if let Some(length) = (u64::from(mixed.frames()) * 1_000_000_000).checked_div(rate)
                {
                    let (end, now) = (mixed.timestamp() + length, obs::os_gettime_ns());
                    let least = lock(&least).add(now, now.saturating_sub(end));
                    window.store(length, Ordering::Relaxed);
                    lag.store(least, Ordering::Relaxed);
                    until.store(end, Ordering::Release);
                }
            })
        };
        MixerWatch {
            until,
            window,
            lag,
            _tap: tap,
        }
    }

    /// How far behind now OBS mixes; 0 while the mixer is not known to run.
    fn lag(&self, now: u64) -> u64 {
        self.get(now)
            .map_or(0, |_| self.lag.load(Ordering::Relaxed))
    }

    fn get(&self, now: u64) -> Option<Mixed> {
        let until = self.until.load(Ordering::Acquire);
        let window = self.window.load(Ordering::Relaxed);
        (until > 0 && window > 0 && now < until + Self::STALE_NS).then_some(Mixed { until, window })
    }
}

/// The least of the lags seen over the last one to two seconds.
#[derive(Default)]
struct LeastLag {
    since: u64,
    this: Option<u64>,
    before: Option<u64>,
}

impl LeastLag {
    /// Takes the lag seen at `now`; the least lately.
    fn add(&mut self, now: u64, lag: u64) -> u64 {
        if now.saturating_sub(self.since) >= 1_000_000_000 {
            self.before = self.this.take();
            self.since = now;
        }
        let this = self.this.map_or(lag, |least| least.min(lag));
        self.this = Some(this);
        self.before.map_or(this, |before| before.min(this))
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// OBS's render interval, or 60 fps's while OBS has no video.
fn render_interval() -> u64 {
    obs::render_ticks().map_or(pacer::DEFAULT_INTERVAL_NS, |(_, interval)| interval)
}

impl Sink {
    fn new(source: SourceRef, video: bool, sync: Lineup) -> Sink {
        let submitted = Arc::new(AtomicU64::new(0));
        Sink {
            source,
            video,
            immediate: AtomicBool::new(false),
            sends_video: AtomicBool::new(true),
            published: Mutex::default(),
            timing: Mutex::new(Timing::default()),
            timeline: Mutex::default(),
            mixer: MixerWatch::new(),
            lead: Mutex::new(Lead::new()),
            pacer: video.then(|| {
                Pacer::new(SourceOutput {
                    source,
                    submitted: submitted.clone(),
                })
            }),
            submitted,
            showing: AtomicBool::new(false),
            status: Mutex::new(None),
            connected: Mutex::new(None),
            sync,
        }
    }

    fn basis(&self) -> Basis {
        // A sender without video has no picture to wait for or follow.
        if self.immediate.load(Ordering::Relaxed) || !self.sends_video.load(Ordering::Relaxed) {
            Basis::Immediate
        } else if self.video {
            Basis::Picture
        } else {
            Basis::Follow(followed_delay(self))
        }
    }

    /// This connection's delay, once picked.
    fn delay(&self) -> Option<u64> {
        lock(&self.timing).delay()
    }

    /// Runs `step` on this connection's timing and returns the delay once
    /// known. The step that picks or changes it, video or audio, logs it
    /// and, for a picture source, shares it with the sender's audio-track
    /// sources, which follow it (an audio track's delay changes when its
    /// picture source picks again).
    fn timed(&self, step: impl FnOnce(&mut Timing, Basis, u64) -> Option<u64>) -> Option<u64> {
        let basis = self.basis();
        let (changed, delay) = {
            let mut timing = lock(&self.timing);
            let before = timing.delay();
            let delay = step(&mut timing, basis, render_interval());
            (delay.is_some() && delay != before, delay)
        };
        if changed && let Some(delay) = delay {
            if self.video && self.sends_video.load(Ordering::Relaxed) {
                lock(&self.published).1 = Some(delay);
                self.sync.delay_picked(delay);
            }
            obs::log!(
                Level::Info,
                "'{}' plays {} ms after capture",
                self.source.name(),
                delay / 1_000_000
            );
        }
        delay
    }
}

impl FrameSink for Sink {
    fn video(
        &self,
        frame: &FrameRef<'_>,
        timestamp_ns: u64,
        color: &ColorInfo,
        transfer: Transfer,
    ) {
        let mut owned = OwnedFrame::new();
        owned.copy_from(frame);
        self.video_owned(&mut owned, timestamp_ns, color, transfer);
    }

    fn video_owned(
        &self,
        frame: &mut OwnedFrame,
        timestamp_ns: u64,
        color: &ColorInfo,
        transfer: Transfer,
    ) {
        let Some(pacer) = &self.pacer else {
            return;
        };
        let now = obs::os_gettime_ns();
        let Some(delay) =
            self.timed(|timing, basis, interval| timing.video(now, timestamp_ns, basis, interval))
        else {
            return;
        };
        if delay == 0 {
            if let Some(view) = frame.as_frame_ref()
                && bridge::output_video(self.source, &view, timestamp_ns, color, transfer)
            {
                self.submitted.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            pacer.video_owned(frame, timestamp_ns.saturating_add(delay), color, transfer);
        }
        self.showing.store(true, Ordering::Relaxed);
    }

    fn audio(&self, audio: &AudioFrame<'_>) {
        let now = obs::os_gettime_ns();
        match self.timed(|timing, basis, interval| timing.audio(now, basis, interval)) {
            None => {}
            // Handed over now: OBS holds it until its timestamp. With no
            // delay it comes after its timestamp, so it is stamped a little
            // later, or OBS would place it in the past and add audio
            // buffering to every source.
            Some(delay) => {
                let lead = if delay == 0 {
                    let mut lead = lock(&self.lead);
                    let before = lead.current();
                    let picked = lead.pick(now, audio.timestamp_ns, self.mixer.lag(now));
                    if before != Some(picked) {
                        obs::log!(
                            Level::Info,
                            "'{}' plays its sound {:.1} ms after its timestamp, ahead of OBS's mix",
                            self.source.name(),
                            picked as f64 / 1e6
                        );
                    }
                    picked
                } else {
                    0
                };
                bridge::output_audio(
                    self.source,
                    &mut lock(&self.timeline),
                    self.mixer.get(now),
                    audio,
                    audio.timestamp_ns.saturating_add(delay + lead),
                );
            }
        }
    }

    fn clear(&self) {
        lock(&self.timing).reset();
        lock(&self.lead).reset();
        self.showing.store(false, Ordering::Relaxed);
        if let Some(pacer) = &self.pacer {
            pacer.clear();
        }
    }

    fn status(&self, status: &Status) {
        if let Status::Connected {
            sends_video,
            failed_over,
            moved_from,
            ..
        } = status
        {
            self.sends_video.store(*sends_video, Ordering::Relaxed);
            if !sends_video {
                lock(&self.published).1 = None;
            }
            let mut timing = lock(&self.timing);
            if failed_over.is_some() {
                timing.took_over();
            } else if moved_from.is_none() {
                timing.reset();
                lock(&self.lead).reset();
            }
            // A move to a better path goes on with the same stream from
            // where the path before stopped: the delay picked stays.
        }
        *lock(&self.connected) = match status {
            Status::Connected { addr, .. } => Some(*addr),
            _ => None,
        };
        *lock(&self.status) = Some(status.clone());
    }
}

impl<K: Kind> Receiver<K> {
    /// Status plus latency and rates, for the properties' status line.
    fn status_text(&self) -> String {
        let status = lock(&self.sink.status).clone();
        // The lifecycle thread holds this while it stops a receiver, which
        // can take a second: the dialog shows the status without the track
        // and rates then, rather than freezing OBS's UI.
        let guard = match self.running.try_lock() {
            Ok(running) => Some(running),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        let running = guard.as_ref().and_then(|running| running.as_ref());
        let track = running.and_then(|r| match r.choice.audio {
            AudioWanted::Only(track) if !K::VIDEO => Some((track, r.receiver.sender_tracks())),
            _ => None,
        });
        let mut text = describe(status.as_ref(), track);
        let note = self.sink.sync.note();
        if !note.is_empty() {
            text += "\n";
            text += &note;
        }
        if matches!(status, Some(Status::Connected { .. }))
            && let Some(delay) = self.sink.delay().filter(|&d| d > 0)
        {
            let ms = delay / 1_000_000;
            text += &if K::VIDEO {
                format!(" Picture and sound play {ms} ms after capture.")
            } else {
                format!(" Plays {ms} ms after capture, in step with its picture.")
            };
        }
        let away = !matches!(status, None | Some(Status::Connected { .. }));
        if away && self.sink.showing.load(Ordering::Relaxed) {
            text += " Showing its last frame meanwhile.";
        }
        let stats = running.and_then(|running| running.receiver.stats());
        drop(guard);
        let echo = echo_tracks(&self.sink, &crate::program::sent_audio());
        if echo != 0 {
            text += &format!(
                "\nEcho: this OBS sends {} back to the PC this audio comes from, so its stream plays it twice. Tick Play Only on This PC.",
                tracks_text(echo)
            );
        }
        if let Some(stats) = stats {
            text += "\n";
            text += &stats.summary();
            if K::VIDEO {
                text += &format!(
                    "\nConnection totals: {} frames received, {} decoded.",
                    stats.received_frames, stats.decoded_frames
                );
            }
        }
        if let Some(pacer) = &self.sink.pacer {
            let playback = pacer.playback();
            let submitted = self.sink.submitted.load(Ordering::Relaxed);
            text += &format!(
                "\nSource totals: {submitted} frames sent to OBS, {} paced, {} waiting, {} dropped by pacer.",
                playback.queued, playback.depth, playback.dropped
            );
        }
        text
    }
}

impl<K: Kind> Receiver<K> {
    /// Follows "Show frames as soon as they arrive". A change picks the
    /// delay again, as a new connection does.
    fn set_immediate(&self, settings: DataRef<'_>) {
        let immediate = K::VIDEO && settings.bool(UNBUFFERED);
        if self.sink.immediate.swap(immediate, Ordering::Relaxed) != immediate {
            lock(&self.sink.timing).reset();
            if let Some(pacer) = &self.sink.pacer {
                pacer.discard();
            }
        }
    }

    /// Reads the settings here (OBS's thread) and swaps the engine on the
    /// lifecycle thread: async video sources get `update` on the graphics
    /// thread, and stopping a connecting receiver can take a second.
    fn apply(&self, settings: DataRef<'_>) {
        let choice = Choice {
            stream: settings.string(STREAM),
            manual: settings.string(MANUAL_ADDRESS).trim().to_owned(),
            interface: settings.string(INTERFACE),
            pairing: settings.string(PAIRING_CODE).trim().to_owned(),
            audio: match settings.int(AUDIO_TRACK).clamp(0, 6) as u8 {
                // An audio-track source always plays a track.
                0 if !K::VIDEO => AudioWanted::Only(0),
                0 => AudioWanted::None,
                n if K::VIDEO => AudioWanted::Track(n - 1),
                n => AudioWanted::Only(n - 1),
            },
            hold: if K::VIDEO {
                hold(settings)
            } else {
                Duration::ZERO
            },
        };
        let pairing = engine::PairingCode::parse(&choice.pairing);
        let invalid_code = !choice.pairing.is_empty() && pairing.is_none();
        let target = match (&choice.stream, &choice.manual) {
            (_, manual) if !manual.is_empty() => Some(Target::Manual(manual.clone())),
            (id, _) if !id.is_empty() => Some(Target::Discovered {
                id: id.clone(),
                remembered: (settings.string(REMEMBERED_ID) == *id)
                    .then(|| settings.string(REMEMBERED_ADDRESS).parse().ok())
                    .flatten(),
            }),
            _ => None,
        };
        let config = target.map(|target| ReceiverConfig {
            id: self.id.clone(),
            name: self.sink.source.name(),
            target,
            bind: choice.interface.parse().ok(),
            pairing,
            video: K::VIDEO,
            audio: choice.audio,
            hold: choice.hold,
        });
        let (running, sink) = (self.running.clone(), self.sink.clone());
        self.lifecycle.run(move || {
            let mut running = lock(&running);
            if running.as_ref().map(|r| &r.choice) == Some(&choice) {
                return;
            }
            // Stop the old receiver (joins its threads) before starting the
            // new. The picture stays for a receiver of the same sender, which
            // replaces it or lets its hold run out; for another sender or
            // none it goes now.
            let same = running
                .as_ref()
                .is_some_and(|r| r.choice.same_target(&choice));
            drop(running.take());
            *lock(&sink.connected) = None;
            if !same {
                let key = if choice.manual.is_empty() {
                    &choice.stream
                } else {
                    &choice.manual
                };
                *lock(&sink.published) = (key.clone(), None);
            }
            *lock(&sink.status) = None;
            if !same || invalid_code || config.is_none() {
                sink.clear();
            }
            if invalid_code {
                *lock(&sink.status) = Some(Status::Disconnected(
                    "the pairing code should be 26 letters A–Z and digits 2–7".into(),
                ));
                return;
            }
            let Some(config) = config else { return };
            let Some(discovery) = crate::discovery() else {
                obs::log!(Level::Error, "discovery is unavailable; cannot receive");
                return;
            };
            match engine::Receiver::start(config, sink, discovery) {
                Ok(receiver) => *running = Some(Running { choice, receiver }),
                Err(e) => obs::log!(Level::Error, "could not start receiver: {e}"),
            }
        });
    }
}

impl<K: Kind> InputSource for Receiver<K> {
    const ID: &'static CStr = K::ID;
    const NAME: &'static CStr = K::NAME;
    const OUTPUT_FLAGS: u32 = if K::VIDEO {
        sys::OBS_SOURCE_ASYNC_VIDEO | sys::OBS_SOURCE_AUDIO | sys::OBS_SOURCE_DO_NOT_DUPLICATE
    } else {
        sys::OBS_SOURCE_AUDIO | sys::OBS_SOURCE_DO_NOT_DUPLICATE
    };

    fn create(settings: DataRef<'_>, source: SourceRef) -> Self {
        let mut id = settings.string(RECEIVER_ID);
        if id.is_empty() {
            id = uuid::Uuid::new_v4().to_string();
            settings.set_string(RECEIVER_ID, &id);
        }
        let mut signals = follow_audio_settings(source);
        let sync = if K::VIDEO {
            Lineup::load(settings)
        } else {
            Lineup::default()
        };
        if K::VIDEO {
            let sync = sync.clone();
            signals.extend(SourceSignal::connect(source, c"remove", move |_| {
                sync.removed();
            }));
        }
        let receiver = Receiver {
            lifecycle: Lifecycle::new(),
            sink: Arc::new(Sink::new(source, K::VIDEO, sync)),
            id,
            running: Arc::new(Mutex::new(None)),
            _signals: signals,
            kind: PhantomData,
        };
        lock(&SINKS).push(receiver.sink.clone());
        // Not applied here: OBS loads a saved source's tracks and
        // monitoring after `create`, which move the box through the signals.
        if K::VIDEO {
            // OBS shows the newest frame at each tick; the pacer decides
            // which tick that is.
            source.set_async_unbuffered(true);
        }
        receiver.set_immediate(settings);
        receiver.apply(settings);
        receiver
    }

    fn update(&self, settings: DataRef<'_>) {
        apply_monitoring(self.sink.source, settings);
        if K::VIDEO {
            self.sink.sync.choose(settings);
        }
        self.set_immediate(settings);
        self.apply(settings);
    }

    fn save(&self, settings: DataRef<'_>) {
        if K::VIDEO {
            self.sink.sync.save(settings);
        }
        let stream = settings.string(STREAM);
        // The UI can save a new choice before its asynchronous swap.
        // Never associate the old socket with the new sender.
        if !stream.is_empty()
            && settings.string(MANUAL_ADDRESS).trim().is_empty()
            && let Ok(running) = self.running.try_lock()
            && running
                .as_ref()
                .is_some_and(|r| r.choice.stream == stream && r.choice.manual.is_empty())
            && let Some(addr) = *lock(&self.sink.connected)
        {
            settings.set_string(REMEMBERED_ID, &stream);
            settings.set_string(REMEMBERED_ADDRESS, &addr.to_string());
        }
    }

    fn defaults(settings: DataRef<'_>) {
        settings.set_default_string(STREAM, "");
        settings.set_default_bool(ADVANCED, false);
        settings.set_default_string(MANUAL_ADDRESS, "");
        settings.set_default_bool(UNBUFFERED, false);
        settings.set_default_string(INTERFACE, "");
        settings.set_default_string(PAIRING_CODE, "");
        settings.set_default_int(AUDIO_TRACK, 1);
        settings.set_default_bool(MONITOR_ONLY, false);
        settings.set_default_string(HOLD, DEFAULT_HOLD);
        settings.set_default_string(lineup::MIC, "");
        settings.set_default_string(lineup::CAMERA, "");
    }

    fn properties(&self, props: &mut Properties<Self>) {
        props.defer_update();
        let current = self.sink.source.settings().view().string(STREAM);
        let list = props
            .add_list(STREAM, "Stream")
            .long_description(
                "Teleport RS senders found on your network. Missing one? Check that it is sending and both computers are on the same network, then click Refresh. If discovery is blocked, enter its address under Show Advanced.",
            )
            .item(NO_STREAM, "");
        let mut found = false;
        let mut list = list;
        for (label, id) in stream_items() {
            found |= id == current;
            list = list.item(&label, &id);
        }
        if !current.is_empty() && !found {
            list.item("(not found yet)", &current);
        }
        props.add_button(REFRESH, "Refresh", |receiver, props| {
            if let Some(status) = props.get(STATUS) {
                status.set_description(&receiver.status_text());
            }
            let Some(list) = props.get(STREAM) else {
                return true;
            };
            list.clear_items();
            list.add_item(NO_STREAM, "");
            for (label, id) in stream_items() {
                list.add_item(&label, &id);
            }
            true
        })
        .long_description(
            "Updates the Stream list and the status below. Latency measures capture through decoding, before playback delay and OBS compositing.",
        );
        // No tooltip: OBS puts an info line that has one in the label
        // column without wrapping, and the long status line then pushes
        // every other setting to a narrow strip on the right.
        props.add_info(STATUS, &self.status_text(), InfoKind::Normal);
        props
            .add_text(PAIRING_CODE, "Pairing Code", TextKind::Password)
            .long_description(
                "Only for Paired senders: the code shown in the sender's Teleport RS settings. Leave empty for Open senders; with a code set, unencrypted senders are refused.",
            );
        let mut tracks = props.add_int_list(AUDIO_TRACK, "Audio Track");
        if K::VIDEO {
            tracks = tracks.int_item("None (video only)", 0);
        }
        for n in 1..=6 {
            tracks = tracks.int_item(&format!("Track {n}"), n);
        }
        if K::VIDEO {
            tracks.long_description(
                "Which of the sender's audio tracks to play (1 is OBS's default). If the sender does not send it, its lowest track plays. Choose None when Teleport RS Audio Track sources play the sender's tracks, each on its own mixer fader.",
            );
        } else {
            tracks.long_description(
                "The sender's audio track this source plays, on its own mixer fader. Add one source per track. No video is sent to this source; the sender ticks which tracks it sends in its Teleport RS settings.",
            );
        }
        props
            .add_bool(MONITOR_ONLY, "Play Only on This PC (Monitoring)")
            .long_description(
                "Plays this source on OBS's monitoring device (Settings → Audio → Advanced) and keeps it out of this OBS's stream, recordings and Teleport RS output: turns on its Audio Monitoring and unticks all its tracks in Advanced Audio Properties. Unticking ticks them again. Tick it for alerts sent back from the streaming PC to your headset; otherwise they return to the streaming PC and play twice on stream.",
            );
        if K::VIDEO {
            let mut list = props.add_list(HOLD, "When the Sender Is Gone");
            for (label, value) in HOLDS {
                list = list.item(label, value);
            }
            list.long_description(
                "What this source shows while the connection is down, for example while the sending OBS restarts its output or the network drops for a moment. Keeping the last frame avoids a black flash on stream.",
            );
            props
                .add_bool(UNBUFFERED, "Show frames as soon as they arrive")
                .long_description(
                    "Off (recommended): picture and sound play a fixed delay after capture, picked as the connection starts and shown in the status line, so motion stays smooth and a microphone and camera of this PC can be delayed to match. On: frames show the moment they are decoded, a little sooner, but motion can stutter when the network jitters and the delay changes with it, so the microphone and camera below are not delayed.",
                );
            lineup::properties(props, self.sink.source.settings().view());
        }
        props
            .add_bool(ADVANCED, "Show Advanced")
            .on_modified(|_, props, settings| {
                for name in [MANUAL_ADDRESS, INTERFACE] {
                    if let Some(property) = props.get(name) {
                        property.set_visible(settings.bool(ADVANCED));
                    }
                }
                true
            });
        props
            .add_text(MANUAL_ADDRESS, "Manual Address", TextKind::Default)
            .long_description(
                "The sender's IP address and port, like 192.168.1.20:7000, for networks that block discovery. The port is in the sender's advanced settings. Overrides the Stream list; leave empty to use it.",
            );
        crate::interface_list(props, INTERFACE, "Connect From", "Any interface").long_description(
            "Connect through this network interface, for example Ethernet rather than Wi-Fi.",
        );
        crate::help_link(props);
    }
}

/// The Stream list's first entry: receive nothing.
const NO_STREAM: &str = "None (not receiving)";

/// (label, sender id) for every sender discovery knows, sorted by label.
fn stream_items() -> Vec<(String, String)> {
    let Some(discovery) = crate::discovery() else {
        return Vec::new();
    };
    let mut items: Vec<(String, String)> = discovery
        .peers()
        .into_iter()
        .map(|peer| {
            let what = match (peer.announce.has_video, peer.announce.has_audio) {
                (true, false) => " (video)",
                (false, true) => " (audio)",
                _ => "",
            };
            let addr = peer
                .socket_addrs()
                .first()
                .map(|a| format!(" — {a}"))
                .unwrap_or_default();
            (
                format!("{}{what}{addr}", peer.announce.name),
                peer.announce.id,
            )
        })
        .collect();
    items.sort();
    items
}

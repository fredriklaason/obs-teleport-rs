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
use engine::proto::{AudioTiming, ColorInfo, Transfer};
use engine::{AudioFrame, AudioWanted, FrameSink, ReceiverConfig, Status, Target};
use obs::{
    DataRef, InfoKind, InputSource, Level, Monitoring, Properties, PropertiesView, RawAudioTap,
    SourceRef, SourceSignal, TextKind, sys,
};

mod split;
mod status;

use crate::lifecycle::Lifecycle;
use crate::lineup::{self, Lineup};
use crate::{ADVANCED, bridge, streams};
use engine::audio_timeline::{AudioClock, Mixed};
use engine::pacer::{self, Basis, Pacer, Timing};
use split::Split;

pub(crate) const STREAM: &CStr = c"stream";
const REFRESH: &CStr = c"refresh";
const STATUS: &CStr = c"status";
const ECHO: &CStr = c"echo";
/// Split into separate faders: the button, and the line that says what it
/// will do or why it is missing.
const SPLIT: &CStr = c"split-faders";
const SPLIT_INFO: &CStr = c"split-info";
/// A track that an Audio Track source plays too.
const DOUBLED: &CStr = c"doubled-audio";
const STATISTICS: &CStr = c"statistics";
const SYNC_GROUP: &CStr = c"sync-settings";
const RESYNC: &CStr = c"sync-resync";
/// Why the sync group is greyed out.
const SYNC_OFF: &CStr = c"sync-off";
pub(crate) const MANUAL_ADDRESS: &CStr = c"manual-address";
const UNBUFFERED: &CStr = c"unbuffered";
const INTERFACE: &CStr = c"interface";
pub(crate) const PAIRING_CODE: &CStr = c"pairing-code";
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
    ("Hold last frame for 5 s", "5"),
    ("Hold last frame until reconnect", HOLD_FOREVER),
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
    split: Arc<Split>,
    /// Keep [`MONITOR_ONLY`] in step with the source's audio settings, and
    /// take back what [`Lineup`] added when the user deletes the source.
    _signals: Vec<SourceSignal>,
    /// Render Delay is quantized to OBS's current output frame interval.
    _video_reset: Option<obs::GlobalSignal>,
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

/// The sender the settings choose, as [`Sink::published`] names it: the
/// manual address, else the stream's id. Empty for none.
fn target(settings: DataRef<'_>) -> String {
    match settings.string(MANUAL_ADDRESS).trim() {
        "" => settings.string(STREAM),
        manual => manual.to_owned(),
    }
}

/// The hold setting as a duration.
fn hold(settings: DataRef<'_>) -> Duration {
    match settings.string(HOLD).as_str() {
        HOLD_FOREVER => Duration::MAX,
        seconds => Duration::from_secs(seconds.parse().unwrap_or(5)),
    }
}

/// A track follows the first matching picture with a published delay.
/// During settle it can already contribute sound to a video-only source.
/// Select both in the same pass, so a track never adjusts one picture
/// while following another when two sources show the same sender.
fn follow_picture(track: &Sink) -> (Basis, Option<(Arc<Sink>, obs::SourceHandle)>) {
    let sinks = lock(&SINKS);
    let key = lock(&track.published);
    let mut selected = None;
    let mut delay = None;
    for picture in sinks.iter().filter(|s| s.video) {
        let other = lock(&picture.published);
        if key.0 == other.0 {
            selected.get_or_insert(picture);
            if other.1.is_some() {
                selected = Some(picture);
                delay = other.1;
                break;
            }
        }
    }
    // A track already playing should release a deleted picture's delay.
    // A fresh track still waits for the picture to settle.
    let basis = Basis::Follow(delay.or_else(|| track.delay().map(|_| 0)));
    // Hold an OBS source reference when contributing sound. OBS can
    // remove the picture while this thread publishes its delay and reads
    // its name. An Arc alone keeps only the Rust sink alive.
    let silent = selected
        .filter(|s| s.silent.load(Ordering::Relaxed))
        .and_then(|s| Some((s.clone(), s.source.get_ref()?)));
    (basis, silent)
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
    /// "Show frames immediately": no delay.
    immediate: AtomicBool,
    /// A picture source that plays no sound of its own ("None (video
    /// only)"): the sound of the sender's audio-track sources, which follow
    /// its delay, counts toward it instead.
    silent: AtomicBool,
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
    /// How far OBS's mixer has got.
    mixer: MixerWatch,
    /// Persistent audio hold and extra OBS buffering reported by the sender;
    /// `None` until the sender sends `AudioTiming`.
    sender_audio: Mutex<Option<AudioTiming>>,
    pacer: Option<Pacer>,
    submitted: Arc<AtomicU64>,
    /// Whether OBS shows a frame of ours: the last one is held while the
    /// sender is gone.
    showing: AtomicBool,
    status: Mutex<Option<Status>>,
    /// Address of the current connection, for `save`.
    connected: Mutex<Option<SocketAddr>>,
    /// Local devices hold the connection's initial delay until Resync.
    sync: Lineup,
}

/// How far OBS's mixer has got, from a tap on track 1's mix: the end of
/// the last window it mixed, a window's length, and how far behind the time
/// it finished that end was: OBS's audio buffering, the least over the last
/// second or two, as its audio thread sometimes wakes a little late. Each
/// source holds its own, so it goes with the source, before the plugin
/// unloads.
/// Atomic snapshot of OBS's mixer progress so readers never observe a torn
/// `(until, window, lag)` triple across a mix callback.
#[derive(Clone, Copy, Default)]
struct MixerSnapshot {
    until: u64,
    window: u64,
    lag: u64,
}

struct MixerWatch {
    snapshot: Arc<Mutex<MixerSnapshot>>,
    _tap: Option<RawAudioTap>,
}

impl MixerWatch {
    /// A mixer that has said nothing for this long is not running (OBS's
    /// audio stopped or reset), and its last window is not used.
    const STALE_NS: u64 = 1_000_000_000;

    fn new() -> MixerWatch {
        let snapshot = Arc::new(Mutex::new(MixerSnapshot::default()));
        let tap = {
            let snapshot = snapshot.clone();
            let least = Mutex::new(LeastLag::default());
            RawAudioTap::new(0, move |mixed| {
                let rate = u64::from(mixed.info().sample_rate);
                if let Some(length) = (u64::from(mixed.frames()) * 1_000_000_000).checked_div(rate)
                {
                    let (end, now) = (mixed.timestamp() + length, obs::os_gettime_ns());
                    let least = lock(&least).add(now, now.saturating_sub(end));
                    *lock(&snapshot) = MixerSnapshot {
                        until: end,
                        window: length,
                        lag: least,
                    };
                }
            })
        };
        MixerWatch {
            snapshot,
            _tap: tap,
        }
    }

    fn clock(&self, now: u64) -> AudioClock {
        let snap = *lock(&self.snapshot);
        let mixed = (snap.until > 0 && snap.window > 0 && now < snap.until + Self::STALE_NS)
            .then_some(Mixed {
                until: snap.until,
                window: snap.window,
            });
        AudioClock {
            now,
            mixed,
            lag: mixed.map_or(0, |_| snap.lag),
        }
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
            silent: AtomicBool::new(false),
            sends_video: AtomicBool::new(true),
            published: Mutex::default(),
            timing: Mutex::new(Timing::default()),
            timeline: Mutex::default(),
            mixer: MixerWatch::new(),
            sender_audio: Mutex::default(),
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

    fn picture_basis(&self) -> Basis {
        if self.immediate.load(Ordering::Relaxed) || !self.sends_video.load(Ordering::Relaxed) {
            Basis::Immediate
        } else {
            Basis::Picture
        }
    }

    fn video_delay(&self, now: u64, timestamp_ns: u64) -> Option<u64> {
        self.timed(|timing| {
            timing.video(now, timestamp_ns, self.picture_basis(), render_interval())
        })
    }

    /// This connection's delay, once picked.
    fn delay(&self) -> Option<u64> {
        lock(&self.timing).delay()
    }

    /// The delay picked for picture and sound (raised since while frames
    /// kept arriving late), before any A/V sync raise.
    fn base_delay(&self) -> Option<u64> {
        lock(&self.timing).base_delay()
    }

    /// Runs `step` on this connection's timing and returns the delay once
    /// known. The step that picks or changes it, video or audio, logs it
    /// and, for a picture source, shares it with the sender's audio-track
    /// sources, which follow it (an audio track's delay changes when its
    /// picture source picks again).
    fn timed(&self, step: impl FnOnce(&mut Timing) -> Option<u64>) -> Option<u64> {
        let (changed, picked, delay, base, picked_from, raises, lowers, for_sound) = {
            let mut timing = lock(&self.timing);
            let before = timing.delay();
            let moves = (timing.raises(), timing.lowers(), timing.sound_raises());
            let delay = step(&mut timing);
            (
                delay.is_some() && delay != before,
                before.is_none(),
                delay,
                timing.base_delay(),
                timing.picked_from(),
                (timing.raises() != moves.0).then_some(timing.raises()),
                (timing.lowers() != moves.1).then_some(timing.lowers()),
                timing.sound_raises() != moves.2,
            )
        };
        if changed && let Some(delay) = delay {
            if self.video && self.sends_video.load(Ordering::Relaxed) {
                lock(&self.published).1 = Some(delay);
                // Audio tracks follow every move. Changing a local Render
                // Delay empties its queue and makes the camera disappear.
                if picked {
                    self.sync.delay_picked(delay);
                }
            }
            let ms = |ns: u64| ns / 1_000_000;
            if let Some(raises) = raises {
                let cause = if for_sound { "sound" } else { "frames" };
                obs::log!(
                    Level::Info,
                    "'{}' plays {} ms after capture ({cause} kept arriving too late; raise {raises})",
                    self.source.name(),
                    ms(delay)
                );
            } else if let Some(lowers) = lowers {
                obs::log!(
                    Level::Info,
                    "'{}' plays {} ms after capture (frames on time again; lowered {lowers})",
                    self.source.name(),
                    ms(delay)
                );
            } else if picked
                && base == Some(delay)
                && let Some((picture, sound)) = picked_from
                && sound > 0
            {
                obs::log!(
                    Level::Info,
                    "'{}' plays {} ms after capture (picture needs {} ms, sound {} ms)",
                    self.source.name(),
                    ms(delay),
                    ms(picture),
                    ms(sound)
                );
            } else if base.is_some_and(|b| b > 0 && delay > b) {
                obs::log!(
                    Level::Info,
                    "'{}' plays {} ms after capture (synced to audio delay; base video delay {} ms)",
                    self.source.name(),
                    delay / 1_000_000,
                    base.unwrap_or_default() / 1_000_000
                );
            } else {
                obs::log!(
                    Level::Info,
                    "'{}' plays {} ms after capture",
                    self.source.name(),
                    delay / 1_000_000
                );
            }
        }
        delay
    }
}

impl FrameSink for Sink {
    fn video_playout_delay_ns(&self) -> u64 {
        self.delay().unwrap_or(0)
    }

    fn video(
        &self,
        frame: &FrameRef<'_>,
        timestamp_ns: u64,
        color: &ColorInfo,
        transfer: Transfer,
    ) {
        let Some(pacer) = &self.pacer else {
            return;
        };
        let now = obs::os_gettime_ns();
        let Some(delay) = self.video_delay(now, timestamp_ns) else {
            return;
        };
        if delay == 0 {
            if bridge::output_video(self.source, frame, timestamp_ns, color, transfer) {
                self.submitted.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            pacer.video(frame, timestamp_ns.saturating_add(delay), color, transfer);
        }
        self.showing.store(true, Ordering::Relaxed);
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
        let Some(delay) = self.video_delay(now, timestamp_ns) else {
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
        let sender_audio = *lock(&self.sender_audio);
        let clock = self.mixer.clock(now);
        // A sender that reports its audio timing is new enough for the
        // delay to cover its sound as well as its picture. Audio buffering
        // in the sender's OBS is left to the A/V re-sync, which caps what
        // the picture waits for it. An audio track's sound counts toward
        // the delay of the picture source it follows, when that plays none.
        let covered = sender_audio.is_some_and(|t| t.buffering_us < 20_000);
        let (basis, followed) = if self.video || !self.sends_video.load(Ordering::Relaxed) {
            (self.picture_basis(), None)
        } else {
            follow_picture(self)
        };
        let picture = followed.as_ref().map_or(self, |(sink, _)| sink);
        if covered {
            lock(&picture.timing).audio_arrived(now, audio.timestamp_ns, clock.lag);
        }
        if let Some(delay) = self.timed(|timing| timing.audio(now, basis, render_interval())) {
            let sender_hold_ns = sender_audio.map_or(0, |t| u64::from(t.hold_us) * 1_000);
            let adaptive = bridge::output_audio(
                self.source,
                &mut lock(&self.timeline),
                clock,
                audio,
                delay,
                sender_hold_ns,
            );
            if !picture.video {
                return;
            }
            // Only move video for A/V sync when the sender
            // confirms persistent OBS audio buffering — never on transient or
            // recurring link/CPU stalls. A separate track follows the
            // picture, so its timing cannot move the delay on its own.
            let confirmed_needed = match sender_audio {
                Some(t) if t.buffering_us >= 20_000 => adaptive
                    .unwrap_or(0)
                    .max(pacer::buffered_audio_floor(sender_hold_ns, clock.lag)),
                _ => 0,
            };
            picture.timed(|timing| {
                let basis = picture.picture_basis();
                timing.sync_audio(now, basis, confirmed_needed);
                // Sound that keeps arriving too late for the delay raises it.
                if covered {
                    timing.audio_lead(now, basis, adaptive);
                }
                timing.delay()
            });
        }
    }

    fn audio_timing(&self, sender_audio: AudioTiming) {
        *lock(&self.sender_audio) = Some(sender_audio);
        // Seed the initial settle floor before audio starts flowing; once
        // settled, `audio()` drives `sync_audio` with both `adaptive_delay`
        // and `buffered_audio_floor` so periodic telemetry never undercuts an
        // active adaptive lead.
        if self.video && sender_audio.buffering_us >= 20_000 && self.delay().is_none() {
            let now = obs::os_gettime_ns();
            let clock = self.mixer.clock(now);
            let hold = u64::from(sender_audio.hold_us) * 1_000;
            let needed = pacer::buffered_audio_floor(hold, clock.lag);
            self.timed(|timing| timing.sync_audio(now, self.picture_basis(), needed));
        }
    }

    fn clear(&self) {
        lock(&self.timing).reset();
        lock(&self.timeline).playout.reset_connection();
        *lock(&self.sender_audio) = None;
        self.showing.store(false, Ordering::Relaxed);
        if let Some(pacer) = &self.pacer {
            pacer.clear();
        }
    }

    fn status(&self, status: &Status) {
        if let Status::Connected {
            codec,
            first_rtt_ns,
            sends_video,
            ..
        } = status
        {
            self.sends_video.store(*sends_video, Ordering::Relaxed);
            if !sends_video {
                lock(&self.published).1 = None;
            }
            if *sends_video && *codec == engine::proto::Codec::Jpeg {
                lock(&self.timing).reset_jpeg(*first_rtt_ns);
            } else {
                lock(&self.timing).reset();
            }
            lock(&self.timeline).playout.reset_connection();
        }
        *lock(&self.connected) = match status {
            Status::Connected { addr, .. } => Some(*addr),
            _ => None,
        };
        *lock(&self.status) = Some(status.clone());
    }
}

struct Readout {
    summary: String,
    echo: String,
    statistics: Option<String>,
}

impl<K: Kind> Receiver<K> {
    /// The running receiver, for the dialog. The lifecycle thread holds the
    /// lock while it stops a receiver, which can take a second: the dialog
    /// goes without then, rather than freezing OBS's UI.
    fn try_running(&self) -> Option<MutexGuard<'_, Option<Running>>> {
        match self.running.try_lock() {
            Ok(running) => Some(running),
            Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// Take one snapshot for both the summary and the advanced statistics.
    fn readout(&self) -> Readout {
        let status = lock(&self.sink.status).clone();
        let guard = self.try_running();
        let running = guard.as_ref().and_then(|running| running.as_ref());
        let audio = running.map(|r| (r.choice.audio, r.receiver.sender_tracks()));
        let stats = running.and_then(|r| r.receiver.stats());
        drop(guard);

        let delay = self.sink.delay().map(|d| d / 1_000_000);
        let base_delay = self.sink.base_delay().map(|d| d / 1_000_000);
        let audio_delay = lock(&self.sink.timeline)
            .playout
            .adaptive_delay()
            .map(|d| d / 1_000_000);
        let sender_buffering = (*lock(&self.sink.sender_audio))
            .filter(|t| t.buffering_us >= 20_000)
            .map(|t| t.buffering_us / 1_000);
        let mut summary = status::describe(
            status.as_ref(),
            audio,
            stats.as_ref(),
            status::TimingReadout {
                delay_ms: delay,
                base_delay_ms: base_delay,
                audio_delay_ms: audio_delay,
                sender_audio_buffering_ms: sender_buffering,
            },
        );
        if !matches!(status, None | Some(Status::Connected { .. }))
            && self.sink.showing.load(Ordering::Relaxed)
        {
            summary.row("Playback", &["Showing the last frame"]);
        }
        summary.row("Sync", &[&self.sink.sync.note()]);
        let problem = self.split.problem(self.sink.source.settings().view());
        summary.row("Separate faders", &[&problem]);

        let echo = echo_tracks(&self.sink, &crate::program::sent_audio());
        let echo = if echo == 0 {
            String::new()
        } else {
            format!(
                "<b>Audio echo on {}</b><br>Enable <b>Play Only on This PC</b> to stop sending audio back.",
                tracks_text(echo)
            )
        };
        let statistics = self.sink.pacer.as_ref().map(|pacer| {
            let submitted = self.sink.submitted.load(Ordering::Relaxed);
            status::details(stats.as_ref(), submitted, pacer.playback())
        });
        Readout {
            summary: summary.finish(),
            echo,
            statistics,
        }
    }

    /// The sender this source is connected to, if it is the one `settings`
    /// choose: the dialog may already show another.
    fn sender(&self, settings: DataRef<'_>) -> Option<split::Sender> {
        let target = target(settings);
        if lock(&self.sink.published).0 != target {
            return None;
        }
        let Some(Status::Connected { sender, addr, .. }) = lock(&self.sink.status).clone() else {
            return None;
        };
        let tracks = self.try_running()?.as_ref()?.receiver.sender_tracks();
        Some(split::Sender {
            target,
            name: sender,
            addr,
            tracks: tracks & TRACK_MIXERS as u8,
        })
    }

    /// Properties edits are deferred until OK. Never retime the old
    /// devices or use a previous connection's held picture on a click.
    fn resync_delay(&self, settings: DataRef<'_>) -> Option<u64> {
        if settings.bool(UNBUFFERED) || !self.sink.sync.matches_devices(settings) {
            return None;
        }
        if lock(&self.sink.published).0 != target(settings)
            || !matches!(
                *lock(&self.sink.status),
                Some(Status::Connected {
                    sends_video: true,
                    ..
                })
            )
        {
            return None;
        }
        self.sink.delay().filter(|&delay| delay > 0)
    }

    fn update_resync(&self, props: &PropertiesView<'_>, settings: DataRef<'_>) {
        if let Some(button) = props.get(RESYNC) {
            button.set_enabled(self.resync_delay(settings).is_some());
        }
    }

    /// Whether a pairing code matters for the stream in `settings`. A source
    /// with a code refuses open streams, so one that is set always shows.
    fn wants_code(&self, settings: DataRef<'_>) -> bool {
        if !settings.string(MANUAL_ADDRESS).trim().is_empty()
            || !settings.string(PAIRING_CODE).is_empty()
        {
            return true;
        }
        let stream = settings.string(STREAM);
        let asked = matches!(
            *lock(&self.sink.status),
            Some(Status::PairingRequired { .. })
        );
        let current = lock(&self.sink.published).0 == stream;
        asked && current || streams::found().iter().any(|s| s.id == stream && s.paired)
    }

    /// Shows and hides what depends on the settings in the dialog and on the
    /// connection. Returns whether anything came or went, so OBS has to build
    /// the view again.
    fn update_view(&self, props: &PropertiesView<'_>, settings: DataRef<'_>) -> bool {
        let mut changed = false;
        let mut show = |name: &CStr, visible: bool| {
            if let Some(property) = props.get(name) {
                changed |= property.is_visible() != visible;
                property.set_visible(visible);
            }
        };
        show(PAIRING_CODE, self.wants_code(settings));
        if !K::VIDEO {
            return changed;
        }
        self.update_resync(props, settings);
        self.split.review(settings);
        let sent = self.sender(settings).map_or(0, |sender| sender.tracks);
        let prepared = self.split.prepared(settings);
        let doubled = split::doubled(settings, sent);
        let info = match &prepared {
            Some(wish) => format!(
                "Click <b>OK</b> to add a source for each of the {} tracks. This source then plays video only.",
                wish.sender.tracks.count_ones()
            ),
            None if sent.count_ones() == 1 => "To get separate faders, turn on <b>Separate audio tracks</b> in <b>Tools → Teleport RS</b> on the sending PC.".into(),
            None => String::new(),
        };
        show(SPLIT, prepared.is_some() || sent.count_ones() > 1);
        show(SPLIT_INFO, !info.is_empty());
        show(DOUBLED, doubled.is_some());
        if let Some(button) = props.get(SPLIT) {
            button.set_enabled(prepared.is_none());
        }
        if let Some(line) = props.get(SPLIT_INFO) {
            line.set_description(&info);
        }
        if let (Some(line), Some(track)) = (props.get(DOUBLED), doubled) {
            line.set_description(&format!(
                "<b>Track {} plays twice</b><br>A Teleport RS Audio Track source plays it too. Set <b>Audio Track</b> to <b>None (video only)</b>.",
                track + 1
            ));
        }
        changed
    }

    /// Follows "Show frames immediately". A change picks the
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
        self.sink
            .silent
            .store(choice.audio == AudioWanted::None, Ordering::Relaxed);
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
            split::load(settings);
            Lineup::load(settings)
        } else {
            Lineup::default()
        };
        let video_reset = if K::VIDEO {
            let on_remove = sync.clone();
            signals.extend(SourceSignal::connect(source, c"remove", move |_| {
                on_remove.removed();
            }));
            let on_reset = sync.clone();
            obs::GlobalSignal::connect(c"video_reset", move || on_reset.queue())
        } else {
            None
        };
        let receiver = Receiver {
            lifecycle: Lifecycle::new(),
            sink: Arc::new(Sink::new(source, K::VIDEO, sync)),
            id,
            running: Arc::new(Mutex::new(None)),
            split: Arc::default(),
            _signals: signals,
            _video_reset: video_reset,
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
        let mut split = None;
        if K::VIDEO {
            self.sink.sync.choose(settings);
            split = self.split.take(settings);
        }
        self.set_immediate(settings);
        self.apply(settings);
        if let Some(wish) = split {
            // After the swap `apply` queued, so this source's own sound has
            // stopped before the new sources start.
            let (split, picture) = (self.split.clone(), self.sink.source.uuid());
            self.lifecycle
                .run(move || obs::queue_ui_task(move || split.run(&picture, &wish)));
        }
    }

    fn save(&self, settings: DataRef<'_>) {
        if K::VIDEO {
            self.sink.sync.save(settings);
            split::keep_values(settings);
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
        settings.set_default_bool(lineup::ENABLED, true);
        settings.set_default_string(lineup::MIC, "");
        settings.set_default_string(lineup::CAMERA, "");
    }

    fn properties(&self, props: &mut Properties<Self>) {
        props.defer_update();
        crate::version_header(props);
        let readout = self.readout();
        props.add_group(c"connection-settings", "Connection", |props| {
            let current = self.sink.source.settings().view().string(STREAM);
            let mut list = props
                .add_list(STREAM, "Stream")
                .long_description(
                    "Choose a stream on your network. If it’s missing, click Refresh or enter a Manual Address under Show Advanced.",
                )
                .item(NO_STREAM, "");
            let mut found = false;
            for stream in streams::found() {
                found |= stream.id == current;
                list = list.item(&stream.label, &stream.id);
            }
            if !current.is_empty() && !found {
                list = list.item("(not found yet)", &current);
            }
            list.on_modified(|receiver, props, settings| {
                receiver.update_view(props, settings);
                true
            });
            props.add_button(REFRESH, "Refresh", |receiver, props| {
                let readout = receiver.readout();
                if let Some(status) = props.get(STATUS) {
                    status.set_description(&readout.summary);
                }
                if let Some(echo) = props.get(ECHO) {
                    echo.set_description(&readout.echo);
                    echo.set_visible(!readout.echo.is_empty());
                }
                if let (Some(stats), Some(text)) = (props.get(STATISTICS), readout.statistics) {
                    stats.set_description(&text);
                }
                receiver.update_view(props, receiver.sink.source.settings().view());
                let Some(list) = props.get(STREAM) else {
                    return true;
                };
                list.clear_items();
                list.add_item(NO_STREAM, "");
                for stream in streams::found() {
                    list.add_item(&stream.label, &stream.id);
                }
                true
            })
            .long_description(
                "Update the stream list and statistics. Latency measures capture through decoding. Playback delay includes the wait to show the frame.",
            );
            props
                .add_text(PAIRING_CODE, "Pairing Code", TextKind::Password)
                .long_description(
                    "For a paired stream, paste the code from the sender’s Teleport RS settings. Leave blank for an open stream.",
                );
            props.add_info(STATUS, &readout.summary, InfoKind::Normal);
        });
        props.add_group(c"playback-settings", "Playback", |props| {
            let mut tracks = props.add_int_list(AUDIO_TRACK, "Audio Track");
            if K::VIDEO {
                tracks = tracks.int_item("None (video only)", 0);
            }
            for n in 1..=6 {
                tracks = tracks.int_item(&format!("Track {n}"), n);
            }
            tracks
                .long_description(if K::VIDEO {
                    "Play one track from the sender. If it’s missing, the lowest available track plays. Choose None when using separate Teleport RS Audio Track sources."
                } else {
                    "The track this source plays. Tick it under Separate audio tracks on the sending PC. To add a source for every track at once, use Split into separate faders in the Teleport RS source."
                })
                .on_modified(|receiver, props, settings| {
                    receiver.update_view(props, settings);
                    true
                });
            if K::VIDEO {
                props
                    .add_button(SPLIT, "Split into separate faders", |receiver, props| {
                        let settings = receiver.sink.source.settings();
                        if let Some(sender) = receiver.sender(settings.view())
                            && sender.tracks.count_ones() > 1
                        {
                            receiver.split.prepare(settings.view(), sender);
                        }
                        receiver.update_view(props, settings.view());
                        true
                    })
                    .long_description(
                        "Add a Teleport RS Audio Track source for each track the sender sends, so each gets its own fader in the Audio Mixer. This source’s Audio Track is set to None, so nothing plays twice.",
                    );
                props.add_info(SPLIT_INFO, "", InfoKind::Normal);
            }
            props
                .add_bool(MONITOR_ONLY, "Play Only on This PC (Monitoring)")
                .long_description(
                    "Hear alerts on your monitoring device without sending them back. This removes the source from all stream and recording tracks. Turn it off to restore them.",
                );
            props.add_info(ECHO, &readout.echo, InfoKind::Warning)
                .visible(!readout.echo.is_empty());
            if K::VIDEO {
                props.add_info(DOUBLED, "", InfoKind::Warning);
            }
        });
        if K::VIDEO {
            props.add_group(SYNC_GROUP, "Sync local devices with the stream", |props| {
                props.add_bool(lineup::ENABLED, "Delay mic and camera")
                    .long_description(
                        "Keep the delay picked when the stream connects. Turn off to remove it without clearing your device choices.",
                    )
                    .on_modified(|receiver, props, settings| {
                        receiver.update_resync(props, settings);
                        true
                    });
                props.add_button(RESYNC, "Resync", |receiver, props| {
                    let settings = receiver.sink.source.settings();
                    if let Some(delay) = receiver.resync_delay(settings.view()) {
                        receiver.sink.sync.resync(delay);
                    }
                    receiver.update_resync(props, settings.view());
                    if let Some(status) = props.get(STATUS) {
                        status.set_description(&receiver.readout().summary);
                    }
                    true
                })
                .long_description(
                    "Match the selected devices to the current playback delay now. The camera may blink once. Click OK to apply device changes first.",
                );
                lineup::devices(props, self.sink.source.settings().view(), Self::update_resync);
                props.add_info(
                    SYNC_OFF,
                    "Off while <b>Show frames immediately</b> is on, under <b>Show Advanced</b>.",
                    InfoKind::Normal,
                );
            });
        }
        crate::advanced_group(props, |props| {
            props
                .add_text(MANUAL_ADDRESS, "Manual Address", TextKind::Default)
                .long_description(
                    "Enter the sender’s IP and port, for example 192.168.1.20:7000. Clear this field to use the Stream list again.",
                )
                // Not on every keystroke: OBS builds the view again, and the
                // cursor jumps to the end of the field.
                .on_modified(|receiver, props, settings| receiver.update_view(props, settings));
            crate::interface_list(props, INTERFACE, "Connect From", "Any interface")
                .long_description(
                    "Choose a specific connection to receive over, such as Ethernet.",
                );
            if K::VIDEO {
                let mut list = props.add_list(HOLD, "On disconnect");
                for (label, value) in HOLDS {
                    list = list.item(label, value);
                }
                list.long_description(
                    "Hold the last frame to cover short interruptions. After the hold ends, the source becomes transparent.",
                );
                props
                    .add_bool(UNBUFFERED, "Show frames immediately")
                    .long_description(
                        "Leave off for smoother video and automatic mic and camera sync. Turning this on reduces delay but can cause stutter and disables local sync.",
                    )
                    .on_modified(|receiver, props, settings| {
                        let immediate = settings.bool(UNBUFFERED);
                        receiver.update_resync(props, settings);
                        if let Some(sync) = props.get(SYNC_GROUP) {
                            sync.set_enabled(!immediate);
                        }
                        if let Some(why) = props.get(SYNC_OFF) {
                            why.set_visible(immediate);
                        }
                        true
                    });
            }
            if let Some(stats) = readout.statistics {
                props.add_info(STATISTICS, &stats, InfoKind::Normal);
            }
        });
        crate::help_link(props);
    }
}

/// The Stream list's first entry: receive nothing.
const NO_STREAM: &str = "None (not receiving)";

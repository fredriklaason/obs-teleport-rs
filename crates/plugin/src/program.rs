//! Tools → Teleport RS: senders for the main canvas (program) and for any
//! extra canvas the user ticks, such as a vertical one (docs/DESIGN.md §6).
//!
//! Each sent canvas is a [`Route`]: one sender, a raw output for JPEG, an
//! encoded output for H.264/HEVC, and raw taps on the chosen audio mixes. An
//! output captures only while its route has a receiver; while it captures,
//! OBS locks its output settings (the help of the dialog's first box says so).
//!
//! The program route can instead read JPEG's frames straight from the
//! canvas, a tick sooner ([`obs::MainReadback`], "Faster Frame Capture"),
//! falling back to the raw output where that cannot work.
//!
//! The dialog is the setup of both PCs: it also adds a stream to a scene
//! ([`crate::add_stream`]), and shows the sender's settings only while this
//! OBS sends.

use std::ffi::{CStr, CString};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use engine::SenderConfig;
use engine::proto::Codec;
use obs::{
    CanvasHandle, Data, DataRef, EncodedOutput, InfoTable, Level, MainReadback, OutputHandle,
    OutputRef, Packet, Properties, PropertiesView, RawAudioTap, RawOutput, SettingsSource,
    SourceRef, VideoFormat, VideoFrame, VideoRef,
};

use crate::encoding::{self, Encoding};
use crate::sender::{self, Progress, Slot};
use crate::{ADVANCED, add_stream, bridge};

pub const RAW_OUTPUT_ID: &CStr = c"obs-teleport-rs-output";
pub const ENCODED_OUTPUT_ID: &CStr = c"obs-teleport-rs-encoded-output";
pub const SETTINGS_ID: &CStr = c"obs-teleport-rs-settings";

const ENABLED: &CStr = c"enabled";
/// Send the ticked tracks; off sends track 1 alone.
const SEPARATE_TRACKS: &CStr = c"separate-tracks";
const TRACKS: [&CStr; 6] = [
    c"track-1", c"track-2", c"track-3", c"track-4", c"track-5", c"track-6",
];
const CANVASES: &CStr = c"canvases";
/// "Faster Frame Capture": read the program's JPEG frames from the canvas.
/// On by default since 1.9; a saved choice, on or off, is kept.
pub const FAST_CAPTURE: &CStr = c"fast-capture";
/// How long after staging a frame to read it back, in ms.
pub const FAST_CAPTURE_AFTER: &CStr = c"fast-capture-after-ms";
/// Send full-chroma I444 (4:4:4) from Faster Frame Capture even when OBS's
/// global output format is NV12.
pub const FAST_CAPTURE_FULL_CHROMA: &CStr = c"fast-capture-444";
const DEFAULT_FAST_CAPTURE_AFTER_MS: i64 = 2;
/// Route key and output name of the main canvas.
const PROGRAM: &str = "program";

/// Settings key of the "send this canvas" box.
fn canvas_key(uuid: &str) -> CString {
    CString::new(format!("canvas-{uuid}")).unwrap_or_default()
}

const TRACK_1: u8 = 0b1;

/// The mixes to send, as `SenderConfig::audio_tracks` bits.
fn audio_tracks(settings: DataRef<'_>) -> u8 {
    if settings.bool(SEPARATE_TRACKS) {
        ticked_tracks(settings)
    } else {
        TRACK_1
    }
}

fn ticked_tracks(settings: DataRef<'_>) -> u8 {
    TRACKS
        .iter()
        .enumerate()
        .filter(|(_, key)| settings.bool(key))
        .fold(0, |bits, (i, _)| bits | 1 << i)
}

/// Turns Separate audio tracks on in settings from before it existed, unless
/// they send track 1 alone: they keep sending what they sent.
fn keep_old_tracks(settings: DataRef<'_>) {
    if !settings.is_set(SEPARATE_TRACKS) && ticked_tracks(settings) != TRACK_1 {
        settings.set_bool(SEPARATE_TRACKS, true);
    }
}

/// With Separate audio tracks off, ticks track 1 alone and saves no choice.
/// A version from before it reads only the ticks, so it sends the same, and
/// tracks ticked there count again here ([`keep_old_tracks`]).
fn tick_sent_tracks(settings: DataRef<'_>) {
    if settings.bool(SEPARATE_TRACKS) {
        return;
    }
    settings.unset(SEPARATE_TRACKS);
    for (i, key) in TRACKS.iter().enumerate() {
        if settings.bool(key) != (i == 0) {
            settings.set_bool(key, i == 0);
        }
    }
}

/// What a route owns in OBS. Released by [`Route::close`] on the apply
/// thread, never by an output callback that holds the last `Arc<Route>`:
/// destroying an output waits for its end thread, which may wait for the
/// callback.
struct Parts {
    // Held for their drop, which destroys the outputs.
    _raw: OutputHandle,
    _encoded: OutputHandle,
    /// Declared last so it drops last: an output's end thread still uses
    /// the canvas's video until `obs_output_destroy` has joined it.
    canvas: Option<CanvasHandle>,
}

/// One sent canvas.
struct Route {
    key: String,
    parts: Mutex<Option<Parts>>,
    /// The outputs in `parts`, valid until `close`.
    raw: OutputRef,
    encoded: OutputRef,
    /// Whether we asked each output to capture. OBS's `active` stays true
    /// until a stop's end thread finishes, so it cannot tell a restart is
    /// needed.
    raw_capturing: Arc<Mutex<bool>>,
    encoded_capturing: Arc<Mutex<bool>>,
    sender: Slot,
    /// How video is captured, and the readback while one runs.
    video: Mutex<Video>,
    /// What the encoded output encodes with on its next start.
    encoding: Mutex<Option<Encoding>>,
    /// The encoded stream's description, from its last start.
    stream: Mutex<Option<encoding::Stream>>,
    audio: Mutex<Vec<RawAudioTap>>,
}

/// Configuration for [`MainReadback`] ("Faster Frame Capture").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FastCapture {
    after: Duration,
    full_chroma: bool,
}

/// What a route's video capture should be, and the readback if it runs.
struct Video {
    /// A receiver takes video.
    on: bool,
    codec: Codec,
    /// Read JPEG's frames from the canvas with these settings.
    fast: Option<FastCapture>,
    readback: Option<MainReadback>,
    /// Counts readbacks started: tags a fallback with the one it is for.
    readback_id: u64,
    /// The readback stalled OBS's render ([`obs::READBACK_STALLED`]): keep
    /// OBS's raw output until the Faster Frame Capture settings change or
    /// no receiver takes video.
    stalled: bool,
    /// Why Faster Frame Capture fell back to OBS's raw output, if it did.
    fallback_reason: Option<String>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Route {
    fn new(key: &str, canvas: Option<CanvasHandle>) -> Option<Arc<Route>> {
        let name = CString::new(key).ok()?;
        let raw = OutputHandle::create(RAW_OUTPUT_ID, &name)?;
        let encoded = OutputHandle::create(ENCODED_OUTPUT_ID, &name)?;
        Some(Arc::new(Route {
            key: key.to_owned(),
            raw: raw.output(),
            encoded: encoded.output(),
            parts: Mutex::new(Some(Parts {
                _raw: raw,
                _encoded: encoded,
                canvas,
            })),
            raw_capturing: Arc::new(Mutex::new(false)),
            encoded_capturing: Arc::new(Mutex::new(false)),
            sender: Slot::new(),
            video: Mutex::new(Video {
                on: false,
                codec: Codec::Jpeg,
                fast: None,
                readback: None,
                readback_id: 0,
                stalled: false,
                fallback_reason: None,
            }),
            encoding: Mutex::new(None),
            stream: Mutex::new(None),
            audio: Mutex::new(Vec::new()),
        }))
    }

    /// The canvas's current video, or OBS's main video; `None` once closed.
    /// Read it before each start: a video reset replaces it.
    fn video_ref(&self) -> Option<VideoRef> {
        match lock(&self.parts).as_ref()?.canvas.as_ref() {
            Some(canvas) => canvas.video(),
            None => VideoRef::main(),
        }
    }

    /// Starts, restarts or stops the sender; `None` stops. `fast` reads
    /// JPEG's frames from the canvas instead of the raw output.
    fn apply(
        self: &Arc<Self>,
        config: Option<SenderConfig>,
        encoding: Option<Encoding>,
        fast: Option<FastCapture>,
    ) {
        let codec = config.as_ref().map_or(Codec::Jpeg, |c| c.codec);
        // A new encoder or bitrate needs the output restarted: drop the
        // receivers, which reconnect to the restarted sender.
        let changed = {
            let mut current = lock(&self.encoding);
            let changed = *current != encoding;
            *current = encoding;
            changed
        };
        if changed {
            self.stop();
        }
        // A Faster Frame Capture change switches capture at once if a
        // receiver takes video. A new codec restarts the sender, which
        // reports its receivers again: until then, nothing captures.
        self.capture_video(|video| {
            if video.codec != codec {
                video.on = false;
            }
            if video.fast != fast {
                video.readback = None;
                video.stalled = false;
                video.fallback_reason = None;
            }
            video.codec = codec;
            video.fast = fast;
        });
        let tracks = config.as_ref().map_or(0, |c| c.audio_tracks);
        let route = Arc::downgrade(self);
        // A stopped sender reports no receivers before the next one starts,
        // which stops capture; the new sender starts it again when a
        // receiver connects. Video runs for receivers that take it, the
        // audio taps for any receiver: an audio-only one needs no video.
        self.sender.set(config, move |receivers| {
            if let Some(route) = route.upgrade() {
                route.capture_video(|video| video.on = receivers.video > 0);
                if receivers.all > 0 {
                    route.start_audio(tracks);
                } else {
                    route.stop_audio();
                }
            }
        });
    }

    fn stop(self: &Arc<Self>) {
        self.sender.set(None, |_| {});
        self.capture_video(|video| video.on = false);
        self.stop_audio();
    }

    /// Changes what video capture should be, then makes it so: the codec's
    /// output while a receiver takes video, or for JPEG with `fast` the
    /// canvas read back, falling back to the raw output where that cannot
    /// work. Held across the change, so receiver counts and settings
    /// changes cannot interleave.
    fn capture_video(self: &Arc<Self>, change: impl FnOnce(&mut Video)) {
        let mut video = lock(&self.video);
        change(&mut video);
        // A stall may have been a passing one: the next receiver tries again.
        if !video.on {
            video.stalled = false;
            video.fallback_reason = None;
        }
        let jpeg = video.codec == Codec::Jpeg;
        if !jpeg || video.fast.is_none() {
            video.fallback_reason = None;
        }
        let readback = video.on && jpeg && video.fast.is_some() && !video.stalled;
        if !readback {
            // Joins its thread, which may be pushing a frame: nothing it
            // pushes through waits on this lock.
            video.readback = None;
        }
        let mut raw = video.on && jpeg && !readback;
        if readback && video.readback.is_none() {
            capture(&self.key, self.raw, &self.raw_capturing, false);
            let fast = video.fast.unwrap_or(FastCapture {
                after: Duration::ZERO,
                full_chroma: false,
            });
            video.readback_id += 1;
            match self.start_readback(fast, video.readback_id) {
                Ok(started) => {
                    obs::log!(
                        Level::Info,
                        "{}: faster frame capture on ({}), reading back {} ms after staging",
                        self.key,
                        match started.format() {
                            obs::ReadbackFormat::Nv12 => "NV12 converted on the GPU",
                            obs::ReadbackFormat::I444 => "I444 (4:4:4) converted on the GPU",
                            obs::ReadbackFormat::Bgrx => "the canvas as BGRX",
                        },
                        fast.after.as_millis()
                    );
                    video.readback = Some(started);
                    video.fallback_reason = None;
                }
                Err(why) => {
                    obs::log!(
                        Level::Warning,
                        "{}: faster frame capture is unavailable ({why}); using OBS's raw output",
                        self.key
                    );
                    video.fallback_reason = Some(why);
                    raw = true;
                }
            }
        }
        capture(&self.key, self.raw, &self.raw_capturing, raw);
        capture(
            &self.key,
            self.encoded,
            &self.encoded_capturing,
            video.on && !jpeg,
        );
    }

    /// Reads OBS's frame back for JPEG as soon as it is drawn: NV12 or I444
    /// (4:4:4) at the output size, converted on the GPU as OBS converts it for
    /// its raw output (or, failing that, the canvas as BGRX).
    fn start_readback(
        self: &Arc<Self>,
        fast: FastCapture,
        id: u64,
    ) -> Result<MainReadback, String> {
        let route = Arc::downgrade(self);
        let fallback_route = Arc::downgrade(self);
        let sink = sender::ReadbackPush::new(
            move |push| {
                if let Some(route) = route.upgrade() {
                    route.sender.with(|s| push(s));
                }
            },
            move |reason| {
                // Must run off the readback mapper thread so stopping
                // `MainReadback` does not join itself.
                let route = fallback_route.clone();
                let reason = reason.to_owned();
                obs::queue_ui_task(move || {
                    if let Some(route) = route.upgrade() {
                        route.fallback_from_readback(id, &reason);
                    }
                });
            },
        );
        MainReadback::start(&self.key, fast.after, fast.full_chroma, sink)
    }

    /// Stops an active `MainReadback` that became unsupported mid-stream (e.g.
    /// OBS switched to 10-bit/HDR) and falls back to the raw output. Queued,
    /// so it can arrive after that readback was replaced: `id` says which
    /// readback it is for, and any other is left alone.
    fn fallback_from_readback(self: &Arc<Self>, id: u64, reason: &str) {
        let mut video = lock(&self.video);
        if video.readback.is_none() || video.readback_id != id {
            return;
        }
        obs::log!(
            Level::Warning,
            "{}: faster frame capture became unavailable ({reason}); falling back to OBS's raw output",
            self.key
        );
        video.readback = None;
        video.stalled |= reason == obs::READBACK_STALLED;
        video.fallback_reason = Some(reason.to_owned());
        let raw = video.on && video.codec == Codec::Jpeg;
        capture(&self.key, self.raw, &self.raw_capturing, raw);
    }

    /// Stops and releases the outputs, then the canvas, on this thread.
    /// After this the route only drops plain memory, wherever its last
    /// `Arc` goes.
    fn close(self: &Arc<Self>) {
        self.stop();
        let parts = lock(&self.parts).take();
        drop(parts);
        // The outputs are gone, so no stop callback will remove the taps.
        self.stop_audio();
    }

    /// Taps every mix in `tracks` (the sender's), unless already tapping.
    /// Called with the receiver counts, which the engine reports one at a
    /// time; a new sender reports none first, so its tracks replace the
    /// old ones.
    fn start_audio(self: &Arc<Self>, tracks: u8) {
        if !lock(&self.audio).is_empty() {
            return;
        }
        let mut taps = Vec::new();
        for mix in 0..TRACKS.len() {
            if tracks & (1 << mix) == 0 {
                continue;
            }
            let route = Arc::downgrade(self);
            if let Some(tap) = RawAudioTap::new(mix, move |audio| {
                if let Some(route) = route.upgrade() {
                    route
                        .sender
                        .with(|s| sender::push_audio(s, mix as u8, audio));
                }
            }) {
                taps.push(tap);
            }
        }
        let old = std::mem::replace(&mut *lock(&self.audio), taps);
        drop(old);
    }

    fn stop_audio(&self) {
        // Dropped outside the lock: removing a tap waits for its callback.
        let taps = std::mem::take(&mut *lock(&self.audio));
        drop(taps);
    }
}

/// Starts or stops `output`'s capture. `capturing` records our request, so a
/// receiver that arrives while a stop is still finishing restarts capture:
/// `obs_output_start` waits for the stop. It is held across the start or
/// stop, so a sender's receiver count and a settings change cannot
/// interleave and leave the output running with no one to send to.
fn capture(key: &str, output: OutputRef, capturing: &Mutex<bool>, on: bool) {
    let mut capturing = lock(capturing);
    if on {
        if !*capturing {
            *capturing = output.start();
            if !*capturing {
                obs::log!(Level::Warning, "{key}: output could not start");
            }
        }
    } else {
        *capturing = false;
        output.stop();
    }
}

/// Every route, program first. Outputs find theirs by name.
static ROUTES: Mutex<Vec<Arc<Route>>> = Mutex::new(Vec::new());

fn route(output: OutputRef) -> Option<Arc<Route>> {
    let name = output.name();
    lock(&ROUTES).iter().find(|r| r.key == name).cloned()
}

/// Serializes `apply`: the dialog calls it on the UI thread, canvas signals
/// on the canvas-watch thread.
static APPLY: Mutex<()> = Mutex::new(());

/// Starts, restarts or stops every route for these settings: the program,
/// and each extra canvas that is ticked and exists.
pub fn apply(settings: DataRef<'_>) {
    let _serial = lock(&APPLY);
    let enabled = settings.bool(ENABLED);
    let codec = encoding::codec(settings);
    let tracks = audio_tracks(settings);
    let base = enabled
        .then(|| sender::sender_config(settings, codec, true, tracks))
        .flatten();
    let encoding = encoding::encoding(settings);
    let fast = settings.bool(FAST_CAPTURE).then(|| {
        let ms = settings.int(FAST_CAPTURE_AFTER).clamp(0, 16);
        FastCapture {
            after: Duration::from_millis(ms as u64),
            full_chroma: settings.bool(FAST_CAPTURE_FULL_CHROMA),
        }
    });

    let mut wanted: Vec<(String, Option<CanvasHandle>, Option<SenderConfig>)> =
        vec![(PROGRAM.to_owned(), None, base.clone())];
    for canvas in obs::extra_canvases() {
        if !settings.bool(&canvas_key(&canvas.uuid)) {
            continue;
        }
        let config = base.clone().map(|mut c| {
            c.id = format!("{}-{}", c.id, canvas.uuid);
            c.name = format!("{} ({})", c.name, canvas.name);
            // A fixed port belongs to the program sender.
            c.port = 0;
            c
        });
        wanted.push((
            canvas.uuid.clone(),
            CanvasHandle::by_uuid(&canvas.uuid),
            config,
        ));
    }

    // Stop routes no longer wanted, outside the routes lock.
    let removed: Vec<Arc<Route>> = {
        let mut routes = lock(&ROUTES);
        let (keep, removed) = std::mem::take(&mut *routes)
            .into_iter()
            .partition(|r| wanted.iter().any(|(key, ..)| *key == r.key));
        *routes = keep;
        removed
    };
    for route in removed {
        route.close();
    }

    for (key, canvas, config) in wanted {
        let existing = lock(&ROUTES).iter().find(|r| r.key == key).cloned();
        let route = match existing {
            Some(route) => route,
            None => {
                if key != PROGRAM && canvas.is_none() {
                    continue;
                }
                let Some(route) = Route::new(&key, canvas) else {
                    obs::log!(Level::Error, "{key}: could not create the outputs");
                    continue;
                };
                lock(&ROUTES).push(route.clone());
                route
            }
        };
        let encoding = encoding.clone().filter(|_| config.is_some());
        // The canvas read back is the main one: the program route's.
        let fast = fast.filter(|_| key == PROGRAM);
        route.apply(config, encoding, fast);
    }
}

/// Stops every route and releases the outputs. Call at `EXIT` or unload.
pub fn shutdown() {
    let routes = std::mem::take(&mut *lock(&ROUTES));
    for route in &routes {
        route.close();
    }
    drop(routes);
}

/// The receivers of every route, for the dialog.
fn receivers_text() -> String {
    let routes = lock(&ROUTES).clone();
    let mut table = InfoTable::default();
    if routes.is_empty() {
        table.row("Status", &["Not sending"]);
    }
    let mut progress = Progress::Off;
    for route in routes {
        progress = progress.max(route.sender.add_receivers(&mut table));
        if route.key == PROGRAM {
            let video = lock(&route.video);
            if video.on
                && video.codec == Codec::Jpeg
                && let (Some(fast), Some(reason)) = (video.fast, video.fallback_reason.as_deref())
            {
                let mut note =
                    format!("Normal OBS capture (Faster Frame Capture fell back: {reason})");
                if fast.full_chroma {
                    note.push_str("; Full colour (4:4:4) inactive");
                }
                table.row("Capture", &[&note]);
            }
        }
        if *lock(&route.encoded_capturing)
            && let Some(stream) = lock(&route.stream).as_ref()
            && let Some(rate) = &stream.rate
        {
            table.row(
                "Adaptive target",
                &[&format!("{:.1} Mbps", f64::from(rate.kbps()) / 1000.)],
            );
        }
    }
    match progress {
        // The dialog shows this only with the box ticked.
        Progress::Off => table.row("Next", &["Click OK to start sending."]),
        Progress::Waiting => {
            table.row(
                "Next",
                &["On the other PC, open Tools → Teleport RS and add this stream."],
            );
            if cfg!(target_os = "windows") {
                table.row(
                    "Not listed?",
                    &["Allow OBS through the Windows firewall on private networks."],
                );
            }
        }
        Progress::Failed | Progress::Connected => {}
    }
    table.finish()
}

/// (receiver address, tracks) of the audio this OBS's output sends.
pub fn sent_audio() -> Vec<(std::net::IpAddr, u8)> {
    let routes = lock(&ROUTES).clone();
    routes
        .iter()
        .flat_map(|r| r.sender.audio_receivers())
        .collect()
}

/// The echo warning: receiving sources that play on the tracks sent back to
/// the PC their audio comes from.
fn echo_text() -> String {
    let echoes = crate::receiver::echoes(&sent_audio());
    if echoes.is_empty() {
        return String::new();
    }
    let mut table = InfoTable::default();
    table.row(
        "Audio echo",
        &["Audio returns to the sender and plays twice on stream."],
    );
    for (name, tracks) in echoes {
        table.row("Source", &[&name, &crate::receiver::tracks_text(tracks)]);
    }
    table.row(
        "Fix",
        &["Enable Play Only on This PC for each source or clear the listed tracks in Advanced Audio Properties."],
    );
    table.finish()
}

/// Raw frames for JPEG. Video only: audio comes from the route's taps.
pub struct RawCanvasOutput {
    output: OutputRef,
    route: OnceLock<Weak<Route>>,
}

impl RawCanvasOutput {
    fn route(&self) -> Option<Arc<Route>> {
        self.route
            .get_or_init(|| {
                route(self.output)
                    .as_ref()
                    .map_or_else(Weak::new, Arc::downgrade)
            })
            .upgrade()
    }
}

impl RawOutput for RawCanvasOutput {
    const ID: &'static CStr = RAW_OUTPUT_ID;
    const NAME: &'static CStr = c"Teleport RS";
    const AUDIO: bool = false;

    fn create(_settings: DataRef<'_>, output: OutputRef) -> Self {
        RawCanvasOutput {
            output,
            route: OnceLock::new(),
        }
    }

    fn start(&self) -> bool {
        let Some(route) = self.route() else {
            return false;
        };
        // On every start: a video reset (resolution change, canvas reset)
        // frees the video this output was given before.
        let Some(video) = route.video_ref() else {
            return false;
        };
        self.output.set_video(video);
        if !self.output.can_begin_data_capture() {
            return false;
        }
        // Set on every start, at the current size: OBS keeps a conversion's
        // size, and the output size may have changed since the last capture.
        // Formats the JPEG path cannot read (10-bit, alpha) become I420.
        let format = self
            .output
            .native_video_format()
            .filter(|format| bridge::pixel_format(*format).is_some())
            .unwrap_or(VideoFormat::I420);
        self.output.set_video_conversion(format);
        self.output.begin_data_capture()
    }

    fn stop(&self, _ts: u64) {
        self.output.end_data_capture();
    }

    fn raw_video(&self, frame: &VideoFrame<'_>) {
        if let Some(route) = self.route() {
            route.sender.with(|s| sender::push_video(s, frame));
        }
    }
}

/// H.264/HEVC from an OBS encoder on the route's video.
pub struct EncodedCanvasOutput {
    output: OutputRef,
    route: OnceLock<Weak<Route>>,
}

impl EncodedCanvasOutput {
    fn route(&self) -> Option<Arc<Route>> {
        self.route
            .get_or_init(|| {
                route(self.output)
                    .as_ref()
                    .map_or_else(Weak::new, Arc::downgrade)
            })
            .upgrade()
    }
}

impl EncodedOutput for EncodedCanvasOutput {
    const ID: &'static CStr = ENCODED_OUTPUT_ID;
    const NAME: &'static CStr = c"Teleport RS (encoded)";

    fn create(output: OutputRef) -> Self {
        EncodedCanvasOutput {
            output,
            route: OnceLock::new(),
        }
    }

    fn start(&self) -> bool {
        let Some(route) = self.route() else {
            return false;
        };
        let Some(encoding) = lock(&route.encoding).clone() else {
            return false;
        };
        let Some(video) = route.video_ref() else {
            return false;
        };
        let Some(info) = encoding::start_encoder(self.output, &encoding, video) else {
            return false;
        };
        *lock(&route.stream) = Some(info);
        self.output.begin_data_capture()
    }

    fn stop(&self, _ts: u64) {
        self.output.end_data_capture();
    }

    fn encoded_packet(&self, packet: &Packet<'_>) {
        let Some(route) = self.route() else {
            return;
        };
        // The encoder's parameter sets may appear only with its first
        // keyframe (VideoToolbox, NVENC): read them until we have them.
        let (video, adaptive) = {
            let mut stream = lock(&route.stream);
            let Some(active) = stream.as_mut() else {
                return;
            };
            let info = &mut active.info;
            if packet.keyframe
                && info.extradata.is_empty()
                && let Some(extradata) = self.output.video_extra_data()
            {
                info.extradata = extradata;
            }
            (info.clone(), active.rate.is_some())
        };
        let mut change = None;
        route.sender.with(|s| {
            s.push_packet(&video, packet.data, packet.keyframe, packet.timestamp_ns);
            if adaptive && let Some(active) = lock(&route.stream).as_mut() {
                change = active.rate.as_mut().and_then(|rate| rate.update(s));
            }
        });
        if let Some(kbps) = change {
            self.output.update_video_bitrate(kbps);
            obs::log!(Level::Info, "adjusted bitrate to {kbps} kbps");
        }
    }
}

/// Holds the program sender's settings for Tools → Teleport RS.
pub struct SettingsDialog {
    source: SourceRef,
}

impl SettingsDialog {
    /// The settings as they are now, edits in an open dialog included.
    pub fn settings(&self) -> Data {
        self.source.settings()
    }
}

/// Shows the sender's settings while the box to send is ticked.
fn show_sending(props: &PropertiesView<'_>, settings: DataRef<'_>) {
    for name in [sender::STREAM_GROUP, CANVASES, ADVANCED] {
        if let Some(property) = props.get(name) {
            property.set_visible(settings.bool(ENABLED));
        }
    }
    crate::show_advanced(props, settings);
}

fn track_properties(props: &mut Properties<SettingsDialog>) {
    props
        .add_bool(SEPARATE_TRACKS, "Separate audio tracks")
        .long_description(
            "Off sends track 1, the normal OBS stream mix. Turn it on to choose tracks. On the other PC, Split into separate faders in the Teleport RS source then gives each its own fader. Each stereo track uses ~3 Mbit/s.",
        )
        .on_modified(|_, props, settings| {
            for key in TRACKS {
                if let Some(track) = props.get(key) {
                    track.set_visible(settings.bool(SEPARATE_TRACKS));
                }
            }
            true
        });
    for (i, key) in TRACKS.iter().enumerate() {
        props.add_bool(key, &format!("Track {}", i + 1));
    }
}

impl SettingsSource for SettingsDialog {
    const ID: &'static CStr = SETTINGS_ID;
    const NAME: &'static CStr = c"Teleport RS";

    fn create(settings: DataRef<'_>, source: SourceRef) -> Self {
        keep_old_tracks(settings);
        SettingsDialog { source }
    }

    fn update(&self, settings: DataRef<'_>) {
        add_stream::forget(settings);
        tick_sent_tracks(settings);
        apply(settings);
    }

    fn defaults(settings: DataRef<'_>) {
        settings.set_default_bool(ENABLED, false);
        sender::sender_defaults(settings);
        encoding::defaults(settings);
        settings.set_default_bool(SEPARATE_TRACKS, false);
        settings.set_default_bool(TRACKS[0], true);
        settings.set_default_bool(FAST_CAPTURE, true);
        settings.set_default_int(FAST_CAPTURE_AFTER, DEFAULT_FAST_CAPTURE_AFTER_MS);
        settings.set_default_bool(FAST_CAPTURE_FULL_CHROMA, false);
    }

    fn properties(&self, props: &mut Properties<Self>) {
        props.defer_update();
        crate::version_header(props);
        props
            .add_bool(ENABLED, "Send this OBS's output")
            .long_description(
                "Share your Program view and its sound with another PC. Encoding starts when a receiver connects. While video is sent, OBS can lock its Output settings.",
            )
            .on_modified(|_, props, settings| {
                show_sending(props, settings);
                true
            });
        props.add_group(sender::STREAM_GROUP, "Stream", |props| {
            sender::name_properties(props, "this computer's name");
            encoding::properties(props);
            track_properties(props);
            sender::status_properties(props, self, |_| receivers_text(), Some(echo_text));
        });
        let canvases = obs::extra_canvases();
        if !canvases.is_empty() {
            props.add_group(CANVASES, "Send as separate streams", |props| {
                for canvas in canvases {
                    props
                        .add_bool(&canvas_key(&canvas.uuid), &canvas.name)
                        .long_description(
                            "Shares this canvas as its own stream with the same codec, audio tracks and security. Each connected canvas encodes and uses bandwidth separately.",
                        );
                }
            });
        }
        sender::advanced_properties(props, |props| {
            encoding::advanced_properties(props);
            sender::advanced_jpeg_properties(props);
            props
                .add_bool(FAST_CAPTURE, "Faster Frame Capture")
                .long_description(
                    "Reads JPEG frames straight from the GPU about one frame (~15 ms) earlier than normal OBS capture, so receivers play about 15 ms sooner. Needs an 8-bit format. Falls back to normal capture automatically if unavailable or if reading back keeps OBS's render waiting. Changes apply when you click OK.",
                )
                .on_modified(|_, props, settings| {
                    encoding::show_codec_settings(props, settings);
                    true
                });
            props
                .add_int(FAST_CAPTURE_AFTER, "Read Back After (ms)", 0, 16, 1)
                .long_description(
                    "Wait before mapping the GPU frame (each +1 ms adds 1 ms of latency). Lower values reduce delay but can stall OBS’s render thread on a busy GPU; sustained heavy stalls back off automatically. Raise this if OBS reports rendering lag.",
                );
            props
                .add_bool(
                    FAST_CAPTURE_FULL_CHROMA,
                    "Full colour (4:4:4) — best on 2.5 GbE",
                )
                .long_description(
                    "Keeps full chroma resolution instead of 4:2:0 for much sharper coloured HUD text and thin UI lines. Uses ~30% more bandwidth (~640 Mbit/s at 1440p60 Q90 — still less than 4:2:0 Q95); recommended on 2.5 GbE.",
                );
        });
        add_stream::properties(props);
        crate::help_link(props);
    }
}

//! The three async sender filters, and the settings and sender slot they
//! share with the program and Any Source senders.

use std::ffi::CStr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

use engine::media::jpeg::Tolerance;
use engine::media::{OwnedFrame, PixelFormat};
use engine::proto::Codec;
use engine::{PairingCode, Sender, SenderConfig};
use obs::{
    AudioFrame, ColorParams, DataRef, Filter, FilterKind, InfoKind, InfoTable, Level, Properties,
    ReadbackFormat, ReadbackPlane, SourceRef, SourceSignal, TextKind, VideoFrame,
};

use crate::lifecycle::Lifecycle;
use crate::{ADVANCED, bridge};

pub const FILTER_ID: &CStr = c"obs-teleport-rs-filter";
pub const VIDEO_FILTER_ID: &CStr = c"obs-teleport-rs-video-filter";
pub const AUDIO_FILTER_ID: &CStr = c"obs-teleport-rs-audio-filter";
const IDENTIFIER: &CStr = c"identifier";
pub const QUALITY: &CStr = c"quality";
const QUALITY_WARNING: &CStr = c"quality-warning";
pub const ADAPTIVE_QUALITY: &CStr = c"adaptive-quality";
/// "Skip still areas that only flicker": tiles that differ from what
/// receivers hold only by capture noise are not sent.
pub const SKIP_NOISE: &CStr = c"skip-noise";
pub const STREAM_GROUP: &CStr = c"stream-settings";
const PORT: &CStr = c"port";
const INTERFACE: &CStr = c"interface";
/// Stable sender id, generated once and kept in the settings.
const SENDER_ID: &CStr = c"sender-id";
const RECEIVERS: &CStr = c"receivers";
const ECHO: &CStr = c"echo";
const SECURITY: &CStr = c"security";
const PAIRING_CODE: &CStr = c"pairing-code";
const PAIRED: &str = "paired";
const OPEN: &str = "open";

/// JPEG quality above which bandwidth grows a lot for little visible gain.
const QUALITY_WARN_ABOVE: i64 = 90;

/// A filter's stream: its name, pairing code and current receivers.
pub fn stream_properties<S: 'static>(
    props: &mut Properties<S>,
    source: &S,
    status: fn(&S) -> String,
) {
    props.add_group(STREAM_GROUP, "Stream", |props| {
        name_properties(props, "the source's name and this computer's");
        status_properties(props, source, status, None);
    });
}

/// The stream's name (`default` when blank) and, while Security is Paired,
/// its code.
pub fn name_properties<S: 'static>(props: &mut Properties<S>, default: &str) {
    props
        .add_text(IDENTIFIER, "Stream Name", TextKind::Default)
        .long_description(&format!(
            "Choose a name you'll recognize on the other PC, like Gaming PC or Webcam. Leave blank to use {default}."
        ));
    props
        .add_text(PAIRING_CODE, "Pairing Code", TextKind::Password)
        .long_description(
            "Copy this code to the receiving PC. Keep it off stream. Clearing it creates a new code and disconnects all receivers.",
        )
        .on_modified(|_, _, settings| {
            let before = settings.string(PAIRING_CODE);
            pairing_code(settings);
            settings.string(PAIRING_CODE) != before
        });
}

/// Current receivers, and the echo warning if there is one. Refresh only
/// reads the running sender, leaving any pending edits in the dialog alone.
pub fn status_properties<S: 'static>(
    props: &mut Properties<S>,
    source: &S,
    status: fn(&S) -> String,
    echo: Option<fn() -> String>,
) {
    props.add_info(RECEIVERS, &status(source), InfoKind::Normal);
    if let Some(echo) = echo {
        let warning = echo();
        props
            .add_info(ECHO, &warning, InfoKind::Warning)
            .visible(!warning.is_empty());
    }
    props.add_button(c"refresh", "Refresh status", move |source, props| {
        if let Some(info) = props.get(RECEIVERS) {
            info.set_description(&status(source));
        }
        if let (Some(echo), Some(info)) = (echo, props.get(ECHO)) {
            let warning = echo();
            info.set_description(&warning);
            info.set_visible(!warning.is_empty());
        }
        true
    });
}

pub fn jpeg_properties<S: 'static>(props: &mut Properties<S>) {
    jpeg_properties_with_hint(props, false);
}

pub fn program_jpeg_properties<S: 'static>(props: &mut Properties<S>) {
    jpeg_properties_with_hint(props, true);
}

fn jpeg_properties_with_hint<S: 'static>(props: &mut Properties<S>, has_full_chroma: bool) {
    props
        .add_int_slider(QUALITY, "JPEG Quality", 1, 100, 1)
        .long_description(
            "Start at 90 on gigabit Ethernet (~490 Mbit/s at 1440p60). Lower it if frames drop or on Wi-Fi. Above 90, bandwidth grows rapidly (~750 Mbit/s at 95, ~1.4 Gbit/s at 100 at 1440p60).",
        )
        .on_modified(|_, props, settings| show_quality_warning(props, settings));
    props.add_info(
        QUALITY_WARNING,
        if has_full_chroma {
            "Above 90, bandwidth jumps sharply (~50% more at 95). For sharper coloured HUD text on 2.5 GbE, try Quality 90 with Full colour (4:4:4) under Show Advanced → Faster Frame Capture."
        } else {
            "Above 90, small gains in detail use much more bandwidth (~50% more at 95; almost triple at 100)."
        },
        InfoKind::Warning,
    );
}

pub fn advanced_jpeg_properties<S: 'static>(props: &mut Properties<S>) {
    props
        .add_bool(ADAPTIVE_QUALITY, "Lower quality to avoid drops")
        .long_description(
            "Temporarily steps JPEG quality down (as low as 70, or your setting if lower) when the network backs up, then climbs back once clear. One slow video receiver lowers quality for all receivers.",
        );
    props
        .add_bool(SKIP_NOISE, "Skip still areas that only flicker (experimental)")
        .long_description(
            "Areas of the picture that did not change are never sent again. With this on, areas that changed only by faint flicker (up to 2 brightness levels) are skipped too and refreshed about every 2 seconds, which saves bandwidth and CPU when much of the picture is nearly still. The cost: a smooth gradient or soft light that moves slowly can trail behind in steps of one brightness level.",
        );
}

pub fn show_quality_warning(props: &obs::PropertiesView<'_>, settings: DataRef<'_>) -> bool {
    let Some(warning) = props.get(QUALITY_WARNING) else {
        return false;
    };
    let jpeg = props.get(QUALITY).is_some_and(|p| p.is_visible());
    let warn = jpeg && settings.int(QUALITY) > QUALITY_WARN_ABOVE;
    let changed = warning.is_visible() != warn;
    warning.set_visible(warn);
    changed
}

pub fn advanced_properties<S: 'static>(
    props: &mut Properties<S>,
    extra: impl FnOnce(&mut Properties<S>),
) {
    crate::advanced_group(props, |props| {
        props
            .add_list(SECURITY, "Security")
            .item("Open — no encryption", OPEN)
            .item("Paired — encrypted", PAIRED)
            .long_description(
                "Open lets anyone on your network connect. On a shared network, choose Paired: a pairing code appears under Stream Name. Give it only to your receivers.",
            )
            .on_modified(|_, props, settings| {
                let paired = settings.string(SECURITY) != OPEN;
                if let Some(code) = props.get(PAIRING_CODE) {
                    code.set_visible(paired);
                }
                if paired {
                    pairing_code(settings);
                }
                true
            });
        props
            .add_int(PORT, "Port", 0, u16::MAX.into(), 1)
            .long_description(
                "Leave at 0 to choose a free TCP port. Set a fixed port if you use Manual Address or a firewall rule.",
            );
        crate::interface_list(props, INTERFACE, "Network Interface", "All interfaces")
            .long_description("Choose a specific connection to send over, such as Ethernet.");
        extra(props);
    });
}

pub fn sender_defaults(settings: DataRef<'_>) {
    settings.set_default_string(IDENTIFIER, "");
    settings.set_default_int(QUALITY, QUALITY_WARN_ABOVE);
    settings.set_default_bool(ADAPTIVE_QUALITY, false);
    settings.set_default_bool(SKIP_NOISE, false);
    settings.set_default_bool(ADVANCED, false);
    settings.set_default_int(PORT, 0);
    settings.set_default_string(INTERFACE, "");
    settings.set_default_string(SECURITY, OPEN);
    settings.set_default_string(PAIRING_CODE, "");
}

/// The pairing code in the settings, after replacing a missing or invalid one
/// with a new random code, so the code persists with the settings.
fn pairing_code(settings: DataRef<'_>) -> Option<PairingCode> {
    if let Some(code) = PairingCode::parse(&settings.string(PAIRING_CODE)) {
        return Some(code);
    }
    match PairingCode::generate() {
        Ok(code) => {
            settings.set_string(PAIRING_CODE, &code.to_string());
            Some(code)
        }
        Err(e) => {
            obs::log!(Level::Error, "cannot generate a pairing code: {e}");
            None
        }
    }
}

/// The sender these settings describe. Gives the settings an id (and in
/// Paired mode a code) first if they have none, so both persist with them.
/// `None` if Paired mode has no code: never fall back to Open.
pub fn sender_config(
    settings: DataRef<'_>,
    codec: Codec,
    has_video: bool,
    audio_tracks: u8,
) -> Option<SenderConfig> {
    let mut id = settings.string(SENDER_ID);
    if id.is_empty() {
        id = uuid::Uuid::new_v4().to_string();
        settings.set_string(SENDER_ID, &id);
    }
    let mut name = settings.string(IDENTIFIER).trim().to_owned();
    if name.is_empty() {
        name = default_name();
    }
    let pairing = if settings.string(SECURITY) == OPEN {
        None
    } else {
        Some(pairing_code(settings)?)
    };
    Some(SenderConfig {
        id,
        name,
        port: u16::try_from(settings.int(PORT)).unwrap_or(0),
        bind: settings.string(INTERFACE).parse().ok(),
        pairing,
        codec,
        quality: settings.int(QUALITY).clamp(1, 100) as u8,
        adaptive_quality: settings.bool(ADAPTIVE_QUALITY),
        has_video,
        audio_tracks,
        tile_tolerance: if settings.bool(SKIP_NOISE) {
            Tolerance::NOISE
        } else {
            Tolerance::EXACT
        },
    })
}

/// The name a filter's sender goes by when Stream Name is blank: "sync
/// (Fredrik's MacBook Pro)", so it is not taken for the program.
fn filter_name(source: &str) -> String {
    match source.trim() {
        "" => default_name(),
        source => format!("{source} ({})", default_name()),
    }
}

/// The name a sender goes by when Stream Name is blank: the name people know
/// the computer by, looked up once.
fn default_name() -> String {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        // The lookups call into the OS; a panic must not unwind into OBS.
        let found = std::panic::catch_unwind(|| {
            let person = whoami::fallible::realname()
                .ok()
                .filter(|n| !n.trim().is_empty())
                .or_else(|| whoami::fallible::username().ok());
            let device = whoami::fallible::devicename()
                .unwrap_or_else(|_| gethostname::gethostname().to_string_lossy().into_owned());
            friendly_name(&device, person.as_deref())
        });
        found
            .ok()
            .flatten()
            .unwrap_or_else(|| "Teleport RS".to_owned())
    })
    .clone()
}

/// The device's name as people know it. macOS gives its computer name
/// ("Fredrik's MacBook Pro") and Linux its pretty hostname when set; a
/// bare hostname loses its `.local`. A name Windows generated at setup
/// (DESKTOP-4F7G2K1, LAPTOP-…) means nothing to anyone, so it becomes
/// "<first name>'s PC" (or laptop) when the account has a name.
fn friendly_name(device: &str, person: Option<&str>) -> Option<String> {
    let device = device.trim().trim_end_matches(".local");
    let generated = device.split_once('-').and_then(|(prefix, rest)| {
        let kind = match prefix.to_ascii_uppercase().as_str() {
            "DESKTOP" => "PC",
            "LAPTOP" => "laptop",
            _ => return None,
        };
        (rest.len() == 7 && rest.chars().all(|c| c.is_ascii_alphanumeric())).then_some(kind)
    });
    let first = person
        .and_then(|p| p.split_whitespace().next())
        .map(|first| {
            let mut chars = first.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        });
    match (generated, first) {
        (Some(kind), Some(first)) => Some(format!("{first}'s {kind}")),
        _ => (!device.is_empty()).then(|| device.to_owned()),
    }
}

/// The ids of the senders running in this OBS. A copied filter keeps its id,
/// so one can be here twice.
static RUNNING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether this OBS sends the stream with this id.
pub fn runs_here(id: &str) -> bool {
    lock(&RUNNING).iter().any(|running| running == id)
}

/// An id in [`RUNNING`] until dropped.
struct RunningId(String);

impl RunningId {
    fn new(id: &str) -> Self {
        lock(&RUNNING).push(id.to_owned());
        RunningId(id.to_owned())
    }
}

impl Drop for RunningId {
    fn drop(&mut self) {
        let mut running = lock(&RUNNING);
        if let Some(at) = running.iter().position(|id| *id == self.0) {
            running.swap_remove(at);
        }
    }
}

struct Running {
    config: SenderConfig,
    sender: Sender,
    /// Dropped after `sender`, which takes its announcement back.
    _id: RunningId,
}

/// A running sender and the config it was started with. Readers (OBS's video
/// and audio threads) push through a read lock; a restart takes the sender
/// out under the write lock and drops it after releasing it, so its joins
/// never wait on a thread that waits on the lock.
pub struct Slot {
    running: RwLock<Option<Running>>,
    /// Why the sender asked for last could not start.
    failure: Mutex<Option<String>>,
}

/// What a [`Slot`] is doing, the furthest along last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Progress {
    Off,
    Failed,
    Waiting,
    Connected,
}

impl Slot {
    pub const fn new() -> Self {
        Slot {
            running: RwLock::new(None),
            failure: Mutex::new(None),
        }
    }

    /// One block per stream, including receivers that only take audio.
    pub fn add_receivers(&self, table: &mut InfoTable) -> Progress {
        let guard = self.running.read().unwrap_or_else(PoisonError::into_inner);
        let Some(Running { config, sender, .. }) = guard.as_ref() else {
            let Some(why) = &*lock(&self.failure) else {
                table.row("Status", &["Not sending"]);
                return Progress::Off;
            };
            table.row("Status", &["Could not start sending"]);
            table.row("", &[why]);
            return Progress::Failed;
        };
        let receivers = sender.receivers();
        table.row(
            "Sending",
            &[&config.name, &format!("Port {}", sender.port())],
        );
        if receivers.is_empty() {
            table.row("Status", &["Waiting for a receiver"]);
            return Progress::Waiting;
        }
        for r in receivers {
            let version = r.version.map(|v| format!("v{v}"));
            table.row(
                "Receiver",
                &[
                    &r.name,
                    &r.addr.to_string(),
                    version.as_deref().unwrap_or_default(),
                ],
            );
            let video = if r.video {
                format!("{} dropped", r.dropped_frames)
            } else {
                "Audio only".into()
            };
            table.row(
                "",
                &[
                    &format!("{} ms queued", r.queued_ms),
                    &video,
                    &r.link_text().unwrap_or_default(),
                ],
            );
            if let Some(update) = engine::Version::ours()
                .zip(r.version)
                .and_then(|(ours, theirs)| ours.update_text(&r.name, theirs))
            {
                table.row("Update", &[&update]);
            }
        }
        let quality = sender.quality();
        if config.adaptive_quality && config.codec == Codec::Jpeg && quality < config.quality {
            table.row(
                "JPEG quality",
                &[&format!(
                    "{quality} of {} while the network is busy",
                    config.quality
                )],
            );
        }
        let buffering_ms = sender.audio_timing().buffering_us / 1_000;
        if buffering_ms >= 20 {
            table.row(
                "Audio buffer",
                &[&format!(
                    "This OBS added ~{buffering_ms} ms of audio buffering. Restart OBS on this PC to reset."
                )],
            );
        }
        Progress::Connected
    }

    /// (receiver address, audio tracks sent to it) for every receiver that
    /// gets audio.
    pub fn audio_receivers(&self) -> Vec<(std::net::IpAddr, u8)> {
        let guard = self.running.read().unwrap_or_else(PoisonError::into_inner);
        let Some(Running { config, sender, .. }) = guard.as_ref() else {
            return Vec::new();
        };
        sender
            .receivers()
            .into_iter()
            .map(|r| (r.addr.ip(), r.tracks & config.audio_tracks))
            .filter(|(_, tracks)| *tracks != 0)
            .collect()
    }

    pub fn with(&self, f: impl FnOnce(&Sender)) {
        let guard = self.running.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(running) = guard.as_ref() {
            f(&running.sender);
        }
    }

    /// Runs `desired` if it differs from what runs now; `None` stops.
    /// When a running sender stops, its receivers are gone: `on_receivers`
    /// hears none before the next sender starts, and nothing when the config
    /// is unchanged.
    pub fn set(
        &self,
        desired: Option<SenderConfig>,
        on_receivers: impl Fn(engine::Receivers) + Send + Sync + 'static,
    ) {
        let mut guard = self.running.write().unwrap_or_else(PoisonError::into_inner);
        if guard.as_ref().map(|running| &running.config) == desired.as_ref() {
            return;
        }
        let old = guard.take();
        drop(guard);
        if old.is_some() {
            // Dropping the sender silences its callback first.
            drop(old);
            on_receivers(engine::Receivers::default());
        }
        *lock(&self.failure) = None;

        let Some(config) = desired else {
            return;
        };
        let Some(discovery) = crate::discovery() else {
            *lock(&self.failure) = Some("Restart OBS to try again.".into());
            obs::log!(
                Level::Error,
                "discovery is unavailable; cannot send '{}'",
                config.name
            );
            return;
        };
        // Before discovery can list it.
        let id = RunningId::new(&config.id);
        match Sender::start(config.clone(), &discovery, on_receivers) {
            Ok(sender) => {
                obs::log!(
                    Level::Info,
                    "sending '{}' on port {}",
                    config.name,
                    sender.port()
                );
                *self.running.write().unwrap_or_else(PoisonError::into_inner) = Some(Running {
                    config,
                    sender,
                    _id: id,
                });
            }
            Err(e) => {
                obs::log!(
                    Level::Error,
                    "could not start sender '{}': {e}",
                    config.name
                );
                *lock(&self.failure) = Some(start_failure(&e, config.port));
            }
        }
    }
}

/// Why a sender did not start and what to do about it. Only a chosen port or
/// interface fails in practice.
fn start_failure(error: &std::io::Error, port: u16) -> String {
    match error.kind() {
        std::io::ErrorKind::AddrInUse => format!(
            "Port {port} is in use. Under Show Advanced, choose another or 0 for any free one."
        ),
        std::io::ErrorKind::AddrNotAvailable => {
            "The chosen Network Interface is not connected. Choose another under Show Advanced."
                .into()
        }
        _ => format!("{error}."),
    }
}

/// What a filter's sender should run.
struct Wanted {
    /// From the filter's settings; `None` if they cannot start one.
    config: Option<SenderConfig>,
    /// Stream Name is filled in. If not, the stream is named after `parent`.
    named: bool,
    /// The name of the source the filter is on, once it is on one.
    parent: Option<String>,
    /// The filter's eye icon is on.
    shown: bool,
}

impl Wanted {
    /// The sender to run now. A filter that takes its source's name waits
    /// until OBS has put it on one, right after creating it: it would
    /// otherwise start under another name and restart at once.
    fn desired(&self) -> Option<SenderConfig> {
        let mut config = self.config.clone().filter(|_| self.shown)?;
        if !self.named {
            config.name = filter_name(self.parent.as_deref()?);
        }
        Some(config)
    }
}

type OnReceivers = Arc<dyn Fn(engine::Receivers) + Send + Sync>;

/// The sender of a filter: runs what its settings describe while the filter
/// is shown, and stops while its eye icon is off, so receivers do not list a
/// stream that sends nothing.
pub struct FilterSender {
    // Dropped first: queues no swap once the lifecycle is closing.
    _shown: Option<SourceSignal>,
    /// The parent's `rename`, while the filter is on it.
    renamed: Mutex<Option<SourceSignal>>,
    // Then: finishes queued swaps, so the last sender drops on the thread
    // that destroys the filter.
    lifecycle: Arc<Lifecycle>,
    slot: Arc<Slot>,
    wanted: Arc<Mutex<Wanted>>,
    on_receivers: OnReceivers,
}

impl FilterSender {
    /// Runs nothing until `set`.
    pub fn new(
        filter: SourceRef,
        on_receivers: impl Fn(engine::Receivers) + Send + Sync + 'static,
    ) -> Self {
        let lifecycle = Arc::new(Lifecycle::new());
        let slot = Arc::new(Slot::new());
        // Not `filter.enabled()`: OBS calls a filter's `create` before it
        // marks the new source enabled. Every new source is enabled once
        // created; loading a hidden one then emits `enable`.
        let wanted = Arc::new(Mutex::new(Wanted {
            config: None,
            named: false,
            parent: None,
            shown: true,
        }));
        let on_receivers: OnReceivers = Arc::new(on_receivers);
        let shown = {
            let (lifecycle, slot, wanted, on_receivers) = (
                lifecycle.clone(),
                slot.clone(),
                wanted.clone(),
                on_receivers.clone(),
            );
            SourceSignal::connect(filter, c"enable", move |_| {
                lock(&wanted).shown = filter.enabled();
                lifecycle.run(swap(&slot, &wanted, &on_receivers));
            })
        };
        FilterSender {
            _shown: shown,
            renamed: Mutex::new(None),
            lifecycle,
            slot,
            wanted,
            on_receivers,
        }
    }

    /// Runs the JPEG sender `settings` describe while the filter is shown.
    /// An edit swaps it once the edits settle.
    pub fn set(&self, settings: DataRef<'_>, has_video: bool, audio_tracks: u8, edited: bool) {
        let config = sender_config(settings, Codec::Jpeg, has_video, audio_tracks);
        let named = !settings.string(IDENTIFIER).trim().is_empty();
        {
            let mut wanted = lock(&self.wanted);
            wanted.config = config;
            wanted.named = named;
        }
        let swap = swap(&self.slot, &self.wanted, &self.on_receivers);
        if edited {
            self.lifecycle.run_latest(swap);
        } else {
            self.lifecycle.run(swap);
        }
    }

    /// The filter is on `parent` now: follows its name until `detached`.
    pub fn attached(&self, parent: SourceRef) {
        let follow = {
            let (slot, wanted, on_receivers) = (
                self.slot.clone(),
                self.wanted.clone(),
                self.on_receivers.clone(),
            );
            let lifecycle = Arc::downgrade(&self.lifecycle);
            move || {
                lock(&wanted).parent = Some(parent.name());
                if let Some(lifecycle) = lifecycle.upgrade() {
                    lifecycle.run(swap(&slot, &wanted, &on_receivers));
                }
            }
        };
        follow();
        let signal = SourceSignal::connect(parent, c"rename", move |_| follow());
        *lock(&self.renamed) = signal;
    }

    /// The filter leaves its parent, whose signals go with it.
    pub fn detached(&self) {
        let renamed = lock(&self.renamed).take();
        drop(renamed);
    }

    pub fn slot(&self) -> &Arc<Slot> {
        &self.slot
    }

    pub fn receivers_text(&self) -> String {
        if !lock(&self.wanted).shown {
            return "Not sending while this filter is hidden.".into();
        }
        let mut table = InfoTable::default();
        self.slot.add_receivers(&mut table);
        table.finish()
    }
}

/// Brings `slot` to what `wanted` holds when it runs, so swaps queued in any
/// order end on the latest settings and eye icon.
fn swap(
    slot: &Arc<Slot>,
    wanted: &Arc<Mutex<Wanted>>,
    on_receivers: &OnReceivers,
) -> impl FnOnce() + Send + 'static {
    let (slot, wanted, on_receivers) = (slot.clone(), wanted.clone(), on_receivers.clone());
    move || {
        let desired = lock(&wanted).desired();
        slot.set(desired, move |n| on_receivers(n));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn push_video(sender: &Sender, frame: &VideoFrame<'_>) {
    if let Some(frame_ref) = bridge::frame_ref(frame) {
        sender.push_video(
            &frame_ref,
            frame.timestamp(),
            &bridge::color_info(frame.color()),
        );
    }
}

/// Copies `frame` into `owned` while unpremultiplying BGRA/RGBA alpha, then
/// swaps `owned` into `sender` without a second copy.
pub fn push_unpremultiplied_video(sender: &Sender, frame: &VideoFrame<'_>, owned: &mut OwnedFrame) {
    if let Some(frame_ref) = bridge::frame_ref(frame) {
        owned.copy_from_unpremultiplied(&frame_ref);
        sender.push_owned_video(owned, frame.timestamp(), &bridge::color_info(frame.color()));
    }
}

/// Faster Frame Capture's sink: each frame is read back (NV12 converted on
/// the GPU, or the canvas as packed BGRX) straight into `frame`, which the
/// sender then takes without copying it again, stamped with the colour the
/// readback reports.
pub struct ReadbackPush<F, U> {
    frame: OwnedFrame,
    /// Runs its argument with the sender, if one runs.
    with_sender: F,
    on_unsupported: U,
}

impl<F, U> ReadbackPush<F, U>
where
    F: FnMut(&mut dyn FnMut(&Sender)) + Send + 'static,
    U: FnMut(&str) + Send + 'static,
{
    pub fn new(with_sender: F, on_unsupported: U) -> Self {
        ReadbackPush {
            frame: OwnedFrame::new(),
            with_sender,
            on_unsupported,
        }
    }
}

impl<F, U> obs::ReadbackSink for ReadbackPush<F, U>
where
    F: FnMut(&mut dyn FnMut(&Sender)) + Send + 'static,
    U: FnMut(&str) + Send + 'static,
{
    fn buffer(
        &mut self,
        format: ReadbackFormat,
        width: u32,
        height: u32,
    ) -> Option<[ReadbackPlane<'_>; 3]> {
        let format = match format {
            ReadbackFormat::Nv12 => PixelFormat::Nv12,
            ReadbackFormat::I444 => PixelFormat::I444,
            ReadbackFormat::Bgrx => PixelFormat::BgrxJfif,
        };
        let [
            (first, first_linesize),
            (second, second_linesize),
            (third, third_linesize),
            ..,
        ] = self.frame.planes_mut(format, width, height)?;
        Some([
            ReadbackPlane {
                data: first,
                linesize: first_linesize,
            },
            ReadbackPlane {
                data: second,
                linesize: second_linesize,
            },
            ReadbackPlane {
                data: third,
                linesize: third_linesize,
            },
        ])
    }

    fn filled(&mut self, timestamp: u64, color: &ColorParams) {
        let ReadbackPush {
            frame, with_sender, ..
        } = self;
        let color = bridge::color_info(color);
        with_sender(&mut |sender| sender.push_owned_video(frame, timestamp, &color));
    }

    fn unsupported(&mut self, reason: &str) {
        (self.on_unsupported)(reason);
    }
}

/// Sends one packet of OBS mixer audio as `track` (0..6).
pub fn push_audio(sender: &Sender, track: u8, audio: &AudioFrame<'_>) {
    let info = audio.info();
    let mut slots: [&[f32]; 8] = [&[]; 8];
    let Some(planes) = slots.get_mut(..info.channels as usize) else {
        return;
    };
    for (index, plane) in planes.iter_mut().enumerate() {
        let Some(samples) = audio.channel(index) else {
            return;
        };
        *plane = samples;
    }
    sender.push_audio(
        track,
        planes,
        audio.frames(),
        info.sample_rate,
        audio.timestamp(),
    );
}

/// Sends the source it is attached to.
pub struct SenderFilter {
    sender: FilterSender,
    kind: FilterKind,
}

impl SenderFilter {
    /// Reads the settings here (OBS's thread) and swaps the sender on the
    /// lifecycle thread: video filters get `update` on the graphics thread.
    /// An edit swaps it once the edits settle.
    fn apply(&self, settings: DataRef<'_>, edited: bool) {
        self.sender.set(
            settings,
            self.kind.has_video(),
            u8::from(self.kind.has_audio()),
            edited,
        );
    }
}

impl Filter for SenderFilter {
    fn create(settings: DataRef<'_>, source: SourceRef, kind: FilterKind) -> Self {
        let filter = SenderFilter {
            sender: FilterSender::new(source, |_| {}),
            kind,
        };
        filter.apply(settings, false);
        filter
    }

    fn update(&self, settings: DataRef<'_>) {
        self.apply(settings, true);
    }

    fn defaults(_kind: FilterKind, settings: DataRef<'_>) {
        sender_defaults(settings);
    }

    fn properties(&self, props: &mut Properties<Self>) {
        // Not `defer_update`: OBS's Filters dialog never applies a deferred
        // filter's settings, only saves them for the next start.
        crate::version_header(props);
        stream_properties(props, self, |s| s.sender.receivers_text());
        let has_video = self.kind.has_video();
        if has_video {
            props.add_group(c"video-settings", "Video", jpeg_properties);
        }
        advanced_properties(props, |props| {
            if has_video {
                advanced_jpeg_properties(props);
            }
        });
        crate::help_link(props);
    }

    fn video(&self, frame: &VideoFrame<'_>) {
        self.sender.slot().with(|sender| push_video(sender, frame));
    }

    fn audio(&self, audio: &AudioFrame<'_>) {
        self.sender
            .slot()
            .with(|sender| push_audio(sender, 0, audio));
    }

    fn attached(&self, parent: SourceRef) {
        self.sender.attached(parent);
    }

    fn detached(&self) {
        self.sender.detached();
    }
}

#[cfg(test)]
mod name_tests {
    use super::friendly_name;

    #[test]
    fn a_generated_windows_name_becomes_the_owners_pc() {
        let named = |device, person| friendly_name(device, person).unwrap();
        assert_eq!(
            named("DESKTOP-4F7G2K1", Some("Fredrik Laason")),
            "Fredrik's PC"
        );
        assert_eq!(named("LAPTOP-AB12CD3", Some("fredr")), "Fredr's laptop");
        assert_eq!(named("DESKTOP-4F7G2K1", None), "DESKTOP-4F7G2K1");
    }

    #[test]
    fn a_name_someone_chose_is_kept() {
        let named = |device, person| friendly_name(device, person).unwrap();
        assert_eq!(named("Gaming-PC", Some("Fredrik")), "Gaming-PC");
        assert_eq!(
            named("Fredrik's MacBook Pro", Some("Fredrik")),
            "Fredrik's MacBook Pro"
        );
        assert_eq!(named("studio.local", None), "studio");
        assert_eq!(friendly_name(" ", None), None);
    }
}

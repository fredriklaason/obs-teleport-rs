//! The three async sender filters, and the settings and sender slot they
//! share with the program and Any Source senders.

use std::ffi::CStr;
use std::sync::{Arc, PoisonError, RwLock};

use engine::proto::Codec;
use engine::{PairingCode, Sender, SenderConfig};
use obs::{
    AudioFrame, DataRef, Filter, FilterKind, InfoKind, Level, Properties, SourceRef, TextKind,
    VideoFrame,
};

use crate::bridge;
use crate::lifecycle::Lifecycle;

pub const FILTER_ID: &CStr = c"obs-teleport-rs-filter";
pub const VIDEO_FILTER_ID: &CStr = c"obs-teleport-rs-video-filter";
pub const AUDIO_FILTER_ID: &CStr = c"obs-teleport-rs-audio-filter";
const IDENTIFIER: &CStr = c"identifier";
pub const QUALITY: &CStr = c"quality";
const QUALITY_WARNING: &CStr = c"quality-warning";
pub const ADVANCED: &CStr = c"advanced";
const PORT: &CStr = c"port";
const INTERFACE: &CStr = c"interface";
/// Stable sender id, generated once and kept in the settings.
const SENDER_ID: &CStr = c"sender-id";
pub const RECEIVERS: &CStr = c"receivers";
const SECURITY: &CStr = c"security";
const PAIRING_CODE: &CStr = c"pairing-code";
const PAIRED: &str = "paired";
const OPEN: &str = "open";

/// JPEG quality above which bandwidth grows a lot for little visible gain.
const QUALITY_WARN_ABOVE: i64 = 90;

/// Properties shared by the program sender and the filters.
pub fn sender_properties<S: 'static>(props: &mut Properties<S>) {
    props
        .add_text(IDENTIFIER, "Stream Name", TextKind::Default)
        .long_description(
            "The name receivers see in their Stream list. Leave blank to use this computer's name.",
        );
    props
        .add_int_slider(QUALITY, "JPEG Quality", 1, 100, 1)
        .long_description(
            "Higher is sharper and uses more bandwidth. At 90 (the default), gameplay needs about 300 Mbit/s at 1080p60 and 500 Mbit/s at 1440p60: use wired gigabit Ethernet. 95 at 1440p60 (about 770 Mbit/s) and 4K60 want 2.5 GbE. Lower it for Wi-Fi.",
        )
        .on_modified(|_, props, settings| {
            let warn = settings.int(QUALITY) > QUALITY_WARN_ABOVE;
            let Some(warning) = props.get(QUALITY_WARNING) else {
                return false;
            };
            let changed = warning.is_visible() != warn;
            warning.set_visible(warn);
            changed
        });
    props.add_info(
        QUALITY_WARNING,
        "Quality above 90 costs much more bandwidth for little visible gain.",
        InfoKind::Warning,
    );
    props
        .add_list(SECURITY, "Security")
        .item("Open: no encryption, for your own network", OPEN)
        .item("Paired: encrypted, receivers need the code", PAIRED)
        .long_description(
            "Open suits a home network you trust: any Teleport RS receiver on it can connect. Paired encrypts the stream and admits only receivers with the pairing code; use it on shared networks such as events, dorms or offices.",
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
        .add_text(PAIRING_CODE, "Pairing Code", TextKind::Default)
        .long_description(
            "Enter this code once in each receiver's Pairing Code field. Clear the field for a new code; connected receivers are dropped and need the new one.",
        )
        .on_modified(|_, _, settings| {
            let before = settings.string(PAIRING_CODE);
            pairing_code(settings);
            settings.string(PAIRING_CODE) != before
        });
    props
        .add_bool(ADVANCED, "Show Advanced")
        .on_modified(|_, props, settings| {
            for name in [PORT, INTERFACE] {
                if let Some(property) = props.get(name) {
                    property.set_visible(settings.bool(ADVANCED));
                }
            }
            crate::encoding::show_codec_settings(props, settings);
            true
        });
    props
        .add_int(PORT, "Port", 0, u16::MAX.into(), 1)
        .long_description(
            "TCP port receivers connect to. 0 (the default) picks a free one; receivers find it by themselves. Set a fixed port only for a firewall rule or a Manual Address.",
        );
    crate::interface_list(props, INTERFACE, "Network Interface", "All interfaces").long_description(
        "Send only through this network interface, for example to keep the stream on Ethernet and off Wi-Fi.",
    );
}

pub fn sender_defaults(settings: DataRef<'_>) {
    settings.set_default_string(IDENTIFIER, "");
    settings.set_default_int(QUALITY, QUALITY_WARN_ABOVE);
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
        name = gethostname::gethostname().to_string_lossy().into_owned();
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
        has_video,
        audio_tracks,
    })
}

/// A running sender and the config it was started with. Readers (OBS's video
/// and audio threads) push through a read lock; a restart takes the sender
/// out under the write lock and drops it after releasing it, so its joins
/// never wait on a thread that waits on the lock.
pub struct Slot(RwLock<Option<(SenderConfig, Sender)>>);

impl Slot {
    pub const fn new() -> Self {
        Slot(RwLock::new(None))
    }

    /// The config of the running sender.
    pub fn config(&self) -> Option<SenderConfig> {
        let guard = self.0.read().unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().map(|(config, _)| config.clone())
    }

    /// Who is connected, as one line per receiver.
    pub fn receivers_text(&self) -> String {
        let guard = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let Some((config, sender)) = guard.as_ref() else {
            return "Not sending.".into();
        };
        let receivers = sender.receivers();
        if receivers.is_empty() {
            return format!(
                "Sending '{}' on port {}. No receivers.",
                config.name,
                sender.port()
            );
        }
        let mut text = format!("Sending '{}' on port {} to:", config.name, sender.port());
        for r in receivers {
            text += &format!(
                "\n{} ({}): {} ms queued, {} dropped",
                r.name, r.addr, r.queued_ms, r.dropped_frames
            );
        }
        text
    }

    pub fn with(&self, f: impl FnOnce(&Sender)) {
        let guard = self.0.read().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, sender)) = guard.as_ref() {
            f(sender);
        }
    }

    /// Runs `desired` if it differs from what runs now; `None` stops.
    /// Returns whether a running sender was stopped.
    pub fn set(
        &self,
        desired: Option<SenderConfig>,
        on_receivers: impl Fn(usize) + Send + Sync + 'static,
    ) -> bool {
        let mut guard = self.0.write().unwrap_or_else(PoisonError::into_inner);
        if guard.as_ref().map(|(config, _)| config) == desired.as_ref() {
            return false;
        }
        let old = guard.take();
        drop(guard);
        let stopped = old.is_some();
        drop(old);

        let Some(config) = desired else {
            return stopped;
        };
        let Some(discovery) = crate::discovery() else {
            obs::log!(
                Level::Error,
                "discovery is unavailable; cannot send '{}'",
                config.name
            );
            return stopped;
        };
        match Sender::start(config.clone(), &discovery, on_receivers) {
            Ok(sender) => {
                obs::log!(
                    Level::Info,
                    "sending '{}' on port {}",
                    config.name,
                    sender.port()
                );
                *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some((config, sender));
            }
            Err(e) => obs::log!(
                Level::Error,
                "could not start sender '{}': {e}",
                config.name
            ),
        }
        stopped
    }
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

/// Sends one packet of OBS mixer audio as `track` (0..6).
pub fn push_audio(sender: &Sender, track: u8, audio: &AudioFrame<'_>) {
    let info = audio.info();
    let planes: Option<Vec<&[f32]>> = (0..info.channels as usize)
        .map(|c| audio.channel(c))
        .collect();
    if let Some(planes) = planes {
        sender.push_audio(
            track,
            &planes,
            audio.frames(),
            info.sample_rate,
            audio.timestamp(),
        );
    }
}

/// Sends the source it is attached to.
pub struct SenderFilter {
    // Dropped first: finishes queued swaps, so the last sender drops on the
    // thread that destroys the filter.
    lifecycle: Lifecycle,
    kind: FilterKind,
    sender: Arc<Slot>,
}

impl SenderFilter {
    /// Reads the settings here (OBS's thread) and swaps the sender on the
    /// lifecycle thread: video filters get `update` on the graphics thread.
    fn apply(&self, settings: DataRef<'_>) {
        let config = sender_config(
            settings,
            Codec::Jpeg,
            self.kind.has_video(),
            u8::from(self.kind.has_audio()),
        );
        let sender = self.sender.clone();
        self.lifecycle.run(move || {
            sender.set(config, |_| {});
        });
    }
}

impl Filter for SenderFilter {
    fn create(settings: DataRef<'_>, _source: SourceRef, kind: FilterKind) -> Self {
        let filter = SenderFilter {
            lifecycle: Lifecycle::new(),
            kind,
            sender: Arc::new(Slot::new()),
        };
        filter.apply(settings);
        filter
    }

    fn update(&self, settings: DataRef<'_>) {
        self.apply(settings);
    }

    fn defaults(_kind: FilterKind, settings: DataRef<'_>) {
        sender_defaults(settings);
    }

    fn properties(&self, props: &mut Properties<Self>) {
        props.defer_update();
        props.add_info(RECEIVERS, &self.sender.receivers_text(), InfoKind::Normal);
        sender_properties(props);
        crate::help_link(props);
    }

    fn video(&self, frame: &VideoFrame<'_>) {
        self.sender.with(|sender| push_video(sender, frame));
    }

    fn audio(&self, audio: &AudioFrame<'_>) {
        self.sender.with(|sender| push_audio(sender, 0, audio));
    }
}

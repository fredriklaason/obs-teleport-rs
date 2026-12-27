//! Lines up a microphone and a camera of this PC with a Teleport RS
//! picture source: both hold the delay it picked at connection or manual
//! resync (docs/DESIGN.md §7).
//!
//! The gameplay arrives that delay after capture, while a live microphone
//! and camera do not, so the voice and face come early. The microphone gets
//! the delay added to its Sync Offset. For a separate camera we delay
//! rendered frames, so a jump in camera timestamps cannot flush its queue.
//! A camera carrying the microphone needs OBS's async filter for A/V sync.
//! Keep the user's own offset and any adjustment to our filter.
//!
//! All changes run on OBS's UI thread (a button or [`obs::queue_ui_task`]), where the
//! Advanced Audio Properties and Filters windows make theirs.

use std::ffi::CStr;
use std::sync::{Arc, Mutex};

use obs::{
    Data, DataRef, Level, Properties, PropertiesView, RenderDelay, SourceHandle, SourceInfo,
    SourceRef, sys,
};

use crate::receiver::lock;

/// Off keeps the chosen devices but takes back the delay.
pub const ENABLED: &CStr = c"sync-enabled";
pub const MIC: &CStr = c"sync-mic";
pub const CAMERA: &CStr = c"sync-camera";
/// What this source added to the microphone's Sync Offset, in ns, and
/// which microphone (UUID) it is in.
const MIC_ADDED: &CStr = c"sync-mic-added-ns";
const MIC_ADDED_TO: &CStr = c"sync-mic-added-to";
/// The logical delay contributed by this source, before frame rounding.
const CAMERA_ADDED: &CStr = c"sync-camera-added-ms";
const CAMERA_ADDED_TO: &CStr = c"sync-camera-added-to";
/// Difference between the Render Delay slider and the requested total.
/// Zero for older scenes. Do not mistake it for a user adjustment on reload.
const CAMERA_CORRECTION: &CStr = c"sync-camera-correction-ms";
/// Interpret edits at the FPS that produced the saved slider, even if OBS
/// now runs at a different FPS. Zero for Video Delay (Async).
const CAMERA_INTERVAL: &CStr = c"sync-camera-frame-ns";
const FILTER_UUID: &CStr = c"sync-camera-filter-uuid";

const ASYNC_DELAY: &CStr = c"async_delay_filter";
const RENDER_DELAY: &CStr = c"gpu_delay";
const DELAY_MS: &CStr = c"delay_ms";
/// The name of the filter this source adds to the camera.
pub const FILTER_NAME: &str = "Teleport RS Delay";

#[derive(Default)]
struct State {
    /// The chosen microphone and camera (UUIDs; empty for none).
    mic: String,
    camera: String,
    /// "Delay mic and camera" is on.
    enabled: bool,
    /// Local delay in ns, fixed until the next connection or manual resync.
    /// Use each saved contribution until a connection picks a new one.
    delay: Option<u64>,
    mic_added: i64,
    mic_added_to: String,
    camera_added: i64,
    camera_correction: i64,
    camera_interval: u64,
    camera_added_to: String,
    filter_uuid: String,
    /// What the last change did, for the status line.
    note: String,
    /// Removed with the picture source: take back what it added.
    removed: bool,
}

/// One picture source's link to a microphone and camera. Cheap to clone;
/// the clones share the state.
#[derive(Clone, Default)]
pub struct Lineup(Arc<Mutex<State>>);

impl Lineup {
    /// Reads the choices and what an earlier session added.
    pub fn load(settings: DataRef<'_>) -> Lineup {
        let sync = Lineup::default();
        {
            let mut state = lock(&sync.0);
            state.mic_added = settings.int(MIC_ADDED);
            state.mic_added_to = settings.string(MIC_ADDED_TO);
            state.camera_added = settings.int(CAMERA_ADDED);
            state.camera_correction = settings.int(CAMERA_CORRECTION);
            state.camera_interval = settings.int(CAMERA_INTERVAL).max(0) as u64;
            state.camera_added_to = settings.string(CAMERA_ADDED_TO);
            state.filter_uuid = settings.string(FILTER_UUID);
        }
        sync.choose(settings);
        sync
    }

    /// Follows the switch and the Microphone and Camera lists.
    pub fn choose(&self, settings: DataRef<'_>) {
        let (mic, camera) = (settings.string(MIC), settings.string(CAMERA));
        let enabled = settings.bool(ENABLED);
        let mut state = lock(&self.0);
        if (&state.mic, &state.camera, state.enabled) == (&mic, &camera, enabled) {
            return;
        }
        state.mic = mic;
        state.camera = camera;
        state.enabled = enabled;
        drop(state);
        self.queue();
    }

    /// The picture source picked `delay` for a new connection.
    pub fn delay_picked(&self, delay: u64) {
        let mut state = lock(&self.0);
        if state.delay == Some(delay) {
            return;
        }
        state.delay = Some(delay);
        drop(state);
        self.queue();
    }

    /// Resync acts immediately, so require an applied, enabled selection.
    pub fn matches_devices(&self, settings: DataRef<'_>) -> bool {
        let state = lock(&self.0);
        state.enabled
            && !state.removed
            && settings.bool(ENABLED)
            && !(state.mic.is_empty() && state.camera.is_empty())
            && state.mic == settings.string(MIC)
            && state.camera == settings.string(CAMERA)
    }

    /// The button already runs on the UI thread. Update the status line
    /// before the properties dialog reads it back.
    pub fn resync(&self, delay: u64) {
        lock(&self.0).delay = Some(delay);
        self.apply();
    }

    /// The picture source was removed: take back the offset and the filter.
    ///
    /// OBS also removes every source when it exits or switches scene
    /// collection (`ClearSceneData` in its frontend), after saving the
    /// collection and with saving turned off, so the offset and filter stay
    /// saved as they were and come back with the collection. Undoing the
    /// deletion restores the source but not the offset: the microphone is
    /// then early by the delay until its Sync Offset is set again.
    pub fn removed(&self) {
        lock(&self.0).removed = true;
        self.queue();
    }

    /// Writes what this source added, so a later session changes only that.
    pub fn save(&self, settings: DataRef<'_>) {
        let state = lock(&self.0);
        settings.set_int(MIC_ADDED, state.mic_added);
        settings.set_string(MIC_ADDED_TO, &state.mic_added_to);
        settings.set_int(CAMERA_ADDED, state.camera_added);
        settings.set_int(CAMERA_CORRECTION, state.camera_correction);
        settings.set_int(CAMERA_INTERVAL, state.camera_interval as i64);
        settings.set_string(CAMERA_ADDED_TO, &state.camera_added_to);
        settings.set_string(FILTER_UUID, &state.filter_uuid);
    }

    /// What the last change did, for the status line; empty for nothing.
    pub fn note(&self) -> String {
        lock(&self.0).note.clone()
    }

    pub fn queue(&self) {
        {
            let mut state = lock(&self.0);
            // Nothing chosen and nothing to take back.
            if [
                &state.mic,
                &state.camera,
                &state.mic_added_to,
                &state.camera_added_to,
            ]
            .iter()
            .all(|uuid| uuid.is_empty())
            {
                state.note.clear();
                return;
            }
        }
        let sync = self.clone();
        obs::queue_ui_task(move || sync.apply());
    }

    /// Brings the microphone's offset and the camera's filter to the
    /// current choice and delay. UI thread.
    fn apply(&self) {
        let mut state = lock(&self.0);
        let state = &mut *state;
        let (mic, camera) = if state.removed || !state.enabled {
            (String::new(), String::new())
        } else {
            (state.mic.clone(), state.camera.clone())
        };
        // A camera with its own sound has it delayed by the filter already.
        let mic = if mic == camera { String::new() } else { mic };
        let mut notes = Vec::new();
        let chosen = !(state.mic.is_empty() && state.camera.is_empty());
        if !state.removed && !state.enabled && chosen {
            notes.push("Mic and camera delay is off.".into());
        }

        // The microphone: in nanoseconds, as OBS keeps it.
        let mic_target = state.delay.map(|d| d as i64);
        if state.mic_added_to != mic {
            if let Some(old) = SourceHandle::by_uuid(&state.mic_added_to) {
                let old = old.source();
                old.set_sync_offset(old.sync_offset() - state.mic_added);
            }
            state.mic_added = 0;
            state.mic_added_to.clear();
        }
        if let Some(found) = SourceHandle::by_uuid(&mic) {
            let source = found.source();
            let target = mic_target.unwrap_or(state.mic_added);
            if target != state.mic_added {
                source.set_sync_offset(source.sync_offset() - state.mic_added + target);
            }
            state.mic_added = target;
            state.mic_added_to = mic.clone();
            notes.push(if state.delay.is_none() && target == 0 {
                format!("'{}' is delayed once a connection starts.", source.name())
            } else {
                format!(
                    "'{}' plays {} ms later: Sync Offset {} ms.",
                    source.name(),
                    target / 1_000_000,
                    source.sync_offset() / 1_000_000
                )
            });
        } else if !mic.is_empty() {
            notes.push("The chosen microphone is not in this scene collection.".into());
        }

        // The camera: our own filter, in milliseconds.
        let camera_target = state.delay.map(|d| (d / 1_000_000) as i64);
        if state.camera_added_to != camera {
            if let Some(old) = SourceHandle::by_uuid(&state.camera_added_to)
                && let Some(filter) = owned_filter(old.source(), state)
            {
                old.source().remove_filter(filter.source());
            }
            state.camera_added = 0;
            state.camera_correction = 0;
            state.camera_interval = 0;
            state.camera_added_to.clear();
            state.filter_uuid.clear();
        }
        if let Some(found) = SourceHandle::by_uuid(&camera) {
            let source = found.source();
            let target = camera_target.unwrap_or(state.camera_added);
            // DirectShow advertises audio even for webcams used with a
            // separate microphone. With no separate mic, protect camera audio.
            let camera_audio = mic.is_empty() && source.output_flags() & sys::OBS_SOURCE_AUDIO != 0;
            if let Some(note) = state.apply_camera(source, target, camera_audio) {
                notes.push(note);
            }
        } else if !camera.is_empty() {
            notes.push("The chosen camera is not in this scene collection.".into());
        }
        state.note = notes.join("\n");
    }
}

impl State {
    fn apply_camera(
        &mut self,
        camera: SourceRef,
        target: i64,
        camera_audio: bool,
    ) -> Option<String> {
        let owned = owned_filter(camera, self);
        let old = owned.as_ref().map(SourceHandle::source);
        if old.is_none() && target == 0 {
            return self
                .delay
                .is_none()
                .then(|| format!("'{}' is delayed once a connection starts.", camera.name()));
        }

        let current = old.map(|filter| filter.settings().view().int(DELAY_MS));
        let trim = current.map_or(0, |ms| {
            RenderDelay::requested_ms(ms, self.camera_correction, self.camera_interval)
                .saturating_sub(self.camera_added)
        });
        let requested = target.saturating_add(trim);
        let wanted = requested.clamp(0, 20_000);
        let interval = obs::frame_interval_ns();
        let render = if camera_audio {
            None
        } else {
            RenderDelay::nearest(wanted, interval)
        };
        let mut applied = None;
        if let Some(delay) = render {
            // Avoid resetting the queue for a different slider value that
            // would render the same number of frames.
            let setting = current
                .filter(|_| old.is_some_and(|f| f.kind().as_bytes() == RENDER_DELAY.to_bytes()))
                .and_then(|ms| RenderDelay::from_setting(ms, interval))
                .filter(|d| d.frames == delay.frames)
                .unwrap_or(delay)
                .setting_ms;
            if let Some(filter) = configure_filter(camera, old, RENDER_DELAY, setting) {
                applied = Some((filter, setting, Some(delay)));
            } else {
                obs::log!(
                    Level::Warning,
                    "Render Delay unavailable for '{}', trying Video Delay (Async)",
                    camera.name()
                );
            }
        }
        let Some((filter, setting, render)) = applied.or_else(|| {
            configure_filter(camera, old, ASYNC_DELAY, wanted).map(|filter| (filter, wanted, None))
        }) else {
            let note = format!(
                "Could not set the camera delay for '{}'. Check OBS's delay filters.",
                camera.name()
            );
            obs::log!(Level::Warning, "{note}");
            return Some(note);
        };

        let filter = filter.source();
        self.filter_uuid = filter.uuid();
        self.camera_added = target;
        self.camera_correction = setting.saturating_sub(requested);
        self.camera_interval = if render.is_some() { interval } else { 0 };
        self.camera_added_to = camera.uuid();
        let timing = match render {
            Some(delay) => format!(
                "Render Delay of {:.1} ms ({} {}, setting {setting} ms)",
                delay.delay_ns as f64 / 1e6,
                delay.frames,
                if delay.frames == 1 { "frame" } else { "frames" },
            ),
            None => format!("Video Delay (Async) set to {setting} ms"),
        };
        let disabled = if filter.enabled() { "" } else { " (disabled)" };
        let note = format!("'{}' uses {timing}{disabled}.", camera.name());
        obs::log!(
            Level::Info,
            "{note} Target {target} ms, adjustment {trim} ms, filter '{}'.",
            filter.name()
        );
        Some(note)
    }
}

fn owned_filter(camera: SourceRef, state: &State) -> Option<SourceHandle> {
    if state.filter_uuid.is_empty() {
        // Migrate only a saved, positive contribution on this exact camera
        // from releases that did not persist the filter UUID.
        if state.camera_added <= 0 || state.camera_added_to != camera.uuid() {
            return None;
        }
        let old = camera.filter_by_name(FILTER_NAME)?;
        if old.source().settings().view().int(DELAY_MS) < state.camera_added {
            return None;
        }
        // Only the async filter predates UUID tracking. Never adopt a
        // user's Render Delay just because it has our display name.
        return (old.source().kind().as_bytes() == ASYNC_DELAY.to_bytes()).then_some(old);
    }
    let filter = camera.filter_by_uuid(&state.filter_uuid)?;
    let kind = filter.source().kind();
    [ASYNC_DELAY, RENDER_DELAY]
        .iter()
        .any(|id| kind.as_bytes() == id.to_bytes())
        .then_some(filter)
}

fn configure_filter(
    camera: SourceRef,
    old: Option<SourceRef>,
    kind: &CStr,
    ms: i64,
) -> Option<SourceHandle> {
    if let Some(filter) = old
        && filter.kind().as_bytes() == kind.to_bytes()
    {
        // Even a no-op OBS update resets both kinds of delay queue.
        if filter.settings().view().int(DELAY_MS) != ms {
            let settings = Data::new();
            settings.view().set_int(DELAY_MS, ms);
            filter.update(&settings);
        }
        return filter.get_ref();
    }

    let settings = Data::new();
    settings.view().set_int(DELAY_MS, ms);
    let name = old.map_or_else(|| available_name(camera), SourceRef::name);
    let filter = SourceHandle::create(kind, &name, Some(&settings))?;
    // Verify attachment before removing a working filter. Keep the
    // replacement off until the old one is gone, including during load.
    if old.is_some() {
        filter.source().set_enabled(false);
    }
    camera.add_filter(filter.source());
    let attached = camera.filter_by_uuid(&filter.source().uuid())?;
    if let Some(old) = old {
        let enabled = old.enabled();
        camera.remove_filter(old);
        attached.source().set_enabled(enabled);
    }
    Some(attached)
}

fn available_name(camera: SourceRef) -> String {
    let mut name = FILTER_NAME.to_string();
    for suffix in 2.. {
        if camera.filter_by_name(&name).is_none() {
            break;
        }
        name = format!("{FILTER_NAME} {suffix}");
    }
    name
}

/// Source types that capture a microphone: Audio Input Capture on Windows,
/// macOS and Linux, and JACK Input Client.
const MIC_KINDS: &[&str] = &[
    "wasapi_input_capture",
    "coreaudio_input_capture",
    "pulse_input_capture",
    "alsa_input_capture",
    "jack_output_capture",
];

/// Source types that capture a camera: Video Capture Device on Windows,
/// macOS (and its legacy type) and Linux, Capture Card Device, Blackmagic
/// and NDI (DistroAV). Those with sound can carry the microphone too.
const CAMERA_KINDS: &[&str] = &[
    "dshow_input",
    "macos-avcapture",
    "macos-avcapture-fast",
    "av_capture_input",
    "v4l2_input",
    "pipewire-camera-source",
    "decklink-input",
    "ndi_source",
];

/// Whether `source` belongs in a list of `kinds` that needs `flag`. Images,
/// browser and media sources have sound or video too, but are no device.
fn listed(source: &SourceInfo, kinds: &[&str], flag: u32) -> bool {
    source.flags & flag == flag && kinds.contains(&source.kind.as_str())
}

/// The Microphone and Camera lists, for a picture source's properties.
pub fn devices<S>(
    props: &mut Properties<S>,
    settings: DataRef<'_>,
    on_change: fn(&S, &PropertiesView<'_>, DataRef<'_>),
) {
    let mut sources = obs::input_sources();
    sources.sort_by_key(|s| s.name.to_lowercase());
    let both = [MIC_KINDS, CAMERA_KINDS].concat();
    let lists = [
        (
            MIC,
            "Microphone",
            both.as_slice(),
            sys::OBS_SOURCE_AUDIO,
            "Delay your mic to match the incoming video. Teleport RS adds the playback delay to your existing Sync Offset. Choose None to remove the added delay.",
        ),
        (
            CAMERA,
            "Camera",
            CAMERA_KINDS,
            sys::OBS_SOURCE_ASYNC_VIDEO,
            "Delay your camera to match the incoming video. Teleport RS uses Render Delay with a separate mic, or Video Delay (Async) for camera audio and long delays. Choose None to remove the filter.",
        ),
    ];
    for (key, label, kinds, flag, help) in lists {
        let current = settings.string(key);
        let mut list = props.add_list(key, label).item("None", "");
        let mut found = false;
        for source in sources.iter().filter(|s| listed(s, kinds, flag)) {
            found |= source.uuid == current;
            list = list.item(&source.name, &source.uuid);
        }
        // A source picked before, or of a type this list leaves out, stays.
        if !current.is_empty() && !found {
            let name = sources.iter().find(|s| s.uuid == current);
            list = list.item(name.map_or("(not found)", |s| s.name.as_str()), &current);
        }
        list.long_description(help)
            .on_modified(move |source, props, settings| {
                on_change(source, props, settings);
                true
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(kind: &str, flags: u32) -> SourceInfo {
        SourceInfo {
            name: kind.into(),
            uuid: kind.into(),
            kind: kind.into(),
            flags,
        }
    }

    #[test]
    fn lists_devices_only() {
        let audio = sys::OBS_SOURCE_AUDIO;
        let camera = sys::OBS_SOURCE_ASYNC_VIDEO;
        let mics = [MIC_KINDS, CAMERA_KINDS].concat();
        // Microphones and cameras with sound in the microphone list.
        assert!(listed(&source("wasapi_input_capture", audio), &mics, audio));
        assert!(listed(&source("dshow_input", audio | camera), &mics, audio));
        // Sound that is no microphone, and our own sources, stay out.
        for kind in [
            "browser_source",
            "ffmpeg_source",
            "wasapi_output_capture",
            "obs-teleport-rs-source",
        ] {
            assert!(
                !listed(&source(kind, audio | camera), &mics, audio),
                "{kind}"
            );
        }
        // A camera without sound is no microphone.
        assert!(!listed(&source("v4l2_input", camera), &mics, audio));
        // Only cameras in the camera list.
        assert!(listed(
            &source("macos-avcapture", camera),
            CAMERA_KINDS,
            camera
        ));
        assert!(!listed(
            &source("coreaudio_input_capture", audio),
            CAMERA_KINDS,
            camera
        ));
        assert!(!listed(
            &source("ffmpeg_source", audio | camera),
            CAMERA_KINDS,
            camera
        ));
        assert!(!listed(
            &source("image_source", sys::OBS_SOURCE_VIDEO),
            CAMERA_KINDS,
            camera
        ));
    }
}

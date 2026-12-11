//! Lines up a microphone and a camera of this PC with a Teleport RS
//! picture source: both play the delay it picked (docs/DESIGN.md §7).
//!
//! The gameplay arrives that delay after capture, while a live microphone
//! and camera do not, so the voice and face come early. The microphone gets
//! the delay added to its Sync Offset, the camera a "Video Delay (Async)"
//! filter of its own. Both get the same amount, so whatever the user tuned
//! between microphone and camera stays as it was. Only what this source
//! added is changed later: the rest of the offset, and any delay the user
//! sets on our filter, are kept.
//!
//! All changes run on OBS's UI thread ([`obs::queue_ui_task`]), where the
//! Advanced Audio Properties and Filters windows make theirs.

use std::ffi::CStr;
use std::sync::{Arc, Mutex};

use obs::{Data, DataRef, Properties, SourceHandle, SourceInfo, sys};

use crate::receiver::lock;

pub const MIC: &CStr = c"sync-mic";
pub const CAMERA: &CStr = c"sync-camera";
/// What this source added to the microphone's Sync Offset, in ns, and
/// which microphone (UUID) it is in.
const MIC_ADDED: &CStr = c"sync-mic-added-ns";
const MIC_ADDED_TO: &CStr = c"sync-mic-added-to";
/// The delay this source set on the camera's filter, in ms, and which
/// camera (UUID) carries the filter.
const CAMERA_ADDED: &CStr = c"sync-camera-added-ms";
const CAMERA_ADDED_TO: &CStr = c"sync-camera-added-to";

const FILTER_UUID: &CStr = c"sync-camera-filter-uuid";

/// OBS's Video Delay (Async) filter and its setting (obs-filters).
const DELAY_FILTER: &CStr = c"async_delay_filter";
const DELAY_MS: &CStr = c"delay_ms";
/// The name of the filter this source adds to the camera.
pub const FILTER_NAME: &str = "Teleport RS Delay";

#[derive(Default)]
struct State {
    /// The chosen microphone and camera (UUIDs; empty for none).
    mic: String,
    camera: String,
    /// The delay the picture source picked last, in ns. `None` until a
    /// connection has picked one since OBS started: then nothing changes.
    delay: Option<u64>,
    mic_added: i64,
    mic_added_to: String,
    camera_added: i64,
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
            state.camera_added_to = settings.string(CAMERA_ADDED_TO);
            state.filter_uuid = settings.string(FILTER_UUID);
        }
        sync.choose(settings);
        sync
    }

    /// Follows the Microphone and Camera lists.
    pub fn choose(&self, settings: DataRef<'_>) {
        let (mic, camera) = (settings.string(MIC), settings.string(CAMERA));
        let mut state = lock(&self.0);
        if (&state.mic, &state.camera) == (&mic, &camera) {
            return;
        }
        state.mic = mic;
        state.camera = camera;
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
        settings.set_string(CAMERA_ADDED_TO, &state.camera_added_to);
        settings.set_string(FILTER_UUID, &state.filter_uuid);
    }

    /// What the last change did, for the status line; empty for nothing.
    pub fn note(&self) -> String {
        lock(&self.0).note.clone()
    }

    fn queue(&self) {
        {
            let state = lock(&self.0);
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
        let (mic, camera) = if state.removed {
            (String::new(), String::new())
        } else {
            (state.mic.clone(), state.camera.clone())
        };
        // A camera with its own sound has it delayed by the filter already.
        let mic = if mic == camera { String::new() } else { mic };
        let mut notes = Vec::new();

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
            state.camera_added_to.clear();
            state.filter_uuid.clear();
        }
        if let Some(found) = SourceHandle::by_uuid(&camera) {
            let source = found.source();
            let target = camera_target.unwrap_or(state.camera_added);
            let filter = match owned_filter(source, state) {
                Some(filter) => {
                    let current = filter.source().settings().view().int(DELAY_MS);
                    let wanted = (current - state.camera_added + target).max(0);
                    if wanted != current {
                        set_delay(filter.source(), wanted);
                    }
                    Some(filter)
                }
                None if target > 0 => add_filter(source, target),
                None => None,
            };
            if let Some(filter) = filter {
                state.filter_uuid = filter.source().uuid();
                state.camera_added = target;
                state.camera_added_to = camera.clone();
                let ms = filter.source().settings().view().int(DELAY_MS);
                notes.push(format!(
                    "'{}' shows {ms} ms later: its {} filter.",
                    source.name(),
                    filter.source().name()
                ));
            } else if state.delay.is_none() {
                notes.push(format!(
                    "'{}' is delayed once a connection starts.",
                    source.name()
                ));
            } else if target > 0 {
                notes.push(format!(
                    "Could not delay '{}': OBS's Video Delay (Async) filter is missing.",
                    source.name()
                ));
            }
        } else if !camera.is_empty() {
            notes.push("The chosen camera is not in this scene collection.".into());
        }
        state.note = notes.join(" ");
    }
}

fn set_delay(filter: obs::SourceRef, ms: i64) {
    let settings = Data::new();
    settings.view().set_int(DELAY_MS, ms);
    filter.update(&settings);
}

fn owned_filter(camera: obs::SourceRef, state: &State) -> Option<SourceHandle> {
    let filter = if state.filter_uuid.is_empty() {
        // Migrate only a saved, positive contribution on this exact camera
        // from releases that did not persist the filter UUID.
        if state.camera_added <= 0 || state.camera_added_to != camera.uuid() {
            return None;
        }
        let old = camera.filter_by_name(FILTER_NAME)?;
        if old.source().settings().view().int(DELAY_MS) < state.camera_added {
            return None;
        }
        old
    } else {
        camera.filter_by_uuid(&state.filter_uuid)?
    };
    (filter.source().kind().as_bytes() == DELAY_FILTER.to_bytes()).then_some(filter)
}

fn add_filter(camera: obs::SourceRef, ms: i64) -> Option<SourceHandle> {
    let settings = Data::new();
    settings.view().set_int(DELAY_MS, ms);
    let mut name = FILTER_NAME.to_string();
    for suffix in 2.. {
        if camera.filter_by_name(&name).is_none() {
            break;
        }
        name = format!("{FILTER_NAME} {suffix}");
    }
    let filter = SourceHandle::create(DELAY_FILTER, &name, Some(&settings))?;
    camera.add_filter(filter.source());
    camera.filter_by_uuid(&filter.source().uuid())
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
pub fn properties<S>(props: &mut Properties<S>, settings: DataRef<'_>) {
    let mut sources = obs::input_sources();
    sources.sort_by_key(|s| s.name.to_lowercase());
    let both = [MIC_KINDS, CAMERA_KINDS].concat();
    let lists = [
        (
            MIC,
            "Delay Microphone to Match",
            both.as_slice(),
            sys::OBS_SOURCE_AUDIO,
            "A microphone on this PC (Mic/Aux, an Audio Input Capture source, or a camera with sound), delayed as much as this source's picture and sound, so your voice lines up with the gameplay. Teleport RS adds the delay shown in the status line to its Sync Offset (Advanced Audio Properties) and keeps the rest of the offset as you set it.",
        ),
        (
            CAMERA,
            "Delay Camera to Match",
            CAMERA_KINDS,
            sys::OBS_SOURCE_ASYNC_VIDEO,
            "A camera on this PC (a Video Capture Device, capture card or NDI source), delayed by the same amount through a Video Delay (Async) filter named Teleport RS Delay, so your face stays in step with your voice and the gameplay. To line the camera up with the microphone, add the difference to the microphone's Sync Offset (camera lags) or to that filter's Delay (camera leads); Teleport RS keeps both.",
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
        list.long_description(help);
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

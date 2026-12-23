//! Async video, audio and A/V filters that observe data and pass it through.

use std::ffi::{CStr, c_void};
use std::marker::PhantomData;

use obs_sys as sys;

use crate::frame::{AudioFrame, AudioInfo, VideoFrame};
use crate::source::{SourceType, instance, register_source, source_info};
use crate::{DataRef, Properties, SourceRef, guard};

/// Which data a registered filter type sees. One [`Filter`] implementation
/// can be registered once per kind, each with its own id and name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterKind {
    /// Async video and audio.
    AudioVideo,
    /// Async video only.
    Video,
    /// Audio only.
    Audio,
}

impl FilterKind {
    const fn from_index(index: u8) -> Self {
        match index {
            0 => Self::AudioVideo,
            1 => Self::Video,
            _ => Self::Audio,
        }
    }

    pub fn has_video(self) -> bool {
        self != Self::Audio
    }

    pub fn has_audio(self) -> bool {
        self != Self::Video
    }

    /// Output flags as upstream obs-teleport registers them: video kinds are
    /// async-video filters (which still receive audio when they implement
    /// `filter_audio`), the audio kind an audio filter.
    fn output_flags(self) -> u32 {
        let data = if self.has_video() {
            sys::OBS_SOURCE_ASYNC_VIDEO
        } else {
            sys::OBS_SOURCE_AUDIO
        };
        data | sys::OBS_SOURCE_DO_NOT_DUPLICATE
    }
}

/// A filter that observes its parent's async video and/or audio. Data is
/// always passed through unchanged; callbacks only get read-only views.
///
/// Callbacks run on OBS's video and audio threads and must not block.
pub trait Filter: Send + Sync + Sized + 'static {
    /// `source` is the filter itself; see [`SourceRef::filter_parent_name`].
    fn create(settings: DataRef<'_>, source: SourceRef, kind: FilterKind) -> Self;

    fn update(&self, _settings: DataRef<'_>) {}

    fn defaults(_kind: FilterKind, _settings: DataRef<'_>) {}

    fn properties(&self, _props: &mut Properties<Self>) {}

    /// One async video frame of the parent (kinds with video).
    fn video(&self, _frame: &VideoFrame<'_>) {}

    /// One audio packet of the parent, in OBS's mixer format (kinds with audio).
    fn audio(&self, _audio: &AudioFrame<'_>) {}

    /// The filter was put on `parent`, which outlives its time there:
    /// `detached` comes first.
    fn attached(&self, _parent: SourceRef) {}

    /// The filter was taken off its parent, or the parent is being destroyed.
    fn detached(&self) {}
}

/// Registers `F` as a filter of `kind`. Call once per kind from
/// `obs_module_load`.
pub fn register_filter<F: Filter>(kind: FilterKind, id: &'static CStr, name: &'static CStr) {
    match kind {
        FilterKind::AudioVideo => register::<F, 0>(id, name),
        FilterKind::Video => register::<F, 1>(id, name),
        FilterKind::Audio => register::<F, 2>(id, name),
    }
}

fn register<F: Filter, const KIND: u8>(id: &'static CStr, name: &'static CStr) {
    let kind = FilterKind::from_index(KIND);
    let mut info =
        source_info::<KindOf<F, KIND>>(id, name, sys::OBS_SOURCE_TYPE_FILTER, kind.output_flags());
    if kind.has_video() {
        info.filter_video = Some(filter_video::<F>);
    }
    if kind.has_audio() {
        info.filter_audio = Some(filter_audio::<F>);
    }
    info.filter_add = Some(filter_add::<F>);
    info.filter_remove = Some(filter_remove::<F>);
    register_source(&info);
}

/// `F` registered as one kind; the kind is a const parameter so each
/// registration gets its own trampolines without global state.
struct KindOf<F, const KIND: u8>(PhantomData<F>);

impl<F: Filter, const KIND: u8> SourceType for KindOf<F, KIND> {
    type Instance = F;

    fn create(settings: DataRef<'_>, source: SourceRef) -> F {
        F::create(settings, source, FilterKind::from_index(KIND))
    }
    fn update(instance: &F, settings: DataRef<'_>) {
        instance.update(settings);
    }
    fn defaults(settings: DataRef<'_>) {
        F::defaults(FilterKind::from_index(KIND), settings);
    }
    fn properties(instance: &F, props: &mut Properties<F>) {
        instance.properties(props);
    }
}

unsafe extern "C" fn filter_video<F: Filter>(
    data: *mut c_void,
    frame: *mut sys::obs_source_frame,
) -> *mut sys::obs_source_frame {
    guard("filter video", frame, || {
        // SAFETY: `data` is the live instance from `create`.
        let Some(instance) = (unsafe { instance::<F>(data) }) else {
            return frame;
        };
        // SAFETY: `frame` is NULL or valid for the call.
        if let Some(view) = unsafe { VideoFrame::from_source_frame(frame) } {
            instance.video(&view);
        }
        frame
    })
}

unsafe extern "C" fn filter_audio<F: Filter>(
    data: *mut c_void,
    audio: *mut sys::obs_audio_data,
) -> *mut sys::obs_audio_data {
    guard("filter audio", audio, || {
        // SAFETY: `data` is the live instance from `create`.
        let Some(instance) = (unsafe { instance::<F>(data) }) else {
            return audio;
        };
        // SAFETY: `audio` is NULL or valid for the call.
        let Some(packet) = (unsafe { audio.as_ref() }) else {
            return audio;
        };
        let Some(info) = AudioInfo::global() else {
            return audio;
        };
        // SAFETY: filter audio is OBS mixer audio: planar f32 with one plane
        // of `frames` samples per channel, valid for the call.
        let view = unsafe { AudioFrame::new(packet.data, packet.frames, packet.timestamp, info) };
        instance.audio(&view);
        audio
    })
}

unsafe extern "C" fn filter_add<F: Filter>(data: *mut c_void, parent: *mut sys::obs_source_t) {
    guard("filter add", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(instance) = unsafe { instance::<F>(data) } {
            instance.attached(SourceRef::from_raw(parent));
        }
    });
}

unsafe extern "C" fn filter_remove<F: Filter>(data: *mut c_void, _parent: *mut sys::obs_source_t) {
    guard("filter remove", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(instance) = unsafe { instance::<F>(data) } {
            instance.detached();
        }
    });
}

/// A filter that passes its parent's video through unchanged and sends it
/// some other way, through an [`View`](crate::View) of the parent: works on
/// sync sources (scenes, Game Capture), which never call `filter_video`.
/// Audio arrives as for [`Filter`] when the parent has its own.
pub trait ViewFilter: Send + Sync + Sized + 'static {
    /// `source` is the filter itself.
    fn create(settings: DataRef<'_>, source: SourceRef) -> Self;

    fn update(&self, _settings: DataRef<'_>) {}

    fn defaults(_settings: DataRef<'_>) {}

    fn properties(&self, _props: &mut Properties<Self>) {}

    /// Every video tick (graphics thread): the parent and its size, or
    /// `None` while the filter is detached or disabled or the parent was
    /// removed (drop every reference to it then, or it is never destroyed).
    fn tick(&self, parent: Option<(SourceRef, u32, u32)>);

    /// One audio packet of the parent, in OBS's mixer format.
    fn audio(&self, _audio: &AudioFrame<'_>) {}

    /// The filter was put on `parent`, which outlives its time there:
    /// `detached` comes first.
    fn attached(&self, _parent: SourceRef) {}

    /// The filter was taken off its parent, or the parent is being destroyed.
    fn detached(&self) {}

    /// The filter itself, as passed to `create`.
    fn filter(&self) -> SourceRef;
}

/// Registers `F` as an effect filter. Call from `obs_module_load`.
///
/// Flagged video only: OBS's Filters dialog never lists a filter that
/// declares audio under Effect Filters, and offers it under Audio/Video
/// Filters only on sources with audio, so Display Capture and scenes would
/// have no way to add it. `filter_audio` still gets the parent's audio:
/// libobs calls it for every filter that has one, whatever its flags.
pub fn register_view_filter<F: ViewFilter>(id: &'static CStr, name: &'static CStr) {
    let mut info = source_info::<ViewKind<F>>(
        id,
        name,
        sys::OBS_SOURCE_TYPE_FILTER,
        sys::OBS_SOURCE_VIDEO | sys::OBS_SOURCE_DO_NOT_DUPLICATE,
    );
    info.video_render = Some(view_render::<F>);
    info.video_tick = Some(view_tick::<F>);
    info.filter_audio = Some(view_audio::<F>);
    info.filter_add = Some(view_add::<F>);
    info.filter_remove = Some(view_remove::<F>);
    register_source(&info);
}

struct ViewKind<F>(PhantomData<F>);

impl<F: ViewFilter> SourceType for ViewKind<F> {
    type Instance = F;

    fn create(settings: DataRef<'_>, source: SourceRef) -> F {
        F::create(settings, source)
    }
    fn update(instance: &F, settings: DataRef<'_>) {
        instance.update(settings);
    }
    fn defaults(settings: DataRef<'_>) {
        F::defaults(settings);
    }
    fn properties(instance: &F, props: &mut Properties<F>) {
        instance.properties(props);
    }
}

unsafe extern "C" fn view_render<F: ViewFilter>(data: *mut c_void, _effect: *mut sys::gs_effect_t) {
    guard("view filter render", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(instance) = unsafe { instance::<F>(data) } {
            // SAFETY: the filter is valid while it renders.
            unsafe { sys::obs_source_skip_video_filter(instance.filter().as_ptr()) };
        }
    });
}

unsafe extern "C" fn view_tick<F: ViewFilter>(data: *mut c_void, _seconds: f32) {
    guard("view filter tick", (), || {
        // SAFETY: `data` is the live instance from `create`.
        let Some(instance) = (unsafe { instance::<F>(data) }) else {
            return;
        };
        let filter = instance.filter().as_ptr();
        // SAFETY: the filter is valid while it ticks; its parent is NULL or
        // alive for the tick.
        let parent = unsafe {
            let parent = sys::obs_filter_get_parent(filter);
            (!parent.is_null()
                && sys::obs_source_enabled(filter)
                && !sys::obs_source_removed(parent))
            .then(|| {
                (
                    SourceRef::from_raw(parent),
                    sys::obs_source_get_width(parent),
                    sys::obs_source_get_height(parent),
                )
            })
        };
        instance.tick(parent);
    });
}

unsafe extern "C" fn view_audio<F: ViewFilter>(
    data: *mut c_void,
    audio: *mut sys::obs_audio_data,
) -> *mut sys::obs_audio_data {
    guard("view filter audio", audio, || {
        // SAFETY: `data` is the live instance; `audio` is NULL or valid.
        let (Some(instance), Some(packet)) =
            (unsafe { instance::<F>(data) }, unsafe { audio.as_ref() })
        else {
            return audio;
        };
        let Some(info) = AudioInfo::global() else {
            return audio;
        };
        // SAFETY: filter audio is OBS mixer audio, valid for the call.
        let view = unsafe { AudioFrame::new(packet.data, packet.frames, packet.timestamp, info) };
        instance.audio(&view);
        audio
    })
}

unsafe extern "C" fn view_add<F: ViewFilter>(data: *mut c_void, parent: *mut sys::obs_source_t) {
    guard("view filter add", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(instance) = unsafe { instance::<F>(data) } {
            instance.attached(SourceRef::from_raw(parent));
        }
    });
}

unsafe extern "C" fn view_remove<F: ViewFilter>(
    data: *mut c_void,
    _parent: *mut sys::obs_source_t,
) {
    guard("view filter remove", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(instance) = unsafe { instance::<F>(data) } {
            instance.detached();
        }
    });
}

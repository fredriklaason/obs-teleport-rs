use std::ffi::{CStr, c_char, c_void};
use std::ptr::NonNull;

use obs_sys as sys;

use crate::frame::{ColorParams, VideoFormat, speakers_from_channels};
use crate::{Data, DataRef, Properties, guard, string_from_ptr};

/// A registered OBS source handle.
///
/// Valid while the instance that owns it lives (or, from
/// [`SourceHandle::source`], while the handle lives). OBS guarantees a source
/// outlives its instance's `destroy`, and every thread that uses this handle
/// is joined in `Drop` (docs/DESIGN.md §9 rule 2), so it may be sent to those threads.
#[derive(Clone, Copy)]
pub struct SourceRef(*mut sys::obs_source_t);

// SAFETY: see the type docs; libobs source functions are thread-safe.
unsafe impl Send for SourceRef {}
// SAFETY: as above.
unsafe impl Sync for SourceRef {}

/// One video frame to hand to OBS with [`SourceRef::output_video`].
pub struct VideoOut<'a> {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    /// One slice per plane, in OBS's plane order for `format`.
    pub planes: &'a [&'a [u8]],
    /// Bytes per row of each plane; same length as `planes`.
    pub linesizes: &'a [u32],
    pub color: ColorParams,
    pub trc: Trc,
    /// Nanoseconds in the `os_gettime_ns` domain.
    pub timestamp: u64,
}

/// `enum video_trc`: how OBS reads the frame's values; PQ and HLG are HDR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Trc {
    #[default]
    Default,
    Pq,
    Hlg,
}

impl SourceRef {
    pub(crate) fn from_raw(source: *mut sys::obs_source_t) -> Self {
        Self(source)
    }

    /// A strong reference that keeps the source alive until dropped, or
    /// `None` if the source is already being destroyed. Dropping the last one
    /// destroys the source on the dropping thread, which calls its filters'
    /// `filter_remove`: drop it with no lock held that those take.
    pub fn get_ref(self) -> Option<SourceHandle> {
        // SAFETY: the source is valid (type docs); OBS returns a new
        // reference or NULL.
        NonNull::new(unsafe { sys::obs_source_get_ref(self.0) }).map(SourceHandle)
    }

    pub fn as_ptr(self) -> *mut sys::obs_source_t {
        self.0
    }

    /// The user-visible name of the source.
    pub fn name(self) -> String {
        // SAFETY: the source is valid (type docs); the name lives as long as it.
        string_from_ptr(unsafe { sys::obs_source_get_name(self.0) })
    }

    /// Whether the source is enabled: for a filter, its eye icon in the
    /// Filters dialog. OBS stores the new state before it emits `enable`,
    /// but marks a new source enabled only after its `create` returns.
    pub fn enabled(self) -> bool {
        // SAFETY: the source is valid (type docs).
        unsafe { sys::obs_source_enabled(self.0) }
    }

    /// Name of the source a filter is attached to. Call it from the filter's
    /// own callbacks, where OBS keeps the parent alive.
    pub fn filter_parent_name(self) -> Option<String> {
        // SAFETY: the filter is valid; the parent is NULL or alive for the
        // duration of the filter callback.
        let parent = unsafe { sys::obs_filter_get_parent(self.0) };
        if parent.is_null() {
            return None;
        }
        // SAFETY: `parent` is alive as stated above.
        Some(string_from_ptr(unsafe { sys::obs_source_get_name(parent) }))
    }

    /// A new reference to the source's current settings.
    pub fn settings(self) -> Data {
        // SAFETY: the source is valid; OBS returns a new reference.
        unsafe { Data::from_owned_raw(sys::obs_source_get_settings(self.0)) }
            .expect("obs_source_get_settings returned NULL")
    }

    /// Merges `settings` into the source's settings and calls its `update`.
    pub fn update(self, settings: &Data) {
        // SAFETY: both objects are valid; OBS does not keep `settings`.
        unsafe { sys::obs_source_update(self.0, settings.as_ptr()) };
    }

    /// Outputs one async video frame. Thread-safe: call it from worker threads.
    /// Returns false (and outputs nothing) if `planes` and `linesizes` differ
    /// in length or hold more than `MAX_AV_PLANES` entries.
    ///
    /// # Safety
    /// Every plane must hold all the bytes OBS reads for `format` at
    /// `width × height` with its linesize: rows per plane and bytes per row
    /// come from the format's layout (`media::format`).
    pub unsafe fn output_video(self, frame: &VideoOut<'_>) -> bool {
        let count = frame.planes.len();
        if count != frame.linesizes.len() || count > sys::MAX_AV_PLANES as usize {
            return false;
        }
        let mut out = sys::obs_source_frame2 {
            width: frame.width,
            height: frame.height,
            timestamp: frame.timestamp,
            format: frame.format.to_raw(),
            range: if frame.color.full_range {
                sys::VIDEO_RANGE_FULL
            } else {
                sys::VIDEO_RANGE_PARTIAL
            },
            color_matrix: frame.color.matrix,
            color_range_min: frame.color.range_min,
            color_range_max: frame.color.range_max,
            trc: match frame.trc {
                Trc::Default => sys::VIDEO_TRC_DEFAULT,
                Trc::Pq => sys::VIDEO_TRC_PQ,
                Trc::Hlg => sys::VIDEO_TRC_HLG,
            } as u8,
            ..Default::default()
        };
        for (i, (plane, linesize)) in frame.planes.iter().zip(frame.linesizes).enumerate() {
            out.data[i] = plane.as_ptr().cast_mut();
            out.linesize[i] = *linesize;
        }
        // SAFETY: the source is valid; OBS copies the frame before returning
        // and only reads the planes, whose sizes the caller guarantees.
        unsafe { sys::obs_source_output_video2(self.0, &out) };
        true
    }

    /// Outputs planar f32 audio, one slice per channel. Thread-safe.
    ///
    /// Returns false (and outputs nothing) if the channel count has no OBS
    /// speaker layout (1–6 or 8) or the channels differ in length.
    pub fn output_audio(self, channels: &[&[f32]], sample_rate: u32, timestamp: u64) -> bool {
        let Some(speakers) = speakers_from_channels(channels.len()) else {
            return false;
        };
        let frames = channels[0].len();
        let Ok(frames_u32) = u32::try_from(frames) else {
            return false;
        };
        if channels.iter().any(|c| c.len() != frames) {
            return false;
        }
        let mut out = sys::obs_source_audio {
            frames: frames_u32,
            speakers,
            format: sys::AUDIO_FORMAT_FLOAT_PLANAR,
            samples_per_sec: sample_rate,
            timestamp,
            ..Default::default()
        };
        for (i, channel) in channels.iter().enumerate() {
            out.data[i] = channel.as_ptr().cast();
        }
        // SAFETY: the source is valid; every plane holds `frames` f32 samples
        // and OBS copies them before returning.
        unsafe { sys::obs_source_output_audio(self.0, &out) };
        true
    }

    /// Shows each async frame as soon as it arrives instead of buffering to
    /// its timestamp: lower latency, less smooth.
    pub fn set_async_unbuffered(self, unbuffered: bool) {
        // SAFETY: the source is valid (type docs).
        unsafe { sys::obs_source_set_async_unbuffered(self.0, unbuffered) };
    }

    /// Whether OBS also plays the source on its monitoring device.
    pub fn monitoring(self) -> Monitoring {
        if let Some(newer) = crate::newer::monitoring() {
            // SAFETY: the source is valid (type docs).
            return if unsafe { (newer.get)(self.0) } {
                Monitoring::On
            } else {
                Monitoring::Off
            };
        }
        // SAFETY: as above.
        Monitoring::from_raw(unsafe { sys::obs_source_get_monitoring_type(self.0) }.into())
    }

    /// Turns monitoring on or off, as Advanced Audio Properties does; on
    /// leaves the source in the output (OBS 33 has nothing else). OBS emits
    /// the source's `audio_monitoring` signal.
    pub fn set_monitoring(self, on: bool) {
        if let Some(newer) = crate::newer::monitoring() {
            // SAFETY: the source is valid (type docs).
            unsafe { (newer.set)(self.0, on) };
            return;
        }
        let kind = if on {
            sys::OBS_MONITORING_TYPE_MONITOR_AND_OUTPUT
        } else {
            sys::OBS_MONITORING_TYPE_NONE
        };
        // SAFETY: as above.
        unsafe { sys::obs_source_set_monitoring_type(self.0, kind) };
    }

    /// The audio tracks the source's audio goes to: bit n is track n + 1.
    pub fn audio_mixers(self) -> u32 {
        // SAFETY: the source is valid (type docs).
        unsafe { sys::obs_source_get_audio_mixers(self.0) }
    }

    /// Sets the tracks the source's audio goes to, as Advanced Audio
    /// Properties does.
    pub fn set_audio_mixers(self, mixers: u32) {
        // SAFETY: the source is valid (type docs).
        unsafe { sys::obs_source_set_audio_mixers(self.0, mixers) };
    }

    /// Clears the displayed video (outputs a NULL frame). Thread-safe.
    pub fn clear(self) {
        // SAFETY: the source is valid; a NULL frame is OBS's documented way to
        // clear async video.
        unsafe { sys::obs_source_output_video2(self.0, std::ptr::null()) };
    }
}

/// Whether OBS plays a source on its monitoring device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Monitoring {
    Off,
    /// Monitoring device and the output.
    On,
    /// OBS 32's Monitor Only: monitoring device, left out of the output.
    /// OBS 33 has no such mode: a source with no tracks ticked is left out.
    MonitorOnly,
}

impl Monitoring {
    pub(crate) fn from_raw(kind: i64) -> Self {
        match kind {
            k if k == i64::from(sys::OBS_MONITORING_TYPE_MONITOR_ONLY) => Monitoring::MonitorOnly,
            k if k == i64::from(sys::OBS_MONITORING_TYPE_MONITOR_AND_OUTPUT) => Monitoring::On,
            _ => Monitoring::Off,
        }
    }
}

/// An OBS input source type. One value of `Self` exists per source instance;
/// OBS may call into it from several threads, so it must be `Sync`, and its
/// `Drop` must stop and join every thread it started.
pub trait InputSource: Send + Sync + Sized + 'static {
    /// Unique type id, for example `c"obs-teleport-rs-source"`.
    const ID: &'static CStr;
    /// Name shown in the Sources → Add menu.
    const NAME: &'static CStr;
    /// `OBS_SOURCE_*` output flags.
    const OUTPUT_FLAGS: u32;

    fn create(settings: DataRef<'_>, source: SourceRef) -> Self;

    fn update(&self, _settings: DataRef<'_>) {}

    /// Default settings for new sources of this type.
    fn defaults(_settings: DataRef<'_>) {}

    fn properties(&self, _props: &mut Properties<Self>) {}

    /// The source became visible in the program output.
    fn activate(&self) {}

    fn deactivate(&self) {}

    /// OBS is saving the source (UI thread); write runtime state into
    /// `settings` so it persists with the scene collection.
    fn save(&self, _settings: DataRef<'_>) {}
}

/// Registers `S` with OBS. Call from `obs_module_load`.
pub fn register_input<S: InputSource>() {
    let info = sys::obs_source_info {
        activate: Some(activate::<S>),
        deactivate: Some(deactivate::<S>),
        save: Some(save::<S>),
        ..source_info::<Input<S>>(S::ID, S::NAME, sys::OBS_SOURCE_TYPE_INPUT, S::OUTPUT_FLAGS)
    };
    register_source(&info);
}

/// The hidden source behind a plugin's Tools dialog (docs/DESIGN.md §1 "dummy-source
/// trick"): the frontend can only show properties of a source, so global
/// settings live in a private source of this type, which never renders.
pub trait SettingsSource: Send + Sync + Sized + 'static {
    const ID: &'static CStr;
    /// Title of the properties dialog.
    const NAME: &'static CStr;

    fn create(settings: DataRef<'_>, source: SourceRef) -> Self;

    fn update(&self, _settings: DataRef<'_>) {}

    fn defaults(_settings: DataRef<'_>) {}

    fn properties(&self, _props: &mut Properties<Self>) {}
}

/// Registers `S` as a filter type with `OBS_SOURCE_CAP_DISABLED`, which keeps
/// it out of every menu. Create the instance with [`SourceHandle::create_private`].
pub fn register_settings_source<S: SettingsSource>() {
    register_source(&source_info::<Settings<S>>(
        S::ID,
        S::NAME,
        sys::OBS_SOURCE_TYPE_FILTER,
        sys::OBS_SOURCE_CAP_DISABLED,
    ));
}

/// An owned reference to a source the plugin created; released on drop.
pub struct SourceHandle(NonNull<sys::obs_source_t>);

// SAFETY: the reference count is atomic and the libobs source functions used
// through this handle are thread-safe.
unsafe impl Send for SourceHandle {}
// SAFETY: as above.
unsafe impl Sync for SourceHandle {}

impl SourceHandle {
    /// Creates a private source (not saved with the scene collection and not
    /// listed in the UI). `None` if `id` is not a registered type.
    pub fn create_private(id: &CStr, name: &CStr, settings: Option<&Data>) -> Option<Self> {
        let settings = settings.map_or(std::ptr::null_mut(), Data::as_ptr);
        // SAFETY: valid strings; `settings` is NULL or valid and OBS takes its
        // own reference. OBS returns a new reference or NULL.
        let raw = unsafe { sys::obs_source_create_private(id.as_ptr(), name.as_ptr(), settings) };
        NonNull::new(raw).map(Self)
    }

    pub fn source(&self) -> SourceRef {
        SourceRef(self.0.as_ptr())
    }

    /// Takes over one reference OBS returned.
    pub(crate) fn from_owned(source: NonNull<sys::obs_source_t>) -> Self {
        Self(source)
    }
}

impl Drop for SourceHandle {
    fn drop(&mut self) {
        // SAFETY: `self` owns exactly one reference.
        unsafe { sys::obs_source_release(self.0.as_ptr()) };
    }
}

// --- Shared trampolines ------------------------------------------------------

/// What every source-like type provides, so one set of trampolines serves
/// inputs, filters and the settings source.
pub(crate) trait SourceType: 'static {
    type Instance: Send + Sync + 'static;

    fn create(settings: DataRef<'_>, source: SourceRef) -> Self::Instance;
    fn update(instance: &Self::Instance, settings: DataRef<'_>);
    fn defaults(settings: DataRef<'_>);
    fn properties(instance: &Self::Instance, props: &mut Properties<Self::Instance>);
}

struct Input<S>(S);

impl<S: InputSource> SourceType for Input<S> {
    type Instance = S;

    fn create(settings: DataRef<'_>, source: SourceRef) -> S {
        S::create(settings, source)
    }
    fn update(instance: &S, settings: DataRef<'_>) {
        instance.update(settings);
    }
    fn defaults(settings: DataRef<'_>) {
        S::defaults(settings);
    }
    fn properties(instance: &S, props: &mut Properties<S>) {
        instance.properties(props);
    }
}

struct Settings<S>(S);

impl<S: SettingsSource> SourceType for Settings<S> {
    type Instance = S;

    fn create(settings: DataRef<'_>, source: SourceRef) -> S {
        S::create(settings, source)
    }
    fn update(instance: &S, settings: DataRef<'_>) {
        instance.update(settings);
    }
    fn defaults(settings: DataRef<'_>) {
        S::defaults(settings);
    }
    fn properties(instance: &S, props: &mut Properties<S>) {
        instance.properties(props);
    }
}

/// The `obs_source_info` common to every type: lifecycle, settings and
/// properties. The display name travels as `type_data`, so one `get_name`
/// serves all types without global state.
pub(crate) fn source_info<T: SourceType>(
    id: &'static CStr,
    name: &'static CStr,
    type_: sys::obs_source_type,
    output_flags: u32,
) -> sys::obs_source_info {
    sys::obs_source_info {
        id: id.as_ptr(),
        type_,
        output_flags,
        type_data: name.as_ptr().cast_mut().cast(),
        get_name: Some(get_name),
        create: Some(create::<T>),
        destroy: Some(destroy::<T>),
        update: Some(update::<T>),
        get_defaults: Some(get_defaults::<T>),
        get_properties: Some(get_properties::<T>),
        ..Default::default()
    }
}

pub(crate) fn register_source(info: &sys::obs_source_info) {
    // SAFETY: `info` is fully initialised and OBS copies it; every string it
    // points to is 'static.
    unsafe { sys::obs_register_source_s(info, size_of::<sys::obs_source_info>()) };
}

/// `get_name` for every source and output type: `type_data` is the name.
pub(crate) unsafe extern "C" fn get_name(type_data: *mut c_void) -> *const c_char {
    type_data.cast_const().cast()
}

/// The instance behind an OBS `data` pointer.
///
/// # Safety
/// `data` must be NULL or a pointer from `Box::into_raw` in `create` whose
/// `destroy` has not run.
pub(crate) unsafe fn instance<'a, I>(data: *mut c_void) -> Option<&'a I> {
    // SAFETY: per the function contract.
    unsafe { data.cast::<I>().as_ref() }
}

unsafe extern "C" fn create<T: SourceType>(
    settings: *mut sys::obs_data_t,
    source: *mut sys::obs_source_t,
) -> *mut c_void {
    guard("source create", std::ptr::null_mut(), || {
        // SAFETY: OBS passes valid settings for the duration of the call.
        let settings = unsafe { DataRef::from_raw(settings) };
        Box::into_raw(Box::new(T::create(settings, SourceRef(source)))).cast()
    })
}

unsafe extern "C" fn destroy<T: SourceType>(data: *mut c_void) {
    guard("source destroy", (), || {
        if !data.is_null() {
            // SAFETY: `data` came from `Box::into_raw` in `create` and OBS
            // calls destroy exactly once.
            drop(unsafe { Box::from_raw(data.cast::<T::Instance>()) });
        }
    });
}

unsafe extern "C" fn update<T: SourceType>(data: *mut c_void, settings: *mut sys::obs_data_t) {
    guard("source update", (), || {
        // SAFETY: `data` is the live instance from `create`.
        let Some(instance) = (unsafe { instance::<T::Instance>(data) }) else {
            return;
        };
        // SAFETY: OBS passes valid settings for the duration of the call.
        T::update(instance, unsafe { DataRef::from_raw(settings) });
    });
}

unsafe extern "C" fn get_defaults<T: SourceType>(settings: *mut sys::obs_data_t) {
    guard("source defaults", (), || {
        // SAFETY: OBS passes valid settings for the duration of the call.
        T::defaults(unsafe { DataRef::from_raw(settings) });
    });
}

unsafe extern "C" fn get_properties<T: SourceType>(
    data: *mut c_void,
) -> *mut sys::obs_properties_t {
    guard("source properties", std::ptr::null_mut(), || {
        // SAFETY: `data` is NULL (type-level query) or the live instance.
        // Without an instance there is nothing for callbacks to receive, so
        // OBS gets no properties.
        let Some(instance) = (unsafe { instance::<T::Instance>(data) }) else {
            return std::ptr::null_mut();
        };
        let mut props = Properties::new(instance);
        T::properties(instance, &mut props);
        props.into_raw()
    })
}

unsafe extern "C" fn activate<S: InputSource>(data: *mut c_void) {
    guard("source activate", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(instance) = unsafe { instance::<S>(data) } {
            instance.activate();
        }
    });
}

unsafe extern "C" fn deactivate<S: InputSource>(data: *mut c_void) {
    guard("source deactivate", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(instance) = unsafe { instance::<S>(data) } {
            instance.deactivate();
        }
    });
}

unsafe extern "C" fn save<S: InputSource>(data: *mut c_void, settings: *mut sys::obs_data_t) {
    guard("source save", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(instance) = unsafe { instance::<S>(data) } {
            // SAFETY: OBS passes valid settings for the duration of the call.
            instance.save(unsafe { DataRef::from_raw(settings) });
        }
    });
}

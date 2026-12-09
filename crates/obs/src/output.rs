//! Raw A/V outputs (`OBS_OUTPUT_AV`): the program feed as uncompressed frames.

use std::ffi::{CStr, c_void};
use std::ptr::NonNull;

use obs_sys as sys;

use crate::frame::{AudioFrame, AudioInfo, ColorParams, VideoDesc, VideoFormat, VideoFrame};
use crate::source::{get_name, instance};
use crate::{DataRef, guard};

/// An output handle passed to [`RawOutput::create`].
///
/// Valid until the instance is destroyed; OBS stops the output and its data
/// callbacks before `destroy`, and the instance joins its own threads in
/// `Drop`, so it may be sent to those threads.
#[derive(Clone, Copy)]
pub struct OutputRef(*mut sys::obs_output_t);

// SAFETY: see the type docs; the libobs output functions used here are
// thread-safe.
unsafe impl Send for OutputRef {}
// SAFETY: as above.
unsafe impl Sync for OutputRef {}

impl OutputRef {
    pub(crate) fn from_raw(output: *mut sys::obs_output_t) -> Self {
        Self(output)
    }

    pub fn as_ptr(self) -> *mut sys::obs_output_t {
        self.0
    }

    /// The name the output was created with.
    pub fn name(self) -> String {
        // SAFETY: the output is valid; the name is NULL or owned by it.
        crate::string_from_ptr(unsafe { sys::obs_output_get_name(self.0) })
    }

    pub fn active(self) -> bool {
        // SAFETY: the output is valid (type docs).
        unsafe { sys::obs_output_active(self.0) }
    }

    /// `obs_output_start`: calls the type's `start`. Thread-safe.
    pub fn start(self) -> bool {
        // SAFETY: the output is valid (type docs).
        unsafe { sys::obs_output_start(self.0) }
    }

    /// `obs_output_stop`: calls the type's `stop` if active. Thread-safe.
    pub fn stop(self) {
        // SAFETY: the output is valid (type docs).
        unsafe { sys::obs_output_stop(self.0) };
    }

    /// Takes frames from `video` (a canvas's) instead of OBS's main video, and
    /// audio from OBS's mixer. Only while stopped.
    pub fn set_video(self, video: crate::VideoRef) {
        // SAFETY: both are valid; the caller keeps the video alive while the
        // output runs.
        unsafe { sys::obs_output_set_media(self.0, video.as_ptr(), sys::obs_get_audio()) };
    }

    pub fn can_begin_data_capture(self) -> bool {
        // SAFETY: the output is valid; the flags argument is unused since OBS 30.
        unsafe { sys::obs_output_can_begin_data_capture(self.0, 0) }
    }

    /// Connects the raw callbacks; frames start arriving after this.
    pub fn begin_data_capture(self) -> bool {
        // SAFETY: as above.
        unsafe { sys::obs_output_begin_data_capture(self.0, 0) }
    }

    /// Disconnects the raw callbacks and marks the output stopped.
    pub fn end_data_capture(self) {
        // SAFETY: the output is valid.
        unsafe { sys::obs_output_end_data_capture(self.0) };
    }

    /// Asks OBS to convert video to `format` before `raw_video`, keeping the
    /// output's size, colour space and range. Call before
    /// [`begin_data_capture`](Self::begin_data_capture). False if the output
    /// has no video.
    pub fn set_video_conversion(self, format: VideoFormat) -> bool {
        // SAFETY: the output is valid; the video info lives as long as OBS's
        // video output.
        let Some(info) = (unsafe { video_output_info(self.0) }) else {
            return false;
        };
        let conversion = sys::video_scale_info {
            format: format.to_raw(),
            // SAFETY: the output is valid.
            width: unsafe { sys::obs_output_get_width(self.0) },
            // SAFETY: the output is valid.
            height: unsafe { sys::obs_output_get_height(self.0) },
            range: info.range,
            colorspace: info.colorspace,
        };
        // SAFETY: the output is valid; OBS copies `conversion`.
        unsafe { sys::obs_output_set_video_conversion(self.0, &conversion) };
        true
    }

    /// OBS's own video format, before any conversion this output asked for.
    pub fn native_video_format(self) -> Option<VideoFormat> {
        // SAFETY: the output is valid.
        let info = unsafe { video_output_info(self.0) }?;
        VideoFormat::from_raw(info.format)
    }

    /// The video `raw_video` delivers: OBS's video after any conversion.
    pub fn video_info(self) -> Option<VideoOutputInfo> {
        // SAFETY: the output is valid.
        let info = unsafe { video_output_info(self.0) }?;
        // SAFETY: the output is valid.
        let desc = unsafe { video_desc(self.0) }?;
        Some(VideoOutputInfo {
            format: desc.format,
            width: desc.width,
            height: desc.height,
            fps_num: info.fps_num,
            fps_den: info.fps_den,
            color: desc.color,
        })
    }

    /// The audio `raw_audio` delivers.
    pub fn audio_info(self) -> Option<AudioInfo> {
        // SAFETY: the output is valid; its audio is NULL or valid.
        unsafe { AudioInfo::of_output(sys::obs_output_audio(self.0)) }
    }
}

pub use crate::frame::VideoOutputInfo;

/// # Safety
/// `output` must be valid.
unsafe fn video_output_info<'a>(
    output: *mut sys::obs_output_t,
) -> Option<&'a sys::video_output_info> {
    // SAFETY: the output is valid; its video is NULL or valid, and the info
    // lives as long as the video output.
    unsafe {
        let video = sys::obs_output_video(output);
        if video.is_null() {
            return None;
        }
        sys::video_output_get_info(video).as_ref()
    }
}

/// Layout of the frames `raw_video` receives: the conversion if one is set,
/// else OBS's video format, at the output's (possibly scaled) size.
///
/// # Safety
/// `output` must be valid.
unsafe fn video_desc(output: *mut sys::obs_output_t) -> Option<VideoDesc> {
    // SAFETY: the output is valid.
    let info = unsafe { video_output_info(output) }?;
    // SAFETY: the output is valid; the conversion is NULL or owned by it.
    let conversion = unsafe { sys::obs_output_get_video_conversion(output).as_ref() };
    let (format, colorspace, range) = match conversion {
        Some(c) if c.format != sys::VIDEO_FORMAT_NONE => (c.format, c.colorspace, c.range),
        _ => (info.format, info.colorspace, info.range),
    };
    let format = VideoFormat::from_raw(format)?;
    // OBS scales to a conversion's size when it has one, even after the
    // output size changed; describe what is delivered.
    // SAFETY: the output is valid.
    let (mut width, mut height) = unsafe {
        (
            sys::obs_output_get_width(output),
            sys::obs_output_get_height(output),
        )
    };
    if let Some(c) = conversion
        && c.width != 0
        && c.height != 0
    {
        (width, height) = (c.width, c.height);
    }
    Some(VideoDesc {
        format,
        width,
        height,
        color: ColorParams::for_format(colorspace, range, format)?,
    })
}

/// A raw A/V output type. One value of `Self` exists per output instance.
///
/// `raw_video` and `raw_audio` run on OBS's video and audio threads and must
/// not block. `stop` may be called more than once and must be idempotent.
pub trait RawOutput: Send + Sync + Sized + 'static {
    const ID: &'static CStr;
    const NAME: &'static CStr;
    /// False registers a video-only output; `raw_audio` is never called.
    const AUDIO: bool = true;

    fn create(settings: DataRef<'_>, output: OutputRef) -> Self;

    /// Returns whether the output started. Typically checks
    /// [`OutputRef::can_begin_data_capture`] and calls
    /// [`OutputRef::begin_data_capture`] now or later.
    fn start(&self) -> bool;

    /// `ts` is the OBS timestamp to stop at, 0 for immediately.
    fn stop(&self, ts: u64);

    fn raw_video(&self, _frame: &VideoFrame<'_>) {}

    fn raw_audio(&self, _audio: &AudioFrame<'_>) {}
}

/// Registers `O` with OBS. Call from `obs_module_load`.
pub fn register_output<O: RawOutput>() {
    let info = sys::obs_output_info {
        id: O::ID.as_ptr(),
        flags: if O::AUDIO {
            sys::OBS_OUTPUT_AV
        } else {
            sys::OBS_OUTPUT_VIDEO
        },
        type_data: O::NAME.as_ptr().cast_mut().cast(),
        get_name: Some(get_name),
        create: Some(create::<O>),
        destroy: Some(destroy::<O>),
        start: Some(start::<O>),
        stop: Some(stop::<O>),
        raw_video: Some(raw_video::<O>),
        raw_audio: if O::AUDIO { Some(raw_audio::<O>) } else { None },
        ..Default::default()
    };
    // SAFETY: `info` is fully initialised and OBS copies it; every string it
    // points to is 'static.
    unsafe { sys::obs_register_output_s(&info, size_of::<sys::obs_output_info>()) };
}

/// The boxed instance: the trampolines need the output pointer to describe
/// raw video, which `video_data` does not carry.
struct Instance<O> {
    output: OutputRef,
    inner: O,
}

unsafe extern "C" fn create<O: RawOutput>(
    settings: *mut sys::obs_data_t,
    output: *mut sys::obs_output_t,
) -> *mut c_void {
    guard("output create", std::ptr::null_mut(), || {
        let output = OutputRef(output);
        // SAFETY: OBS passes valid settings for the duration of the call.
        let inner = O::create(unsafe { DataRef::from_raw(settings) }, output);
        Box::into_raw(Box::new(Instance { output, inner })).cast()
    })
}

unsafe extern "C" fn destroy<O: RawOutput>(data: *mut c_void) {
    guard("output destroy", (), || {
        if !data.is_null() {
            // SAFETY: `data` came from `Box::into_raw` in `create` and OBS
            // calls destroy exactly once.
            drop(unsafe { Box::from_raw(data.cast::<Instance<O>>()) });
        }
    });
}

unsafe extern "C" fn start<O: RawOutput>(data: *mut c_void) -> bool {
    guard("output start", false, || {
        // SAFETY: `data` is the live instance from `create`.
        unsafe { instance::<Instance<O>>(data) }.is_some_and(|i| i.inner.start())
    })
}

unsafe extern "C" fn stop<O: RawOutput>(data: *mut c_void, ts: u64) {
    guard("output stop", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(i) = unsafe { instance::<Instance<O>>(data) } {
            i.inner.stop(ts);
        }
    });
}

unsafe extern "C" fn raw_video<O: RawOutput>(data: *mut c_void, frame: *mut sys::video_data) {
    guard("output raw_video", (), || {
        // SAFETY: `data` is the live instance from `create`.
        let Some(i) = (unsafe { instance::<Instance<O>>(data) }) else {
            return;
        };
        // SAFETY: the output is alive while it delivers data.
        let Some(desc) = (unsafe { video_desc(i.output.0) }) else {
            return;
        };
        // SAFETY: `frame` is valid for the call and laid out as `desc` says.
        if let Some(view) = unsafe { VideoFrame::from_video_data(frame, &desc) } {
            i.inner.raw_video(&view);
        }
    });
}

unsafe extern "C" fn raw_audio<O: RawOutput>(data: *mut c_void, frames: *mut sys::audio_data) {
    guard("output raw_audio", (), || {
        // SAFETY: `data` is the live instance from `create`.
        let Some(i) = (unsafe { instance::<Instance<O>>(data) }) else {
            return;
        };
        // SAFETY: `frames` is NULL or valid for the call.
        let Some(packet) = (unsafe { frames.as_ref() }) else {
            return;
        };
        let Some(info) = i.output.audio_info() else {
            return;
        };
        // SAFETY: the packet is laid out as the output's audio info says and
        // is valid for the call.
        let view = unsafe { AudioFrame::new(packet.data, packet.frames, packet.timestamp, info) };
        i.inner.raw_audio(&view);
    });
}

/// An output the plugin created and owns; stopped if active and released on
/// drop.
pub struct OutputHandle(NonNull<sys::obs_output_t>);

// SAFETY: the reference count is atomic and the libobs output functions used
// through this handle are thread-safe.
unsafe impl Send for OutputHandle {}
// SAFETY: as above.
unsafe impl Sync for OutputHandle {}

impl OutputHandle {
    /// Creates a private output of type `id`. `None` if the type is unknown.
    pub fn create(id: &CStr, name: &CStr) -> Option<Self> {
        // SAFETY: valid strings; NULL settings and hotkey data are allowed.
        // OBS returns a new reference or NULL.
        let raw = unsafe {
            sys::obs_output_create(
                id.as_ptr(),
                name.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        NonNull::new(raw).map(Self)
    }

    pub fn output(&self) -> OutputRef {
        OutputRef(self.0.as_ptr())
    }

    pub fn start(&self) -> bool {
        self.output().start()
    }

    pub fn stop(&self) {
        self.output().stop();
    }

    pub fn active(&self) -> bool {
        self.output().active()
    }
}

impl Drop for OutputHandle {
    fn drop(&mut self) {
        if self.active() {
            self.stop();
        }
        // SAFETY: `self` owns exactly one reference.
        unsafe { sys::obs_output_release(self.0.as_ptr()) };
    }
}

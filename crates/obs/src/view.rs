//! Video outputs other than an output's own: `obs_view` mixes that render one
//! source (so sync sources can be sent, docs/DESIGN.md §6), extra canvases, and raw
//! frame taps on either.

use std::ffi::{CStr, c_void};
use std::ptr::NonNull;
use std::sync::{Mutex, PoisonError};

use obs_sys as sys;

use crate::frame::{ColorParams, VideoDesc, VideoFormat, VideoFrame};
use crate::{SourceRef, cstring, guard};

/// A `video_t`: OBS's main video, a canvas's or a view's mix. Valid while its
/// owner (OBS, a [`CanvasHandle`] or an added [`View`]) is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct VideoRef(NonNull<sys::video_t>);

// SAFETY: video-io functions lock internally.
unsafe impl Send for VideoRef {}
// SAFETY: as above.
unsafe impl Sync for VideoRef {}

impl VideoRef {
    /// OBS's main video.
    pub fn main() -> Option<Self> {
        // SAFETY: no preconditions; NULL before video is reset.
        NonNull::new(unsafe { sys::obs_get_video() }).map(Self)
    }

    pub(crate) fn as_ptr(self) -> *mut sys::video_t {
        self.0.as_ptr()
    }

    /// Size, format and colour of the frames this video produces.
    pub fn info(self) -> Option<crate::VideoOutputInfo> {
        // SAFETY: the video is valid (type docs); the info lives as long.
        let info = unsafe { sys::video_output_get_info(self.as_ptr()).as_ref() }?;
        let format = VideoFormat::from_raw(info.format)?;
        Some(crate::VideoOutputInfo {
            format,
            width: info.width,
            height: info.height,
            fps_num: info.fps_num,
            fps_den: info.fps_den,
            color: ColorParams::for_format(info.colorspace, info.range, format)?,
        })
    }

    /// The transfer function frames of this video are in.
    pub fn trc(self) -> crate::Trc {
        // SAFETY: as above.
        let Some(info) = (unsafe { sys::video_output_get_info(self.as_ptr()).as_ref() }) else {
            return crate::Trc::Default;
        };
        match info.colorspace {
            sys::VIDEO_CS_2100_PQ => crate::Trc::Pq,
            sys::VIDEO_CS_2100_HLG => crate::Trc::Hlg,
            _ => crate::Trc::Default,
        }
    }
}

/// An `obs_view` showing one source on channel 0. [`View::add`] renders it
/// as its own mix at the source's size; nothing renders until then.
pub struct View {
    raw: NonNull<sys::obs_view_t>,
    video: Mutex<Option<VideoRef>>,
}

// SAFETY: obs_view functions lock internally.
unsafe impl Send for View {}
// SAFETY: as above.
unsafe impl Sync for View {}

impl View {
    pub fn new() -> Option<Self> {
        // SAFETY: no preconditions.
        let raw = NonNull::new(unsafe { sys::obs_view_create() })?;
        Some(View {
            raw,
            video: Mutex::new(None),
        })
    }

    /// Shows `source` (the view holds a reference), or nothing. Clear it
    /// before the source is removed, or the source is never destroyed.
    pub fn set_source(&self, source: Option<SourceRef>) {
        let source = source.map_or(std::ptr::null_mut(), SourceRef::as_ptr);
        // SAFETY: the view is valid; the source is NULL or valid.
        unsafe { sys::obs_view_set_source(self.raw.as_ptr(), 0, source) };
    }

    /// Starts rendering at `width × height` with OBS's other video settings,
    /// in `format` if given, replacing an earlier mix. `None` if OBS has no
    /// video or the size is 0. The mix is cleared to transparent black, so
    /// [`VideoFormat::Bgra`] keeps the source's alpha (premultiplied).
    pub fn add(&self, width: u32, height: u32, format: Option<VideoFormat>) -> Option<VideoRef> {
        self.remove();
        if width == 0 || height == 0 {
            return None;
        }
        let mut ovi = sys::obs_video_info::default();
        // SAFETY: valid out-pointer.
        if !unsafe { sys::obs_get_video_info(&mut ovi) } {
            return None;
        }
        (ovi.base_width, ovi.base_height) = (width, height);
        (ovi.output_width, ovi.output_height) = (width, height);
        if let Some(format) = format {
            ovi.output_format = format.to_raw();
            // OBS copies an RGB mix out as rendered, 0..255; the range
            // setting only steers its YUV conversion. Left at OBS's default
            // (partial), receivers would stretch 16..235 to 0..255.
            if !format.is_yuv() {
                ovi.range = sys::VIDEO_RANGE_FULL;
            }
        }
        // SAFETY: valid view and info; OBS copies the info.
        let video = NonNull::new(unsafe { sys::obs_view_add2(self.raw.as_ptr(), &mut ovi) })
            .map(VideoRef)?;
        *self.lock() = Some(video);
        Some(video)
    }

    /// Stops rendering. Disconnect taps and encoders from the video first:
    /// OBS frees the mix on its next frame.
    pub fn remove(&self) {
        if self.lock().take().is_some() {
            // SAFETY: the view is valid.
            unsafe { sys::obs_view_remove(self.raw.as_ptr()) };
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<VideoRef>> {
        self.video.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.remove();
        self.set_source(None);
        // SAFETY: the view is valid and no mix uses it any more.
        unsafe { sys::obs_view_destroy(self.raw.as_ptr()) };
    }
}

/// A canvas other than the main one, e.g. a vertical canvas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanvasInfo {
    pub uuid: String,
    pub name: String,
}

/// Canvases with their own video, main canvas excluded.
pub fn extra_canvases() -> Vec<CanvasInfo> {
    unsafe extern "C" fn collect(param: *mut c_void, canvas: *mut sys::obs_canvas_t) -> bool {
        guard("enum canvases", true, || {
            // SAFETY: `param` is the Vec below, alive for the enumeration.
            let found = unsafe { &mut *param.cast::<Vec<CanvasInfo>>() };
            // SAFETY: OBS passes a live canvas for the callback.
            unsafe {
                if sys::obs_canvas_removed(canvas) || !sys::obs_canvas_has_video(canvas) {
                    return true;
                }
                let main = sys::obs_get_main_canvas();
                let is_main = main == canvas;
                sys::obs_canvas_release(main);
                if is_main {
                    return true;
                }
                found.push(CanvasInfo {
                    uuid: text(sys::obs_canvas_get_uuid(canvas)),
                    name: text(sys::obs_canvas_get_name(canvas)),
                });
            }
            true
        })
    }
    let mut found: Vec<CanvasInfo> = Vec::new();
    // SAFETY: the callback only uses `found` during the call.
    unsafe { sys::obs_enum_canvases(Some(collect), (&raw mut found).cast()) };
    found
}

/// # Safety
/// `p` is NULL or a NUL-terminated string.
unsafe fn text(p: *const std::ffi::c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: per the contract.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// A reference to a canvas; keeps the canvas alive. A video reset replaces
/// the canvas's video (OBS refuses one while any output is active), so read
/// [`video`](Self::video) again before each output start.
pub struct CanvasHandle(NonNull<sys::obs_canvas_t>);

// SAFETY: canvas reference counting is atomic and its getters lock.
unsafe impl Send for CanvasHandle {}
// SAFETY: as above.
unsafe impl Sync for CanvasHandle {}

impl CanvasHandle {
    pub fn by_uuid(uuid: &str) -> Option<Self> {
        let uuid = cstring(uuid);
        // SAFETY: valid string; returns a new reference or NULL.
        NonNull::new(unsafe { sys::obs_get_canvas_by_uuid(uuid.as_ptr()) }).map(Self)
    }

    pub fn video(&self) -> Option<VideoRef> {
        // SAFETY: the canvas is valid.
        NonNull::new(unsafe { sys::obs_canvas_get_video(self.0.as_ptr()) }).map(VideoRef)
    }

    pub fn name(&self) -> String {
        // SAFETY: the canvas is valid; the name is NULL or a string it owns.
        unsafe { text(sys::obs_canvas_get_name(self.0.as_ptr())) }
    }
}

impl Drop for CanvasHandle {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        unsafe { sys::obs_canvas_release(self.0.as_ptr()) };
    }
}

type VideoCallback = Box<dyn Fn(&VideoFrame<'_>) + Send + Sync>;

/// Raw frames of a [`VideoRef`] while alive, optionally converted to a
/// format. Callbacks run on that video's output thread and must not block.
pub struct RawVideoTap {
    video: VideoRef,
    state: Box<(VideoCallback, VideoDesc)>,
}

impl RawVideoTap {
    /// `None` if the video's format is unknown or OBS refuses the connection.
    pub fn new(
        video: VideoRef,
        format: Option<VideoFormat>,
        callback: impl Fn(&VideoFrame<'_>) + Send + Sync + 'static,
    ) -> Option<Self> {
        // SAFETY: the video is valid; its info lives as long.
        let info = unsafe { sys::video_output_get_info(video.as_ptr()).as_ref() }?;
        let format = format.unwrap_or(VideoFormat::from_raw(info.format)?);
        let desc = VideoDesc {
            format,
            width: info.width,
            height: info.height,
            color: ColorParams::for_format(info.colorspace, info.range, format)?,
        };
        let conversion = sys::video_scale_info {
            format: format.to_raw(),
            width: info.width,
            height: info.height,
            range: info.range,
            colorspace: info.colorspace,
        };
        let state: Box<(VideoCallback, VideoDesc)> = Box::new((Box::new(callback), desc));
        let param = (&*state as *const (VideoCallback, VideoDesc))
            .cast_mut()
            .cast();
        // SAFETY: the param points into the box, which outlives the
        // connection (`Drop` disconnects); OBS copies `conversion`.
        let connected = unsafe {
            sys::video_output_connect(video.as_ptr(), &conversion, Some(raw_video), param)
        };
        connected.then_some(RawVideoTap { video, state })
    }

    fn param(&self) -> *mut c_void {
        (&*self.state as *const (VideoCallback, VideoDesc))
            .cast_mut()
            .cast()
    }
}

impl Drop for RawVideoTap {
    fn drop(&mut self) {
        // SAFETY: disconnects the callback added in `new`; video-io holds its
        // input lock while calling back, so none runs once this returns.
        unsafe { sys::video_output_disconnect(self.video.as_ptr(), Some(raw_video), self.param()) };
    }
}

unsafe extern "C" fn raw_video(param: *mut c_void, frame: *mut sys::video_data) {
    guard("raw video", (), || {
        // SAFETY: `param` is the live box from `RawVideoTap::new`.
        let Some((callback, desc)) =
            (unsafe { param.cast::<(VideoCallback, VideoDesc)>().as_ref() })
        else {
            return;
        };
        // SAFETY: `frame` is NULL or valid for the call, laid out as `desc`.
        if let Some(view) = unsafe { VideoFrame::from_video_data(frame, desc) } {
            callback(&view);
        }
    });
}

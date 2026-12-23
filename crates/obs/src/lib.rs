//! Safe layer over libobs.
//!
//! Rules this crate owns (docs/DESIGN.md §9):
//! - Panics never unwind into OBS: every trampoline runs inside [`guard`].
//! - An OBS callback context is a `Box<T>` created in `create` and dropped in
//!   `destroy`; callbacks only ever see `&T`, so `T` does its own locking.
//! - Registered types carry their display name as OBS `type_data` and filter
//!   kinds as const generics, so there is no global state beyond the module
//!   pointer OBS hands us.

mod data;
mod delay;
mod encoder;
mod filter;
mod frame;
pub mod frontend;
mod guard;
mod log;
mod module;
mod newer;
mod output;
mod properties;
mod readback;
mod scene;
mod signal;
mod source;
mod sources;
mod view;

use std::ffi::{CStr, CString, c_char};

pub use data::{Data, DataRef};
pub use delay::RenderDelay;
pub use encoder::{
    EncodedOutput, EncoderHandle, EncoderType, Packet, RawAudioTap, main_video_trc,
    register_encoded_output, video_encoder_types,
};
pub use filter::{Filter, FilterKind, ViewFilter, register_filter, register_view_filter};
pub use frame::{
    AudioFormat, AudioFrame, AudioInfo, ColorParams, VideoFormat, VideoFrame, VideoOutputInfo,
};
pub use guard::guard;
pub use log::{Level, log};
pub use module::{__module_pointer, module_config_path, runtime_version, set_module_pointer};
pub use output::{OutputHandle, OutputRef, RawOutput, register_output};
pub use properties::{
    InfoKind, InfoTable, Properties, PropertiesView, Property, PropertyView, TextKind, rich_text,
};
pub use readback::{
    MainReadback, READBACK_STALLED, ReadbackFormat, ReadbackPlane, ReadbackSink,
    release_readback_cache,
};
pub use scene::{Placement, Scene, free_source_name};
pub use signal::{GlobalSignal, SignalData, SourceSignal};
pub use source::{
    InputSource, Monitoring, SettingsSource, SourceHandle, SourceRef, Trc, VideoOut,
    register_input, register_settings_source,
};
pub use sources::{SourceInfo, input_sources, queue_ui_task};
pub use view::{CanvasHandle, CanvasInfo, RawVideoTap, TapOutput, VideoRef, View, extra_canvases};

#[doc(hidden)]
pub use obs_sys as sys;

/// Runtime OBS version as `(major, minor, patch)`.
pub fn version_parts(v: u32) -> (u32, u32, u32) {
    (v >> 24, (v >> 16) & 0xff, v & 0xffff)
}

/// OBS's monotonic clock in nanoseconds (`os_gettime_ns`), the domain of every
/// OBS frame and audio timestamp.
pub fn os_gettime_ns() -> u64 {
    // SAFETY: no preconditions.
    unsafe { sys::os_gettime_ns() }
}

/// OBS's render ticks on [`os_gettime_ns`]'s clock: when the latest one was
/// due (`obs_get_video_frame_time`) and the time between them
/// (`obs_get_frame_interval_ns`). Ticks fall on that grid; a tick OBS is too
/// slow for is skipped, not moved. `None` while OBS has no video.
pub fn render_ticks() -> Option<(u64, u64)> {
    // SAFETY: no preconditions; reads a field of OBS's video core.
    let last = unsafe { sys::obs_get_video_frame_time() };
    let interval = frame_interval_ns();
    (last != 0 && interval != 0).then_some((last, interval))
}

/// The main render interval, also available on video reset before the first tick.
pub fn frame_interval_ns() -> u64 {
    // SAFETY: libobs is running. Zero until video is configured.
    unsafe { sys::obs_get_frame_interval_ns() }
}

/// `s` as a C string for OBS, dropping interior NULs.
pub(crate) fn cstring(s: &str) -> CString {
    CString::new(s).unwrap_or_else(|e| {
        let mut bytes = e.into_vec();
        bytes.retain(|&b| b != 0);
        CString::new(bytes).expect("NULs removed")
    })
}

/// Copies a string OBS returned; "" for NULL.
pub(crate) fn string_from_ptr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: OBS returns NUL-terminated strings that outlive this call.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

//! OBS video encoders, encoded-video outputs and the raw audio mix tap.
//!
//! The hardware-codec program sender (docs/DESIGN.md §6) encodes OBS's main video
//! with an OBS encoder through an `OBS_OUTPUT_VIDEO | OBS_OUTPUT_ENCODED`
//! output, and takes audio from the mix directly, uncompressed.

use std::ffi::{CStr, c_char, c_void};
use std::ptr::NonNull;

use obs_sys as sys;

use crate::frame::{AudioFrame, AudioInfo};
use crate::output::OutputRef;
use crate::source::{get_name, instance};
use crate::{Data, cstring, guard};

/// A registered video encoder type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderType {
    pub id: String,
    /// `"h264"`, `"hevc"`, `"av1"`, ...
    pub codec: String,
    pub name: String,
}

/// Video encoder types that are neither deprecated nor internal.
pub fn video_encoder_types() -> Vec<EncoderType> {
    let mut types = Vec::new();
    for idx in 0.. {
        let mut id: *const c_char = std::ptr::null();
        // SAFETY: `id` is a valid out-pointer; OBS returns false past the end.
        if !unsafe { sys::obs_enum_encoder_types(idx, &mut id) } {
            break;
        }
        if id.is_null() {
            continue;
        }
        // SAFETY: `id` is a NUL-terminated string OBS keeps for its lifetime.
        let id_str = unsafe { CStr::from_ptr(id) };
        // SAFETY: `id` is a registered encoder id.
        let (kind, caps) =
            unsafe { (sys::obs_get_encoder_type(id), sys::obs_get_encoder_caps(id)) };
        let hidden = sys::OBS_ENCODER_CAP_DEPRECATED | sys::OBS_ENCODER_CAP_INTERNAL;
        if kind != sys::OBS_ENCODER_VIDEO || caps & hidden != 0 {
            continue;
        }
        // SAFETY: as above; both return NULL or static strings.
        let (codec, name) = unsafe {
            (
                sys::obs_get_encoder_codec(id),
                sys::obs_encoder_get_display_name(id),
            )
        };
        let text = |p: *const c_char| {
            // SAFETY: NULL or a NUL-terminated string OBS keeps.
            (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
        };
        types.push(EncoderType {
            id: id_str.to_string_lossy().into_owned(),
            codec: text(codec).unwrap_or_default(),
            name: text(name).unwrap_or_else(|| id_str.to_string_lossy().into_owned()),
        });
    }
    types
}

/// A video encoder the plugin created; released on drop. An output it is
/// attached to keeps its own reference.
pub struct EncoderHandle(NonNull<sys::obs_encoder_t>);

// SAFETY: the reference count is atomic and the encoder functions used here
// are thread-safe.
unsafe impl Send for EncoderHandle {}
// SAFETY: as above.
unsafe impl Sync for EncoderHandle {}

impl EncoderHandle {
    /// Whether OBS advertises live bitrate changes for this encoder type.
    pub fn supports_bitrate_update(id: &str) -> bool {
        let id = cstring(id);
        // SAFETY: NUL-terminated id. OBS returns zero for unknown types.
        unsafe { sys::obs_get_encoder_caps(id.as_ptr()) & sys::OBS_ENCODER_CAP_DYN_BITRATE != 0 }
    }

    /// Creates a private video encoder of type `id` encoding `video`.
    /// `None` if the type is unknown or fails to create.
    pub fn video(id: &str, name: &CStr, settings: &Data, video: crate::VideoRef) -> Option<Self> {
        let id = cstring(id);
        // SAFETY: valid strings and settings; OBS copies the settings and
        // returns a new reference or NULL.
        let raw = unsafe {
            sys::obs_video_encoder_create(
                id.as_ptr(),
                name.as_ptr(),
                settings.as_ptr(),
                std::ptr::null_mut(),
            )
        };
        let encoder = Self(NonNull::new(raw)?);
        // SAFETY: both are valid; the caller keeps the video alive while the
        // encoder runs.
        unsafe { sys::obs_encoder_set_video(raw, video.as_ptr()) };
        Some(encoder)
    }
}

impl Drop for EncoderHandle {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        unsafe { sys::obs_encoder_release(self.0.as_ptr()) };
    }
}

impl OutputRef {
    /// Request a bitrate change from the encoder attached to this active
    /// output. Call from its packet callback so the attachment stays live.
    pub fn update_video_bitrate(self, kbps: u32) {
        // SAFETY: the active output owns the encoder for the callback.
        let encoder = unsafe { sys::obs_output_get_video_encoder(self.as_ptr()) };
        if !encoder.is_null() {
            let settings = Data::new();
            settings.view().set_int(c"bitrate", i64::from(kbps));
            // SAFETY: OBS merges this settings object during the call.
            unsafe { sys::obs_encoder_update(encoder, settings.as_ptr()) };
        }
    }

    /// Attaches `encoder` as the output's video encoder (the output takes its
    /// own reference). Ignored by OBS while the output is active.
    pub fn set_video_encoder(self, encoder: &EncoderHandle) {
        // SAFETY: both are valid.
        unsafe { sys::obs_output_set_video_encoder(self.as_ptr(), encoder.0.as_ptr()) };
    }

    /// Initializes the attached encoders; false if one failed to start.
    pub fn initialize_encoders(self) -> bool {
        // SAFETY: the output is valid; the flags argument is unused since OBS 30.
        unsafe { sys::obs_output_initialize_encoders(self.as_ptr(), 0) }
    }

    /// The video encoder's codec header (parameter sets), if it has one.
    pub fn video_extra_data(self) -> Option<Vec<u8>> {
        // SAFETY: the output is valid; it returns its encoder or NULL.
        let encoder = unsafe { sys::obs_output_get_video_encoder(self.as_ptr()) };
        if encoder.is_null() {
            return None;
        }
        let mut data: *mut u8 = std::ptr::null_mut();
        let mut size = 0usize;
        // SAFETY: valid encoder and out-pointers; the data belongs to the
        // encoder and stays valid until it is destroyed; we copy it now.
        let ok = unsafe { sys::obs_encoder_get_extra_data(encoder, &mut data, &mut size) };
        if !ok || data.is_null() || size == 0 {
            return None;
        }
        // SAFETY: OBS returned `size` readable bytes at `data`.
        Some(unsafe { std::slice::from_raw_parts(data, size) }.to_vec())
    }

    /// The video encoder's codec name, e.g. `"hevc"`.
    pub fn video_codec(self) -> Option<String> {
        // SAFETY: the output is valid.
        let encoder = unsafe { sys::obs_output_get_video_encoder(self.as_ptr()) };
        if encoder.is_null() {
            return None;
        }
        // SAFETY: valid encoder; NULL or a static string.
        let codec = unsafe { sys::obs_encoder_get_codec(encoder) };
        // SAFETY: NUL-terminated when not NULL.
        (!codec.is_null()).then(|| {
            unsafe { CStr::from_ptr(codec) }
                .to_string_lossy()
                .into_owned()
        })
    }
}

/// One encoded video packet.
pub struct Packet<'a> {
    pub data: &'a [u8],
    pub keyframe: bool,
    /// Presentation time in the `os_gettime_ns` domain, the clock of the raw
    /// frame it was encoded from.
    pub timestamp_ns: u64,
}

impl Packet<'_> {
    /// # Safety
    /// `packet` must be a valid video packet for the returned lifetime.
    unsafe fn from_raw<'a>(packet: &'a sys::encoder_packet) -> Option<Packet<'a>> {
        if packet.data.is_null() || packet.timebase_den <= 0 {
            return None;
        }
        // libobs sets sys_dts_usec to the first frame's timestamp plus the
        // packet's DTS; add the PTS-DTS offset to get its presentation time.
        let offset_ns =
            (packet.pts - packet.dts) as i128 * 1_000_000_000 * i128::from(packet.timebase_num)
                / i128::from(packet.timebase_den);
        let timestamp = i128::from(packet.sys_dts_usec) * 1_000 + offset_ns;
        Some(Packet {
            // SAFETY: per the function contract.
            data: unsafe { std::slice::from_raw_parts(packet.data, packet.size) },
            keyframe: packet.keyframe,
            timestamp_ns: u64::try_from(timestamp).unwrap_or(0),
        })
    }
}

/// An encoded-video output type (`OBS_OUTPUT_VIDEO | OBS_OUTPUT_ENCODED`).
/// `encoded_packet` runs on OBS's encoder thread and must not block.
pub trait EncodedOutput: Send + Sync + Sized + 'static {
    const ID: &'static CStr;
    const NAME: &'static CStr;

    fn create(output: OutputRef) -> Self;

    /// Attach an encoder, then [`OutputRef::can_begin_data_capture`],
    /// [`OutputRef::initialize_encoders`] and
    /// [`OutputRef::begin_data_capture`]. Returns whether it started.
    fn start(&self) -> bool;

    fn stop(&self, ts: u64);

    fn encoded_packet(&self, packet: &Packet<'_>);
}

/// Registers `O` with OBS. Call from `obs_module_load`.
pub fn register_encoded_output<O: EncodedOutput>() {
    let info = sys::obs_output_info {
        id: O::ID.as_ptr(),
        flags: sys::OBS_OUTPUT_VIDEO | sys::OBS_OUTPUT_ENCODED,
        type_data: O::NAME.as_ptr().cast_mut().cast(),
        get_name: Some(get_name),
        create: Some(create::<O>),
        destroy: Some(destroy::<O>),
        start: Some(start::<O>),
        stop: Some(stop::<O>),
        encoded_packet: Some(encoded_packet::<O>),
        ..Default::default()
    };
    // SAFETY: `info` is fully initialised and OBS copies it; every string it
    // points to is 'static.
    unsafe { sys::obs_register_output_s(&info, size_of::<sys::obs_output_info>()) };
}

unsafe extern "C" fn create<O: EncodedOutput>(
    _settings: *mut sys::obs_data_t,
    output: *mut sys::obs_output_t,
) -> *mut c_void {
    guard("encoded output create", std::ptr::null_mut(), || {
        Box::into_raw(Box::new(O::create(OutputRef::from_raw(output)))).cast()
    })
}

unsafe extern "C" fn destroy<O: EncodedOutput>(data: *mut c_void) {
    guard("encoded output destroy", (), || {
        if !data.is_null() {
            // SAFETY: `data` came from `Box::into_raw` in `create` and OBS
            // calls destroy exactly once.
            drop(unsafe { Box::from_raw(data.cast::<O>()) });
        }
    });
}

unsafe extern "C" fn start<O: EncodedOutput>(data: *mut c_void) -> bool {
    guard("encoded output start", false, || {
        // SAFETY: `data` is the live instance from `create`.
        unsafe { instance::<O>(data) }.is_some_and(|o| o.start())
    })
}

unsafe extern "C" fn stop<O: EncodedOutput>(data: *mut c_void, ts: u64) {
    guard("encoded output stop", (), || {
        // SAFETY: `data` is the live instance from `create`.
        if let Some(o) = unsafe { instance::<O>(data) } {
            o.stop(ts);
        }
    });
}

unsafe extern "C" fn encoded_packet<O: EncodedOutput>(
    data: *mut c_void,
    packet: *mut sys::encoder_packet,
) {
    guard("encoded output packet", (), || {
        // SAFETY: `data` is the live instance; `packet` is NULL or valid for
        // the call.
        let (Some(o), Some(packet)) = (unsafe { instance::<O>(data) }, unsafe { packet.as_ref() })
        else {
            return;
        };
        if packet.type_ != sys::OBS_ENCODER_VIDEO {
            return;
        }
        // SAFETY: a valid video packet for the call.
        if let Some(view) = unsafe { Packet::from_raw(packet) } {
            o.encoded_packet(&view);
        }
    });
}

type AudioCallback = Box<dyn Fn(&AudioFrame<'_>) + Send + Sync>;

/// Receives one mix's audio (OBS's native planar f32) while alive.
pub struct RawAudioTap {
    mix: usize,
    // Boxed twice so the pointer OBS holds stays stable.
    callback: Box<(AudioCallback, AudioInfo)>,
}

impl RawAudioTap {
    /// Taps mix `mix` (0..6, track 1 is 0). `None` if OBS has no audio or
    /// the mix is out of range.
    pub fn new(
        mix: usize,
        callback: impl Fn(&AudioFrame<'_>) + Send + Sync + 'static,
    ) -> Option<Self> {
        if mix >= sys::MAX_AUDIO_MIXES as usize {
            return None;
        }
        let info = AudioInfo::global()?;
        let tap = RawAudioTap {
            mix,
            callback: Box::new((Box::new(callback), info)),
        };
        // SAFETY: the param points into a box that outlives the callback,
        // which `Drop` removes; NULL conversion means OBS's own format.
        unsafe {
            sys::obs_add_raw_audio_callback(mix, std::ptr::null(), Some(raw_audio), tap.param())
        };
        Some(tap)
    }

    fn param(&self) -> *mut c_void {
        (&*self.callback as *const (AudioCallback, AudioInfo))
            .cast_mut()
            .cast()
    }
}

impl Drop for RawAudioTap {
    fn drop(&mut self) {
        // SAFETY: removes the callback added in `new`; OBS holds the audio
        // lock while removing, so no call is running once this returns.
        unsafe { sys::obs_remove_raw_audio_callback(self.mix, Some(raw_audio), self.param()) };
    }
}

unsafe extern "C" fn raw_audio(param: *mut c_void, _mix: usize, data: *mut sys::audio_data) {
    guard("raw audio", (), || {
        // SAFETY: `param` is the live box from `RawAudioTap::new`; `data` is
        // NULL or valid for the call.
        let (Some((callback, info)), Some(packet)) = (
            unsafe { param.cast::<(AudioCallback, AudioInfo)>().as_ref() },
            unsafe { data.as_ref() },
        ) else {
            return;
        };
        // SAFETY: the packet is in OBS's mix format, which `info` describes.
        let view = unsafe { AudioFrame::new(packet.data, packet.frames, packet.timestamp, *info) };
        callback(&view);
    });
}

/// The transfer function of OBS's main video: PQ or HLG for an HDR colour
/// space, else the default.
pub fn main_video_trc() -> crate::Trc {
    let mut info = sys::obs_video_info::default();
    // SAFETY: `info` is a valid out-pointer for the call.
    if !unsafe { sys::obs_get_video_info(&mut info) } {
        return crate::Trc::Default;
    }
    match info.colorspace {
        sys::VIDEO_CS_2100_PQ => crate::Trc::Pq,
        sys::VIDEO_CS_2100_HLG => crate::Trc::Hlg,
        _ => crate::Trc::Default,
    }
}

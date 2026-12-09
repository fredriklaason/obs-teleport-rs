//! Typed views of OBS video and audio data, and the OBS enums they carry.
//!
//! Views borrow OBS memory for one callback. Plane layout (rows per plane,
//! bytes per row) belongs to `media::format`, so video planes are exposed as
//! pointers plus linesizes and sliced by the caller.

use std::marker::PhantomData;

use obs_sys as sys;

const PLANES: usize = sys::MAX_AV_PLANES as usize;

macro_rules! video_formats {
    ($($variant:ident = $raw:ident, yuv: $yuv:literal;)*) => {
        /// `enum video_format` (`media-io/video-io.h`), without `NONE`.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum VideoFormat {
            $($variant,)*
        }

        impl VideoFormat {
            /// `None` for `VIDEO_FORMAT_NONE` and formats newer than OBS 32.0.
            pub fn from_raw(raw: sys::video_format) -> Option<Self> {
                match raw {
                    $(sys::$raw => Some(Self::$variant),)*
                    _ => None,
                }
            }

            pub fn to_raw(self) -> sys::video_format {
                match self {
                    $(Self::$variant => sys::$raw,)*
                }
            }

            /// `format_is_yuv` from `video-io.h`.
            pub fn is_yuv(self) -> bool {
                match self {
                    $(Self::$variant => $yuv,)*
                }
            }
        }
    };
}

video_formats! {
    I420 = VIDEO_FORMAT_I420, yuv: true;
    Nv12 = VIDEO_FORMAT_NV12, yuv: true;
    Yvyu = VIDEO_FORMAT_YVYU, yuv: true;
    Yuy2 = VIDEO_FORMAT_YUY2, yuv: true;
    Uyvy = VIDEO_FORMAT_UYVY, yuv: true;
    Rgba = VIDEO_FORMAT_RGBA, yuv: false;
    Bgra = VIDEO_FORMAT_BGRA, yuv: false;
    Bgrx = VIDEO_FORMAT_BGRX, yuv: false;
    Y800 = VIDEO_FORMAT_Y800, yuv: false;
    I444 = VIDEO_FORMAT_I444, yuv: true;
    Bgr3 = VIDEO_FORMAT_BGR3, yuv: false;
    I422 = VIDEO_FORMAT_I422, yuv: true;
    I40a = VIDEO_FORMAT_I40A, yuv: true;
    I42a = VIDEO_FORMAT_I42A, yuv: true;
    Yuva = VIDEO_FORMAT_YUVA, yuv: true;
    Ayuv = VIDEO_FORMAT_AYUV, yuv: true;
    I010 = VIDEO_FORMAT_I010, yuv: true;
    P010 = VIDEO_FORMAT_P010, yuv: true;
    I210 = VIDEO_FORMAT_I210, yuv: true;
    I412 = VIDEO_FORMAT_I412, yuv: true;
    Ya2l = VIDEO_FORMAT_YA2L, yuv: true;
    P216 = VIDEO_FORMAT_P216, yuv: true;
    P416 = VIDEO_FORMAT_P416, yuv: true;
    V210 = VIDEO_FORMAT_V210, yuv: true;
    R10l = VIDEO_FORMAT_R10L, yuv: false;
}

/// Colour conversion parameters OBS attaches to a YUV frame: the YUV → RGB
/// matrix and the per-channel input range.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorParams {
    pub matrix: [f32; 16],
    pub range_min: [f32; 3],
    pub range_max: [f32; 3],
    pub full_range: bool,
}

impl ColorParams {
    /// Parameters for `format` in an OBS colour space and range, as libobs
    /// computes them (`video_format_get_parameters_for_format`).
    pub(crate) fn for_format(
        colorspace: sys::video_colorspace,
        range: sys::video_range_type,
        format: VideoFormat,
    ) -> Option<Self> {
        let mut params = ColorParams {
            matrix: [0.0; 16],
            range_min: [0.0; 3],
            range_max: [0.0; 3],
            full_range: resolve_full_range(format, range),
        };
        // SAFETY: the out-pointers address arrays of the sizes the function
        // writes (16, 3, 3 floats).
        let ok = unsafe {
            sys::video_format_get_parameters_for_format(
                colorspace,
                range,
                format.to_raw(),
                params.matrix.as_mut_ptr(),
                params.range_min.as_mut_ptr(),
                params.range_max.as_mut_ptr(),
            )
        };
        ok.then_some(params)
    }
}

/// `resolve_video_range` from `video-io.h`: the default range is partial for
/// YUV and full for RGB.
fn resolve_full_range(format: VideoFormat, range: sys::video_range_type) -> bool {
    match range {
        sys::VIDEO_RANGE_FULL => true,
        sys::VIDEO_RANGE_PARTIAL => false,
        _ => !format.is_yuv(),
    }
}

/// A read-only view of one video frame, valid for one OBS callback.
pub struct VideoFrame<'a> {
    data: [*const u8; PLANES],
    linesize: [u32; PLANES],
    format: VideoFormat,
    width: u32,
    height: u32,
    timestamp: u64,
    color: ColorParams,
    _borrow: PhantomData<&'a [u8]>,
}

impl<'a> VideoFrame<'a> {
    /// # Safety
    /// `frame` must be valid for `'a`.
    pub(crate) unsafe fn from_source_frame(frame: *const sys::obs_source_frame) -> Option<Self> {
        // SAFETY: valid per the caller.
        let frame = unsafe { frame.as_ref()? };
        let format = VideoFormat::from_raw(frame.format)?;
        Some(Self {
            data: frame.data.map(|p| p.cast_const()),
            linesize: frame.linesize,
            format,
            width: frame.width,
            height: frame.height,
            timestamp: frame.timestamp,
            color: ColorParams {
                matrix: frame.color_matrix,
                range_min: frame.color_range_min,
                range_max: frame.color_range_max,
                full_range: frame.full_range,
            },
            _borrow: PhantomData,
        })
    }

    /// # Safety
    /// `frame` must be valid for `'a` and laid out as `desc` says.
    pub(crate) unsafe fn from_video_data(
        frame: *const sys::video_data,
        desc: &VideoDesc,
    ) -> Option<Self> {
        // SAFETY: valid per the caller.
        let frame = unsafe { frame.as_ref()? };
        Some(Self {
            data: frame.data.map(|p| p.cast_const()),
            linesize: frame.linesize,
            format: desc.format,
            width: desc.width,
            height: desc.height,
            timestamp: frame.timestamp,
            color: desc.color,
            _borrow: PhantomData,
        })
    }

    pub fn format(&self) -> VideoFormat {
        self.format
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// OBS timestamp in nanoseconds (the `os_gettime_ns` domain).
    pub fn timestamp(&self) -> u64 {
        self.timestamp
    }

    pub fn color(&self) -> &ColorParams {
        &self.color
    }

    /// Bytes per row of each plane; unused planes are 0.
    pub fn linesizes(&self) -> &[u32; PLANES] {
        &self.linesize
    }

    /// Start of `plane`, or NULL if the format has no such plane.
    pub fn plane_ptr(&self, plane: usize) -> *const u8 {
        self.data.get(plane).copied().unwrap_or(std::ptr::null())
    }

    /// The first `len` bytes of `plane`; `None` if the plane is absent.
    ///
    /// # Safety
    /// `len` must not exceed what OBS allocated for that plane: at most
    /// `(rows - 1) * linesize + row_bytes`, with rows and row bytes from the
    /// format's layout (`media::format`).
    pub unsafe fn plane(&self, plane: usize, len: usize) -> Option<&'a [u8]> {
        let ptr = self.plane_ptr(plane);
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` points into the frame, which outlives `'a`, and the
        // caller guarantees `len` bytes are readable.
        Some(unsafe { std::slice::from_raw_parts(ptr, len) })
    }
}

/// Frame layout of a raw output's video, which `video_data` does not carry.
pub(crate) struct VideoDesc {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub color: ColorParams,
}

/// Video an output receives, from `obs_output_video` and any conversion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoOutputInfo {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub color: ColorParams,
}

/// `enum audio_format` (`media-io/audio-io.h`), without `UNKNOWN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioFormat {
    U8,
    S16,
    S32,
    F32,
    U8Planar,
    S16Planar,
    S32Planar,
    F32Planar,
}

impl AudioFormat {
    pub(crate) fn from_raw(raw: sys::audio_format) -> Option<Self> {
        Some(match raw {
            sys::AUDIO_FORMAT_U8BIT => Self::U8,
            sys::AUDIO_FORMAT_16BIT => Self::S16,
            sys::AUDIO_FORMAT_32BIT => Self::S32,
            sys::AUDIO_FORMAT_FLOAT => Self::F32,
            sys::AUDIO_FORMAT_U8BIT_PLANAR => Self::U8Planar,
            sys::AUDIO_FORMAT_16BIT_PLANAR => Self::S16Planar,
            sys::AUDIO_FORMAT_32BIT_PLANAR => Self::S32Planar,
            sys::AUDIO_FORMAT_FLOAT_PLANAR => Self::F32Planar,
            _ => return None,
        })
    }
}

/// Channel count ↔ `enum speaker_layout`. OBS has no 7-channel layout.
pub(crate) fn speakers_from_channels(channels: usize) -> Option<sys::speaker_layout> {
    Some(match channels {
        1 => sys::SPEAKERS_MONO,
        2 => sys::SPEAKERS_STEREO,
        3 => sys::SPEAKERS_2POINT1,
        4 => sys::SPEAKERS_4POINT0,
        5 => sys::SPEAKERS_4POINT1,
        6 => sys::SPEAKERS_5POINT1,
        8 => sys::SPEAKERS_7POINT1,
        _ => return None,
    })
}

/// `get_audio_channels` from `audio-io.h`.
pub(crate) fn channels_from_speakers(speakers: sys::speaker_layout) -> Option<u32> {
    Some(match speakers {
        sys::SPEAKERS_MONO => 1,
        sys::SPEAKERS_STEREO => 2,
        sys::SPEAKERS_2POINT1 => 3,
        sys::SPEAKERS_4POINT0 => 4,
        sys::SPEAKERS_4POINT1 => 5,
        sys::SPEAKERS_5POINT1 => 6,
        sys::SPEAKERS_7POINT1 => 8,
        _ => return None,
    })
}

/// Sample rate, channel count and sample format of an audio stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioInfo {
    pub sample_rate: u32,
    pub channels: u32,
    pub format: AudioFormat,
}

impl AudioInfo {
    /// OBS's mixer audio, which audio filters see: always planar f32.
    pub(crate) fn global() -> Option<Self> {
        let mut info = sys::obs_audio_info::default();
        // SAFETY: `info` is a valid out-pointer for the call.
        if !unsafe { sys::obs_get_audio_info(&mut info) } {
            return None;
        }
        Some(Self {
            sample_rate: info.samples_per_sec,
            channels: channels_from_speakers(info.speakers)?,
            format: AudioFormat::F32Planar,
        })
    }

    /// # Safety
    /// `audio` must be NULL or a valid `audio_t`.
    pub(crate) unsafe fn of_output(audio: *const sys::audio_t) -> Option<Self> {
        if audio.is_null() {
            return None;
        }
        // SAFETY: `audio` is valid per the caller; the info lives as long as it.
        let info = unsafe { sys::audio_output_get_info(audio).as_ref()? };
        Some(Self {
            sample_rate: info.samples_per_sec,
            channels: channels_from_speakers(info.speakers)?,
            format: AudioFormat::from_raw(info.format)?,
        })
    }
}

/// A read-only view of one audio packet, valid for one OBS callback.
pub struct AudioFrame<'a> {
    data: [*const u8; PLANES],
    frames: u32,
    timestamp: u64,
    info: AudioInfo,
    _borrow: PhantomData<&'a [u8]>,
}

impl AudioFrame<'_> {
    /// # Safety
    /// `data` must hold the plane pointers of a packet of `frames` frames in
    /// `info`'s layout, valid for the returned lifetime.
    pub(crate) unsafe fn new(
        data: [*mut u8; PLANES],
        frames: u32,
        timestamp: u64,
        info: AudioInfo,
    ) -> Self {
        Self {
            data: data.map(|p| p.cast_const()),
            frames,
            timestamp,
            info,
            _borrow: PhantomData,
        }
    }

    /// Samples per channel.
    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// OBS timestamp in nanoseconds (the `os_gettime_ns` domain).
    pub fn timestamp(&self) -> u64 {
        self.timestamp
    }

    pub fn info(&self) -> &AudioInfo {
        &self.info
    }

    /// Samples of one channel when the format is planar f32; `None` for other
    /// formats, channels past `info().channels`, or an absent plane.
    pub fn channel(&self, channel: usize) -> Option<&[f32]> {
        if self.info.format != AudioFormat::F32Planar || channel >= self.info.channels as usize {
            return None;
        }
        let ptr = self.data.get(channel)?.cast::<f32>();
        if ptr.is_null() || !ptr.is_aligned() {
            return None;
        }
        // SAFETY: in planar f32 every channel's plane holds `frames` f32
        // samples (`get_audio_size`), valid for the callback per `new`.
        Some(unsafe { std::slice::from_raw_parts(ptr, self.frames as usize) })
    }
}

//! H.264 and HEVC decoding through the FFmpeg OBS ships (docs/DESIGN.md §6):
//! hardware first (VideoToolbox, D3D11VA, VA-API), software when the hardware
//! cannot open or fails before its first frame. Output is NV12 or P010 from
//! hardware, I420/I010 (or I422/I444) from software, with real strides.

use std::fmt;
use std::os::raw::c_int;
use std::ptr;

use crate::ffmpeg::types::*;
use crate::ffmpeg::{self, EAGAIN, EOF, Ffmpeg};
use crate::format::{self, PixelFormat};
use crate::frame::{FrameRef, Plane};
use crate::jpeg::MAX_DECODE_PIXELS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// No usable FFmpeg in this process.
    Unavailable(String),
    /// The decoder could not be created.
    Open(String),
    /// The data could not be decoded; wait for the next keyframe.
    Corrupt(String),
    /// The decoder produced a pixel format OBS cannot take from here.
    UnsupportedFormat(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Unavailable(why) => write!(f, "hardware codecs unavailable: {why}"),
            DecodeError::Open(why) => write!(f, "cannot open decoder: {why}"),
            DecodeError::Corrupt(why) => write!(f, "decode failed: {why}"),
            DecodeError::UnsupportedFormat(name) => write!(f, "unsupported pixel format {name}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Whether this process can decode H.264 and HEVC; the reason if not.
pub fn decoding_available() -> Result<(), String> {
    ffmpeg::get().map(|_| ()).map_err(str::to_owned)
}

/// The platform's hardware device and the pixel format its frames carry.
fn hardware_device() -> Option<(AVHWDeviceType, AVPixelFormat)> {
    if cfg!(target_os = "macos") {
        Some((AV_HWDEVICE_TYPE_VIDEOTOOLBOX, AV_PIX_FMT_VIDEOTOOLBOX))
    } else if cfg!(windows) {
        Some((AV_HWDEVICE_TYPE_D3D11VA, AV_PIX_FMT_D3D11))
    } else if cfg!(target_os = "linux") {
        Some((AV_HWDEVICE_TYPE_VAAPI, AV_PIX_FMT_VAAPI))
    } else {
        None
    }
}

fn pixel_format(format: c_int) -> Option<PixelFormat> {
    Some(match format {
        AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => PixelFormat::I420,
        AV_PIX_FMT_YUV422P | AV_PIX_FMT_YUVJ422P => PixelFormat::I422,
        AV_PIX_FMT_YUV444P | AV_PIX_FMT_YUVJ444P => PixelFormat::I444,
        AV_PIX_FMT_NV12 => PixelFormat::Nv12,
        AV_PIX_FMT_P010LE => PixelFormat::P010,
        AV_PIX_FMT_YUV420P10LE => PixelFormat::I010,
        _ => return None,
    })
}

/// Picks the hardware format when the decoder offers it (the wanted format
/// is in `opaque`), else the decoder's preferred software format.
unsafe extern "C" fn get_format(
    ctx: *mut AVCodecContext,
    formats: *const AVPixelFormat,
) -> AVPixelFormat {
    // SAFETY: FFmpeg passes its context and a list ended by AV_PIX_FMT_NONE.
    unsafe {
        let wanted = (*ctx).opaque as usize as AVPixelFormat;
        let mut software = AV_PIX_FMT_NONE;
        let mut p = formats;
        while *p != AV_PIX_FMT_NONE {
            if *p == wanted {
                return wanted;
            }
            if software == AV_PIX_FMT_NONE && pixel_format(*p).is_some() {
                software = *p;
            }
            p = p.add(1);
        }
        if software == AV_PIX_FMT_NONE {
            *formats
        } else {
            software
        }
    }
}

/// One stream's decoder. Not shareable between threads; movable to one.
pub struct VideoDecoder {
    ff: &'static Ffmpeg,
    codec: VideoCodec,
    extradata: Vec<u8>,
    ctx: *mut AVCodecContext,
    packet: *mut AVPacket,
    frame: *mut AVFrame,
    transferred: *mut AVFrame,
    /// The hardware pixel format in use, if any.
    hardware: Option<AVPixelFormat>,
    frames_out: u64,
    last_hardware: bool,
}

// SAFETY: the FFmpeg objects are owned exclusively by this value and only
// touched through `&mut self`.
unsafe impl Send for VideoDecoder {}

impl VideoDecoder {
    /// A decoder for `codec`. `extradata` holds Annex-B parameter sets, or is
    /// empty when they come in band. Tries hardware first if `hardware`.
    pub fn new(
        codec: VideoCodec,
        extradata: &[u8],
        hardware: bool,
    ) -> Result<VideoDecoder, DecodeError> {
        let ff = ffmpeg::get().map_err(|e| DecodeError::Unavailable(e.to_owned()))?;
        let mut decoder = VideoDecoder {
            ff,
            codec,
            extradata: extradata.to_vec(),
            ctx: ptr::null_mut(),
            packet: ptr::null_mut(),
            frame: ptr::null_mut(),
            transferred: ptr::null_mut(),
            hardware: None,
            frames_out: 0,
            last_hardware: false,
        };
        // SAFETY: allocations are checked; Drop frees whatever was made.
        unsafe {
            decoder.packet = ff.avcodec.av_packet_alloc();
            decoder.frame = ff.avutil.av_frame_alloc();
            decoder.transferred = ff.avutil.av_frame_alloc();
        }
        if decoder.packet.is_null() || decoder.frame.is_null() || decoder.transferred.is_null() {
            return Err(DecodeError::Open("out of memory".into()));
        }
        let device = if hardware { hardware_device() } else { None };
        if let Some(device) = device
            && decoder.open(Some(device)).is_ok()
        {
            return Ok(decoder);
        }
        decoder.open(None)?;
        Ok(decoder)
    }

    /// Whether the latest emitted frame actually came from hardware.
    /// Device creation can succeed before format negotiation falls back.
    pub fn is_hardware(&self) -> bool {
        self.last_hardware
    }

    /// Whether a hardware device context is currently attached to this decoder.
    pub fn has_hardware(&self) -> bool {
        self.hardware.is_some()
    }

    /// Reopens the codec context, creating a fresh hardware device when
    /// `hardware` is true and available, or opening in software otherwise.
    /// Resets `frames_out` so first-frame fallback applies to the new context.
    pub fn reopen(&mut self, hardware: bool) -> Result<(), DecodeError> {
        self.frames_out = 0;
        self.last_hardware = false;
        let device = if hardware { hardware_device() } else { None };
        if let Some(device) = device
            && self.open(Some(device)).is_ok()
        {
            return Ok(());
        }
        self.open(None)
    }

    /// (Re)creates the codec context, with a hardware device if given. On
    /// failure no context is left: `decode` and `flush` then do nothing,
    /// rather than hand FFmpeg a context it never opened.
    fn open(&mut self, device: Option<(AVHWDeviceType, AVPixelFormat)>) -> Result<(), DecodeError> {
        let opened = self.open_context(device);
        if opened.is_err() {
            self.hardware = None;
            // SAFETY: frees the context if one was made and nulls it.
            unsafe { self.ff.avcodec.avcodec_free_context(&mut self.ctx) };
        }
        opened
    }

    fn open_context(
        &mut self,
        device: Option<(AVHWDeviceType, AVPixelFormat)>,
    ) -> Result<(), DecodeError> {
        let ff = self.ff;
        // SAFETY: every pointer is checked before use and owned by `self`.
        unsafe {
            ff.avcodec.avcodec_free_context(&mut self.ctx);
            self.hardware = None;
            let id = match self.codec {
                VideoCodec::H264 => AV_CODEC_ID_H264,
                VideoCodec::Hevc => AV_CODEC_ID_HEVC,
            };
            let codec = ff.avcodec.avcodec_find_decoder(id);
            if codec.is_null() {
                return Err(DecodeError::Open(format!("no {:?} decoder", self.codec)));
            }
            self.ctx = ff.avcodec.avcodec_alloc_context3(codec);
            if self.ctx.is_null() {
                return Err(DecodeError::Open("out of memory".into()));
            }
            let ctx = &mut *self.ctx;
            if !self.extradata.is_empty() {
                let padding = AV_INPUT_BUFFER_PADDING_SIZE as usize;
                let data = ff.avutil.av_malloc(self.extradata.len() + padding) as *mut u8;
                if data.is_null() {
                    return Err(DecodeError::Open("out of memory".into()));
                }
                ptr::copy_nonoverlapping(self.extradata.as_ptr(), data, self.extradata.len());
                ptr::write_bytes(data.add(self.extradata.len()), 0, padding);
                ctx.extradata = data;
                ctx.extradata_size = self.extradata.len() as c_int;
            }
            ctx.flags |= AV_CODEC_FLAG_LOW_DELAY as c_int;
            // Slice threads add no frame delay; frame threads would.
            ctx.thread_type = FF_THREAD_SLICE as c_int;
            ctx.thread_count = 0;
            if let Some((kind, format)) = device {
                let mut device_ctx = ptr::null_mut();
                let ret = ff.avutil.av_hwdevice_ctx_create(
                    &mut device_ctx,
                    kind,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                );
                if ret < 0 {
                    return Err(DecodeError::Open(ff.error_text(ret)));
                }
                // The context owns the device reference from here.
                ctx.hw_device_ctx = device_ctx;
                ctx.opaque = format as usize as *mut _;
                ctx.get_format = Some(get_format);
                self.hardware = Some(format);
            }
            let ret = ff.avcodec.avcodec_open2(self.ctx, codec, ptr::null_mut());
            if ret < 0 {
                self.hardware = None;
                return Err(DecodeError::Open(ff.error_text(ret)));
            }
        }
        Ok(())
    }

    /// Decodes one access unit and hands each finished frame to `emit`.
    /// Returns how many frames were emitted. On [`DecodeError::Corrupt`] the
    /// caller drops data until the next keyframe.
    pub fn decode(
        &mut self,
        data: &[u8],
        emit: &mut dyn FnMut(&FrameRef<'_>),
    ) -> Result<usize, DecodeError> {
        match self.decode_once(data, emit) {
            // Fall back to software once if the hardware never produced a
            // frame, then retry this access unit (docs/DESIGN.md §6).
            Err(e @ (DecodeError::Corrupt(_) | DecodeError::UnsupportedFormat(_)))
                if self.hardware.is_some() && self.frames_out == 0 =>
            {
                self.open(None)?;
                self.decode_once(data, emit)
                    .map_err(|sw| DecodeError::Corrupt(format!("{sw} (hardware: {e})")))
            }
            other => other,
        }
    }

    /// Decodes a keyframe with mid-stream hardware recovery: if an active
    /// hardware decoder fails after having decoded earlier frames (e.g. GPU
    /// driver reset, sleep/wake, or mid-stream HDR/profile switch), reopen
    /// the hardware device once and retry; if that still fails, try software
    /// and stay in software only if software actually decodes the keyframe
    /// (so a corrupt network packet does not permanently disable hardware).
    pub fn decode_keyframe(
        &mut self,
        data: &[u8],
        emit: &mut dyn FnMut(&FrameRef<'_>),
    ) -> Result<usize, DecodeError> {
        let had_frames = self.frames_out > 0;
        let was_hardware = self.hardware.is_some();
        match self.decode(data, emit) {
            Ok(n) => Ok(n),
            Err(err @ (DecodeError::Corrupt(_) | DecodeError::UnsupportedFormat(_)))
                if had_frames && was_hardware =>
            {
                // First try a fresh hardware device (handles GPU TDR / sleep-wake).
                if self.reopen(true).is_ok()
                    && self.hardware.is_some()
                    && let Ok(n) = self.decode_once(data, emit)
                {
                    return Ok(n);
                }
                // Next try software (handles unsupported mid-stream profile/HDR).
                if self.open(None).is_ok() {
                    self.frames_out = 0;
                    self.last_hardware = false;
                    if let Ok(n) = self.decode_once(data, emit) {
                        return Ok(n);
                    }
                }
                // Both failed: the packet itself is corrupt. Restore hardware for
                // the next clean keyframe rather than sticking to software.
                let _ = self.reopen(true);
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    fn decode_once(
        &mut self,
        data: &[u8],
        emit: &mut dyn FnMut(&FrameRef<'_>),
    ) -> Result<usize, DecodeError> {
        let ff = self.ff;
        if self.ctx.is_null() {
            return Err(DecodeError::Open("the decoder is not open".into()));
        }
        let size = c_int::try_from(data.len())
            .map_err(|_| DecodeError::Corrupt("access unit too large".into()))?;
        // A ref-counted packet gives FFmpeg the required zero padding,
        // and avoids its internal copy of a non-ref-counted input slice.
        // SAFETY: the decoder owns the packet. Unref also releases the
        // previous packet if an earlier receive failed or unwound.
        unsafe {
            ff.avcodec.av_packet_unref(self.packet);
            let ret = ff.avcodec.av_new_packet(self.packet, size);
            if ret < 0 {
                return Err(DecodeError::Corrupt(ff.error_text(ret)));
            }
            ptr::copy_nonoverlapping(data.as_ptr(), (*self.packet).data, data.len());
        }
        let mut emitted = 0;
        loop {
            // SAFETY: the packet remains alive across EAGAIN retries.
            let ret = unsafe { ff.avcodec.avcodec_send_packet(self.ctx, self.packet) };
            if ret != EAGAIN {
                if ret < 0 {
                    return Err(DecodeError::Corrupt(ff.error_text(ret)));
                }
                return Ok(emitted + self.receive_frames(emit)?);
            }
            // Not taken: FFmpeg wants its output read before the packet is
            // sent again. With nothing to read it would refuse forever.
            match self.receive_frames(emit)? {
                0 => {
                    return Err(DecodeError::Corrupt(
                        "decoder refused the access unit".into(),
                    ));
                }
                n => emitted += n,
            }
        }
    }

    /// Hands on every frame the decoder has ready; returns how many.
    fn receive_frames(
        &mut self,
        emit: &mut dyn FnMut(&FrameRef<'_>),
    ) -> Result<usize, DecodeError> {
        let ff = self.ff;
        let mut emitted = 0;
        // SAFETY: frames are unreferenced after `emit` returns, so no borrow
        // outlives them.
        unsafe {
            loop {
                let ret = ff.avcodec.avcodec_receive_frame(self.ctx, self.frame);
                if ret == EAGAIN || ret == EOF {
                    break;
                }
                if ret < 0 {
                    return Err(DecodeError::Corrupt(ff.error_text(ret)));
                }
                let mut source = self.frame;
                let hardware = Some((*self.frame).format) == self.hardware;
                if hardware {
                    ff.avutil.av_frame_unref(self.transferred);
                    let ret = ff
                        .avutil
                        .av_hwframe_transfer_data(self.transferred, self.frame, 0);
                    if ret < 0 {
                        ff.avutil.av_frame_unref(self.frame);
                        return Err(DecodeError::Corrupt(ff.error_text(ret)));
                    }
                    source = self.transferred;
                }
                let result = frame_ref(&*source).map(|frame| emit(&frame));
                ff.avutil.av_frame_unref(self.frame);
                ff.avutil.av_frame_unref(self.transferred);
                result?;
                emitted += 1;
                self.last_hardware = hardware;
                self.frames_out += 1;
            }
        }
        Ok(emitted)
    }

    /// Drops frames held inside the decoder, e.g. before resuming at a
    /// keyframe after an error.
    pub fn flush(&mut self) {
        if self.ctx.is_null() {
            return;
        }
        // SAFETY: a non-null `ctx` is open (`open` frees one that failed).
        unsafe { self.ff.avcodec.avcodec_flush_buffers(self.ctx) };
    }
}

/// Borrows a software AVFrame as a validated [`FrameRef`].
///
/// # Safety
/// `frame` must hold a decoded software frame that stays alive and unchanged
/// while the result is used.
unsafe fn frame_ref(frame: &AVFrame) -> Result<FrameRef<'_>, DecodeError> {
    let format = pixel_format(frame.format)
        .ok_or_else(|| DecodeError::UnsupportedFormat(format!("#{}", frame.format)))?;
    // Checked before slicing FFmpeg's planes, and capped as JPEG is: a
    // stream announcing a giant picture would otherwise make every copy
    // of each frame (pacer, held frame) hundreds of megabytes.
    let (Ok(width), Ok(height)) = (u32::try_from(frame.width), u32::try_from(frame.height)) else {
        return Err(DecodeError::UnsupportedFormat("negative size".into()));
    };
    if width == 0 || height == 0 || width as usize * height as usize > MAX_DECODE_PIXELS {
        return Err(DecodeError::UnsupportedFormat(format!(
            "{width}x{height} is over {MAX_DECODE_PIXELS} pixels"
        )));
    }
    let mut planes = Vec::with_capacity(3);
    for index in 0..format::plane_count(format) {
        let linesize = usize::try_from(frame.linesize[index])
            .map_err(|_| DecodeError::UnsupportedFormat("negative linesize".into()))?;
        let rows = format::plane_rows(format, height, index);
        let row_bytes = format::row_bytes(format, width, index);
        let len = linesize * rows.saturating_sub(1) + row_bytes;
        if frame.data[index].is_null() || linesize < row_bytes {
            return Err(DecodeError::UnsupportedFormat("incomplete frame".into()));
        }
        // SAFETY: FFmpeg allocated `rows` rows of `linesize` bytes.
        let data = unsafe { std::slice::from_raw_parts(frame.data[index], len) };
        planes.push(Plane { data, linesize });
    }
    FrameRef::new(format, width, height, &planes)
        .map_err(|e| DecodeError::UnsupportedFormat(e.to_string()))
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        let ff = self.ff;
        // SAFETY: each free function accepts a pointer to a null pointer.
        unsafe {
            ff.avcodec.avcodec_free_context(&mut self.ctx);
            ff.avcodec.av_packet_free(&mut self.packet);
            ff.avutil.av_frame_free(&mut self.frame);
            ff.avutil.av_frame_free(&mut self.transferred);
        }
    }
}

//! H.264 and HEVC encoding through FFmpeg, for the harness: it stands in
//! for OBS's encoder so the H.264/HEVC path can be measured outside OBS.
//! Settings follow the plugin's OBS encoder settings: constant bitrate, a
//! keyframe every second, no B-frames, Annex B.

use std::ffi::CString;
use std::os::raw::c_int;
use std::ptr;

use crate::ffmpeg::types::*;
use crate::ffmpeg::{self, EAGAIN, EOF, Ffmpeg, types8};
use crate::format::PixelFormat;
use crate::frame::FrameRef;
use crate::video::VideoCodec;

/// What to encode with.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodeConfig {
    pub codec: VideoCodec,
    /// FFmpeg encoder name, like `h264_videotoolbox` or `libx264`.
    pub encoder: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: i64,
    /// Encoder-private options, like `("realtime", "1")`.
    pub options: Vec<(String, String)>,
}

/// One access unit, Annex B.
#[derive(Debug, Clone)]
pub struct Packet {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// The `pts` the frame was sent with.
    pub pts: i64,
}

pub struct VideoEncoder {
    ff: &'static Ffmpeg,
    ctx: *mut AVCodecContext,
    frame: *mut AVFrame,
    packet: *mut AVPacket,
    extradata: Vec<u8>,
}

// SAFETY: the FFmpeg objects are owned exclusively by this value and only
// touched through `&mut self`.
unsafe impl Send for VideoEncoder {}

/// Whether FFmpeg's encoder `name` opens here: it is built in and its
/// hardware is present (NVENC needs an NVIDIA GPU and driver).
pub fn usable(name: &str, codec: VideoCodec) -> bool {
    VideoEncoder::new(&EncodeConfig {
        codec,
        encoder: name.into(),
        width: 640,
        height: 360,
        fps: 60,
        bitrate_bps: 10_000_000,
        options: Vec::new(),
    })
    .is_ok()
}

impl VideoEncoder {
    pub fn new(config: &EncodeConfig) -> Result<VideoEncoder, String> {
        let ff = ffmpeg::get()?;
        let mut encoder = VideoEncoder {
            ff,
            ctx: ptr::null_mut(),
            frame: ptr::null_mut(),
            packet: ptr::null_mut(),
            extradata: Vec::new(),
        };
        let name = CString::new(config.encoder.as_str()).map_err(|e| e.to_string())?;
        // SAFETY: every pointer is checked; Drop frees whatever was made.
        unsafe {
            encoder.frame = ff.avutil.av_frame_alloc();
            encoder.packet = ff.avcodec.av_packet_alloc();
            let codec = ff.avcodec.avcodec_find_encoder_by_name(name.as_ptr());
            if codec.is_null() {
                return Err(format!("no encoder {}", config.encoder));
            }
            encoder.ctx = ff.avcodec.avcodec_alloc_context3(codec);
            if encoder.ctx.is_null() || encoder.frame.is_null() || encoder.packet.is_null() {
                return Err("out of memory".into());
            }
            // These fields moved in FFmpeg 8: write them through the loaded
            // version's layout.
            macro_rules! settings {
                ($ctx:ty, $rational:ty) => {{
                    type Rational = $rational;
                    let ctx = &mut *(encoder.ctx as *mut $ctx);
                    ctx.width = config.width as c_int;
                    ctx.height = config.height as c_int;
                    ctx.pix_fmt = AV_PIX_FMT_NV12;
                    ctx.time_base = Rational {
                        num: 1,
                        den: config.fps as c_int,
                    };
                    ctx.framerate = Rational {
                        num: config.fps as c_int,
                        den: 1,
                    };
                    ctx.bit_rate = config.bitrate_bps;
                    ctx.rc_max_rate = config.bitrate_bps;
                    ctx.rc_buffer_size =
                        (config.bitrate_bps / i64::from(config.fps.max(1))) as c_int;
                    // A keyframe every 2 s, the plugin's default Keyframe Interval.
                    ctx.gop_size = 2 * config.fps as c_int;
                    ctx.max_b_frames = 0;
                    // Limited range, as OBS sends it (BT.709 limited).
                    ctx.color_range = AVCOL_RANGE_MPEG;
                    ctx.flags |= (AV_CODEC_FLAG_LOW_DELAY | AV_CODEC_FLAG_GLOBAL_HEADER) as c_int;
                }};
            }
            if ff.avcodec_major >= 62 {
                settings!(types8::AVCodecContext, types8::AVRational);
            } else {
                settings!(AVCodecContext, AVRational);
            }
            let mut options: *mut AVDictionary = ptr::null_mut();
            for (key, value) in &config.options {
                let key = CString::new(key.as_str()).map_err(|e| e.to_string())?;
                let value = CString::new(value.as_str()).map_err(|e| e.to_string())?;
                ff.avutil
                    .av_dict_set(&mut options, key.as_ptr(), value.as_ptr(), 0);
            }
            let ret = ff.avcodec.avcodec_open2(encoder.ctx, codec, &mut options);
            ff.avutil.av_dict_free(&mut options);
            if ret < 0 {
                return Err(format!(
                    "cannot open {}: {}",
                    config.encoder,
                    ff.error_text(ret)
                ));
            }
            let ctx = &*encoder.ctx;
            if !ctx.extradata.is_null() && ctx.extradata_size > 0 {
                encoder.extradata =
                    std::slice::from_raw_parts(ctx.extradata, ctx.extradata_size as usize).to_vec();
            }
        }
        Ok(encoder)
    }

    /// Parameter sets (Annex B) for the stream's `VideoInfo`.
    pub fn extradata(&self) -> &[u8] {
        &self.extradata
    }

    /// Sends one NV12 frame and returns the access units that are ready.
    pub fn encode(&mut self, frame: &FrameRef<'_>, pts: i64) -> Result<Vec<Packet>, String> {
        if frame.format() != PixelFormat::Nv12 {
            return Err(format!("encoder takes NV12, not {:?}", frame.format()));
        }
        let ff = self.ff;
        // SAFETY: the frame borrows `frame`'s planes for the call only; FFmpeg
        // copies a frame that is not reference counted.
        unsafe {
            let f = &mut *self.frame;
            f.format = AV_PIX_FMT_NV12;
            f.width = frame.width() as c_int;
            f.height = frame.height() as c_int;
            f.pts = pts;
            for (i, plane) in frame.planes().iter().enumerate() {
                f.data[i] = plane.data.as_ptr() as *mut u8;
                f.linesize[i] = plane.linesize as c_int;
            }
            let ret = ff.avcodec.avcodec_send_frame(self.ctx, self.frame);
            f.data = [ptr::null_mut(); 8];
            f.linesize = [0; 8];
            if ret < 0 && ret != EAGAIN {
                return Err(ff.error_text(ret));
            }
        }
        self.receive()
    }

    /// Ends the stream and returns the access units still inside.
    pub fn finish(&mut self) -> Result<Vec<Packet>, String> {
        // SAFETY: a NULL frame asks the encoder to drain.
        let ret = unsafe { self.ff.avcodec.avcodec_send_frame(self.ctx, ptr::null()) };
        if ret < 0 && ret != EOF {
            return Err(self.ff.error_text(ret));
        }
        self.receive()
    }

    fn receive(&mut self) -> Result<Vec<Packet>, String> {
        let ff = self.ff;
        let mut packets = Vec::new();
        // SAFETY: the packet is unreferenced after copying out its data.
        unsafe {
            loop {
                let ret = ff.avcodec.avcodec_receive_packet(self.ctx, self.packet);
                if ret == EAGAIN || ret == EOF {
                    break;
                }
                if ret < 0 {
                    return Err(ff.error_text(ret));
                }
                let p = &*self.packet;
                packets.push(Packet {
                    data: std::slice::from_raw_parts(p.data, p.size as usize).to_vec(),
                    keyframe: p.flags & AV_PKT_FLAG_KEY as c_int != 0,
                    pts: p.pts,
                });
                ff.avcodec.av_packet_unref(self.packet);
            }
        }
        Ok(packets)
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        // SAFETY: each pointer is NULL or owned by `self`; the free
        // functions accept NULL.
        unsafe {
            self.ff.avcodec.avcodec_free_context(&mut self.ctx);
            self.ff.avutil.av_frame_free(&mut self.frame);
            self.ff.avcodec.av_packet_free(&mut self.packet);
        }
    }
}

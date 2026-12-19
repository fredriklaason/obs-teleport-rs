//! Conversions between OBS frames and the engine's media and wire types. The
//! one place that knows both sides' layouts.

use engine::AudioFrame;
use engine::audio_timeline::{self, AudioClock, Playout};
use engine::media::{FrameRef, PixelFormat, Plane, format};
use engine::proto::{ColorInfo, Transfer};
use obs::{ColorParams, SourceRef, Trc, VideoFormat, VideoFrame, VideoOut};

/// The media format for an OBS format, if the JPEG path supports it.
pub fn pixel_format(format: VideoFormat) -> Option<PixelFormat> {
    Some(match format {
        VideoFormat::I420 => PixelFormat::I420,
        VideoFormat::Nv12 => PixelFormat::Nv12,
        VideoFormat::I422 => PixelFormat::I422,
        VideoFormat::I444 => PixelFormat::I444,
        VideoFormat::Yuy2 => PixelFormat::Yuy2,
        VideoFormat::Uyvy => PixelFormat::Uyvy,
        VideoFormat::Yvyu => PixelFormat::Yvyu,
        VideoFormat::Rgba => PixelFormat::Rgba,
        VideoFormat::Bgra => PixelFormat::Bgra,
        VideoFormat::Bgrx => PixelFormat::Bgrx,
        VideoFormat::Bgr3 => PixelFormat::Bgr3,
        VideoFormat::Y800 => PixelFormat::Y800,
        VideoFormat::I40a => PixelFormat::I40a,
        VideoFormat::I42a => PixelFormat::I42a,
        VideoFormat::Yuva => PixelFormat::Yuva,
        _ => return None,
    })
}

fn video_format(format: PixelFormat) -> VideoFormat {
    match format {
        PixelFormat::I420 => VideoFormat::I420,
        PixelFormat::Nv12 => VideoFormat::Nv12,
        PixelFormat::I422 => VideoFormat::I422,
        PixelFormat::I444 => VideoFormat::I444,
        PixelFormat::Yuy2 => VideoFormat::Yuy2,
        PixelFormat::Uyvy => VideoFormat::Uyvy,
        PixelFormat::Yvyu => VideoFormat::Yvyu,
        PixelFormat::Rgba => VideoFormat::Rgba,
        // Only sent, never decoded to: its JPEGs decode to I420.
        PixelFormat::BgrxJfif => VideoFormat::Bgrx,
        PixelFormat::Bgra => VideoFormat::Bgra,
        PixelFormat::Bgrx => VideoFormat::Bgrx,
        PixelFormat::Bgr3 => VideoFormat::Bgr3,
        PixelFormat::Y800 => VideoFormat::Y800,
        PixelFormat::P010 => VideoFormat::P010,
        PixelFormat::I010 => VideoFormat::I010,
        PixelFormat::I40a => VideoFormat::I40a,
        PixelFormat::I42a => VideoFormat::I42a,
        PixelFormat::Yuva => VideoFormat::Yuva,
    }
}

pub fn color_info(color: &ColorParams) -> ColorInfo {
    ColorInfo {
        matrix: color.matrix,
        range_min: color.range_min,
        range_max: color.range_max,
        full_range: color.full_range,
    }
}

fn color_params(color: &ColorInfo) -> ColorParams {
    ColorParams {
        matrix: color.matrix,
        range_min: color.range_min,
        range_max: color.range_max,
        full_range: color.full_range,
    }
}

/// Borrows an OBS frame (filter or raw output) as a media frame. `None` for a
/// format the JPEG path cannot encode or a frame with a missing plane.
pub fn frame_ref<'a>(frame: &VideoFrame<'a>) -> Option<FrameRef<'a>> {
    let format = pixel_format(frame.format())?;
    let mut planes = [Plane::default(); 4];
    let planes = &mut planes[..format::plane_count(format)];
    for (index, plane) in planes.iter_mut().enumerate() {
        let linesize = frame.linesizes()[index] as usize;
        let rows = format::plane_rows(format, frame.height(), index);
        let row_bytes = format::row_bytes(format, frame.width(), index);
        let len = linesize
            .checked_mul(rows.checked_sub(1)?)?
            .checked_add(row_bytes)?;
        // SAFETY: OBS allocates every plane of a frame as `linesize` bytes per
        // row for the format's row count, so the first `len` bytes (the last
        // row without its padding) are readable for the callback.
        let data = unsafe { frame.plane(index, len) }?;
        *plane = Plane { data, linesize };
    }
    FrameRef::new(format, frame.width(), frame.height(), planes).ok()
}

/// Hands a decoded frame to an async source. Skips a frame whose planes do
/// not span whole rows, since OBS copies `linesize * rows` bytes per plane.
pub fn output_video(
    source: SourceRef,
    frame: &FrameRef<'_>,
    timestamp: u64,
    color: &ColorInfo,
    transfer: Transfer,
) -> bool {
    let format = frame.format();
    let count = frame.planes().len();
    let mut planes: [&[u8]; 4] = [&[]; 4];
    let mut linesizes = [0; 4];
    for (index, plane) in frame.planes().iter().enumerate() {
        let rows = format::plane_rows(format, frame.height(), index);
        let Ok(linesize) = u32::try_from(plane.linesize) else {
            return false;
        };
        if plane.data.len() < plane.linesize.saturating_mul(rows) {
            return false;
        }
        planes[index] = plane.data;
        linesizes[index] = linesize;
    }
    let out = VideoOut {
        format: video_format(format),
        width: frame.width(),
        height: frame.height(),
        planes: &planes[..count],
        linesizes: &linesizes[..count],
        color: color_params(color),
        trc: match transfer {
            Transfer::Sdr => Trc::Default,
            Transfer::Pq => Trc::Pq,
            Transfer::Hlg => Trc::Hlg,
        },
        timestamp,
    };
    // SAFETY: every plane holds `linesize * rows` bytes for the format, checked
    // above with the same layout rules OBS uses.
    unsafe { source.output_video(&out) }
}

/// Per-source buffers retained between audio callbacks.
#[derive(Default)]
pub struct AudioOutput {
    pub playout: Playout,
    next_shortfall_log_ns: u64,
    samples: Vec<f32>,
    stretched: [Vec<f32>; 8],
}

/// Splits `audio`'s interleaved-per-plane little-endian f32 bytes into
/// channels and hands them to OBS with the timestamp and sample count
/// chosen together by the source's playout. Returns the active adaptive
/// audio delay (`None` when audio follows the picture delay).
pub fn output_audio(
    source: SourceRef,
    output: &mut AudioOutput,
    clock: AudioClock,
    audio: &AudioFrame<'_>,
    delay: u64,
    sender_hold_ns: u64,
) -> Option<u64> {
    let (data, rate) = (audio.data, audio.sample_rate);
    let (channels, frames) = (usize::from(audio.channels), audio.frames as usize);
    // libobs divides by the rate; accept only real-world rates.
    if !(8_000..=192_000).contains(&rate)
        || !matches!(channels, 1..=6 | 8)
        || frames == 0
        || data.len() != channels * frames * 4
    {
        return output.playout.adaptive_delay();
    }
    let playout = &mut output.playout;
    let before = playout.adaptive_delay();
    // Packet timestamps can be continuous even when OBS runs out of
    // samples. Report the first shortfall and at most one per 30 s after.
    if clock.now >= output.next_shortfall_log_ns {
        let shortfall = playout.mixer_shortfall_ns(clock);
        if shortfall > audio_timeline::DEADBAND_NS {
            output.next_shortfall_log_ns = clock.now.saturating_add(30_000_000_000);
            obs::log!(
                obs::Level::Info,
                "'{}' audio queue ran {:.1} ms short at the OBS mixer (packet age {:.1} ms, target {:.1} ms)",
                source.name(),
                shortfall as f64 / 1e6,
                clock.now.saturating_sub(audio.timestamp_ns) as f64 / 1e6,
                before.unwrap_or(delay) as f64 / 1e6
            );
        }
    }
    let skipped = playout.skipped();
    let packet = playout.schedule_with_sender_hold(
        audio.timestamp_ns,
        audio.frames,
        rate,
        delay,
        clock,
        sender_hold_ns,
    );
    let after = playout.adaptive_delay();
    if before != after {
        if delay == 0 {
            obs::log!(
                obs::Level::Info,
                "'{}' plays its sound {:.1} ms after its timestamp, ahead of OBS's mix",
                source.name(),
                after.unwrap_or_default() as f64 / 1e6
            );
        } else if let Some(adaptive) = after {
            let level = if skipped > 0 {
                obs::Level::Warning
            } else {
                obs::Level::Info
            };
            obs::log!(
                level,
                "'{}' late audio: skipped {skipped} packets, audio delay {:.1} ms, picture delay {:.1} ms",
                source.name(),
                adaptive as f64 / 1e6,
                delay as f64 / 1e6
            );
        } else {
            obs::log!(
                obs::Level::Info,
                "'{}' audio follows picture delay again",
                source.name()
            );
        }
    }
    let Some((ts, step)) = packet else {
        return after;
    };
    let total_samples = channels * frames;
    output.samples.clear();
    #[cfg(target_endian = "little")]
    {
        output.samples.reserve(total_samples);
        // SAFETY: `data.len() == total_samples * 4` (verified above), `f32`
        // accepts any bit pattern, byte copy has no alignment requirement, and
        // little-endian memory layout matches `f32::from_le_bytes`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                output.samples.as_mut_ptr().cast::<u8>(),
                data.len(),
            );
            output.samples.set_len(total_samples);
        }
    }
    #[cfg(not(target_endian = "little"))]
    output.samples.extend(
        data.as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b)),
    );
    let mut planes: [&[f32]; 8] = [&[]; 8];
    for ((dst, scratch), plane) in planes
        .iter_mut()
        .zip(&mut output.stretched)
        .zip(output.samples.chunks_exact(frames))
    {
        *dst = if step == 0 {
            plane
        } else {
            audio_timeline::stretch(plane, step, scratch);
            scratch.as_slice()
        };
    }
    source.output_audio(&planes[..channels], rate, ts);
    after
}

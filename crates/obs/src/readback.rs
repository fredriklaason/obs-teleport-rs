//! Reads OBS's main canvas back from the GPU a tick sooner than a raw output
//! gets it (docs/PERFORMANCE.md "Reading the frame back sooner").
//!
//! A raw output receives each frame one tick after OBS rendered it: OBS
//! stages its converted copy and maps it on the next tick. Here a rendered
//! callback stages the main texture as soon as it is drawn, and a thread of
//! our own maps it a set time later, copies it straight into the sink's
//! buffer ([`ReadbackSink`]) and releases the graphics context before
//! handing the frame over.
//!
//! The frame is what OBS's raw NV12 output would carry for the same tick
//! ([`ReadbackFormat::Nv12`]): in the callback the canvas is scaled to the
//! output size with OBS's scale filter, when the output is scaled, and
//! converted with OBS's own `format_conversion.effect`, the passes and
//! parameters libobs uses for its outputs (`render_output_texture` and
//! `render_convert_texture` in `obs-video.c`). If that effect cannot be
//! loaded, the canvas itself is read back as 8-bit BGRX instead
//! ([`ReadbackFormat::Bgrx`]), which works only while the output is not
//! scaled.
//!
//! Locking: the graphics thread calls the rendered callback holding the
//! graphics context and OBS's `draw_callbacks_mutex`, and takes our state
//! lock inside them. So no thread may hold the state lock while entering
//! graphics or (un)registering the callback.

use std::collections::VecDeque;
use std::ffi::{CStr, c_void};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use obs_sys as sys;

use crate::{ColorParams, Level, VideoFormat, log};

/// Stage surfaces in rotation: one being mapped, one staged, one spare.
const SURFACES: usize = 3;
/// How often the timings are logged.
const REPORT_EVERY_NS: u64 = 60_000_000_000;
/// `GS_RENDER_TARGET` from `graphics.h`, a macro bindgen leaves out.
const GS_RENDER_TARGET: u32 = 1 << 2;

/// What a readback hands its sink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadbackFormat {
    /// The canvas as drawn: one plane of packed BGRX (the fourth byte is
    /// undefined), `width * 4` bytes a row.
    Bgrx,
    /// NV12 at OBS's output size, as OBS converts it for its own outputs: a
    /// luma plane, `width` bytes a row, and an interleaved chroma plane of
    /// half the height, also `width` bytes a row. Width and height are even.
    Nv12,
    /// Full-chroma I444 (4:4:4) at OBS's output size, converted on the GPU
    /// with OBS's `Planar_Y`/`Planar_U`/`Planar_V` techniques: three `GS_R8`
    /// planes of `width` bytes a row and `height` rows each.
    I444,
}

impl ReadbackFormat {
    /// Each plane's bytes per row and rows for a `width`×`height` frame; a
    /// plane the format does not have is `(0, 0)`.
    pub(crate) fn planes(self, width: u32, height: u32) -> [(usize, usize); 3] {
        let (w, h) = (width as usize, height as usize);
        match self {
            ReadbackFormat::Bgrx => [(w * 4, h), (0, 0), (0, 0)],
            ReadbackFormat::Nv12 => [(w, h), (w, h / 2), (0, 0)],
            ReadbackFormat::I444 => [(w, h), (w, h), (w, h)],
        }
    }

    fn plane_count(self) -> usize {
        match self {
            ReadbackFormat::Bgrx => 1,
            ReadbackFormat::Nv12 => 2,
            ReadbackFormat::I444 => 3,
        }
    }

    fn name(self) -> &'static str {
        match self {
            ReadbackFormat::Bgrx => "BGRX",
            ReadbackFormat::Nv12 => "NV12",
            ReadbackFormat::I444 => "I444",
        }
    }
}

/// One plane of a sink's buffer: its bytes and the distance between rows.
pub struct ReadbackPlane<'a> {
    pub data: &'a mut [u8],
    pub linesize: usize,
}

impl ReadbackPlane<'_> {
    /// No plane, for formats with fewer.
    pub fn none() -> Self {
        ReadbackPlane {
            data: &mut [],
            linesize: 0,
        }
    }
}

/// Where frames read back go. For each frame the mapper thread asks for a
/// buffer before entering the graphics context, copies the frame into it
/// while holding the context, and reports it filled once it has left, so a
/// frame costs one copy and none of the sink's code runs while OBS cannot
/// render.
pub trait ReadbackSink: Send + 'static {
    /// Room for a `width`×`height` frame of `format`: each plane's buffer
    /// and its linesize, at least the plane's row size
    /// ([`ReadbackFormat`]); [`ReadbackPlane::none`] for a plane the format
    /// does not have. `None` skips the frame.
    fn buffer(
        &mut self,
        format: ReadbackFormat,
        width: u32,
        height: u32,
    ) -> Option<[ReadbackPlane<'_>; 3]>;

    /// The buffer last handed out holds the frame rendered for `timestamp`,
    /// as a raw output would stamp it, in `color`: OBS's output colour for
    /// NV12, JFIF's matrix (BT.601, full range) for BGRX, which the JPEG
    /// encoder converts with.
    fn filled(&mut self, timestamp: u64, color: &ColorParams);

    /// Called once from the mapper thread if OBS's canvas or output becomes
    /// unsupported mid-stream (e.g. switching to 10-bit/HDR or odd dimensions).
    /// Must not drop the [`MainReadback`] synchronously on this thread.
    fn unsupported(&mut self, _reason: &str) {}
}

/// The colour of BGRX frames coded as JFIF JPEGs (BT.601, full range): the
/// matrix their YCbCr is made with.
fn jfif_color() -> Option<ColorParams> {
    ColorParams::for_format(sys::VIDEO_CS_601, sys::VIDEO_RANGE_FULL, VideoFormat::I420)
}

/// OBS's `format_conversion.effect`, loaded once for this readback, with the
/// techniques and parameters its NV12 and I444 conversions use.
struct Converter {
    effect: *mut sys::gs_effect_t,
    nv12_y: *mut sys::gs_technique_t,
    nv12_uv: *mut sys::gs_technique_t,
    planar_y: *mut sys::gs_technique_t,
    planar_u: *mut sys::gs_technique_t,
    planar_v: *mut sys::gs_technique_t,
    image: *mut sys::gs_eparam_t,
    color_vec0: *mut sys::gs_eparam_t,
    color_vec1: *mut sys::gs_eparam_t,
    color_vec2: *mut sys::gs_eparam_t,
    width_i: *mut sys::gs_eparam_t,
}

impl Converter {
    fn supports_i444(&self) -> bool {
        !self.planar_y.is_null() && !self.planar_u.is_null() && !self.planar_v.is_null()
    }
}

// SAFETY: the pointers are only dereferenced by libobs, under the graphics
// context.
unsafe impl Send for Converter {}

/// The converter, kept for the life of the process once loaded: loading
/// compiles the effect's shaders with the graphics context held, which can
/// stall OBS's render, and a readback starts each time a receiver takes
/// video. The effect belongs to the graphics device, which outlives video
/// resets; libobs destroys it with the device at shutdown. Never held while
/// entering graphics.
static CONVERTER: Mutex<Option<Converter>> = Mutex::new(None);

/// The kept converter, or one loaded now.
///
/// # Safety
/// The graphics context is entered.
unsafe fn take_converter() -> Result<Converter, String> {
    let kept = CONVERTER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    match kept {
        Some(converter) => Ok(converter),
        // SAFETY: the caller's contract.
        None => unsafe { Converter::load() },
    }
}

/// Keeps `converter` for the next readback.
fn keep_converter(converter: Converter) {
    let mut kept = CONVERTER.lock().unwrap_or_else(PoisonError::into_inner);
    if kept.is_none() {
        *kept = Some(converter);
        return;
    }
    drop(kept);
    // SAFETY: no readback uses this one any more; destroying needs the
    // graphics context, and no lock of ours is held while entering it.
    unsafe {
        sys::obs_enter_graphics();
        sys::gs_effect_destroy(converter.effect);
        sys::obs_leave_graphics();
    }
}

/// Releases the process-wide cached conversion effect. Call while OBS's
/// graphics context is still alive (e.g. on `FrontendEvent::Exit`) after all
/// [`MainReadback`] instances have been dropped.
pub fn release_readback_cache() {
    let kept = CONVERTER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(converter) = kept {
        // SAFETY: no readback uses this effect; called while graphics is alive.
        unsafe {
            sys::obs_enter_graphics();
            sys::gs_effect_destroy(converter.effect);
            sys::obs_leave_graphics();
        }
    }
}

impl Converter {
    /// Loads the effect from libobs's data files, as libobs does at start.
    ///
    /// # Safety
    /// The graphics context is entered.
    unsafe fn load() -> Result<Converter, String> {
        // SAFETY: the context is entered (the caller's contract); every
        // string passed is NUL-terminated, and what libobs allocates is
        // freed with `bfree`.
        unsafe {
            let path = sys::obs_find_data_file(c"format_conversion.effect".as_ptr());
            if path.is_null() {
                return Err("OBS's format_conversion.effect was not found".into());
            }
            let mut error = std::ptr::null_mut();
            let effect = sys::gs_effect_create_from_file(path, &mut error);
            sys::bfree(path.cast());
            let why = if error.is_null() {
                String::new()
            } else {
                let why = CStr::from_ptr(error).to_string_lossy().into_owned();
                sys::bfree(error.cast());
                why
            };
            if effect.is_null() {
                return Err(format!(
                    "OBS's format_conversion.effect did not compile: {why}"
                ));
            }
            let param = |name: &CStr| sys::gs_effect_get_param_by_name(effect, name.as_ptr());
            let tech = |name: &CStr| sys::gs_effect_get_technique(effect, name.as_ptr());
            let converter = Converter {
                effect,
                nv12_y: tech(c"NV12_Y"),
                nv12_uv: tech(c"NV12_UV"),
                planar_y: tech(c"Planar_Y"),
                planar_u: tech(c"Planar_U"),
                planar_v: tech(c"Planar_V"),
                image: param(c"image"),
                color_vec0: param(c"color_vec0"),
                color_vec1: param(c"color_vec1"),
                color_vec2: param(c"color_vec2"),
                width_i: param(c"width_i"),
            };
            let required = [
                converter.nv12_y.cast::<c_void>(),
                converter.nv12_uv.cast(),
                converter.image.cast(),
                converter.color_vec0.cast(),
                converter.color_vec1.cast(),
                converter.color_vec2.cast(),
                converter.width_i.cast(),
            ];
            if required.iter().any(|p| p.is_null()) {
                sys::gs_effect_destroy(effect);
                return Err(
                    "OBS's format_conversion.effect has no NV12_Y and NV12_UV techniques".into(),
                );
            }
            Ok(converter)
        }
    }
}

/// The textures one output size and format is converted through. Created and
/// used only in the rendered callback, destroyed under the graphics context.
struct Targets {
    format: ReadbackFormat,
    canvas: (u32, u32),
    out: (u32, u32),
    /// The canvas scaled to the output size; null when it is not scaled.
    scaled: *mut sys::gs_texture_t,
    /// Plane render targets: `[y, uv, null]` for NV12, `[y, u, v]` for I444.
    planes: [*mut sys::gs_texture_t; 3],
}

impl Targets {
    /// # Safety
    /// The graphics context is entered.
    unsafe fn create(
        format: ReadbackFormat,
        canvas: (u32, u32),
        out: (u32, u32),
    ) -> Option<Targets> {
        // SAFETY: the caller's contract; no initial data is passed.
        unsafe {
            let texture = |(w, h): (u32, u32), gs_fmt| {
                sys::gs_texture_create(w, h, gs_fmt, 1, std::ptr::null_mut(), GS_RENDER_TARGET)
            };
            let planes = match format {
                ReadbackFormat::Nv12 => [
                    texture(out, sys::GS_R8),
                    texture((out.0 / 2, out.1 / 2), sys::GS_R8G8),
                    std::ptr::null_mut(),
                ],
                ReadbackFormat::I444 => [
                    texture(out, sys::GS_R8),
                    texture(out, sys::GS_R8),
                    texture(out, sys::GS_R8),
                ],
                ReadbackFormat::Bgrx => return None,
            };
            let targets = Targets {
                format,
                canvas,
                out,
                scaled: if canvas == out {
                    std::ptr::null_mut()
                } else {
                    texture(out, sys::GS_BGRA)
                },
                planes,
            };
            let missing_plane = planes[..format.plane_count()].iter().any(|p| p.is_null());
            if missing_plane || (canvas != out && targets.scaled.is_null()) {
                targets.destroy();
                return None;
            }
            Some(targets)
        }
    }

    /// # Safety
    /// The graphics context is entered and nothing uses these any more.
    unsafe fn destroy(self) {
        for texture in [self.scaled, self.planes[0], self.planes[1], self.planes[2]] {
            if !texture.is_null() {
                // SAFETY: the caller's contract.
                unsafe { sys::gs_texture_destroy(texture) };
            }
        }
    }
}

/// OBS's output colour, as the conversion and the frames' stamp need it.
#[derive(Clone, Copy)]
struct OutputColor {
    space: sys::video_colorspace,
    range: sys::video_range_type,
    format: ReadbackFormat,
    /// What the frames are stamped with: the YUV → RGB parameters.
    params: ColorParams,
    /// The conversion's `color_vec0..2`: rows of the RGB → YUV matrix, as
    /// libobs computes them (`set_video_matrix` in `obs.c`).
    vecs: [[f32; 4]; 3],
}

impl OutputColor {
    fn new(
        space: sys::video_colorspace,
        range: sys::video_range_type,
        format: ReadbackFormat,
    ) -> Option<OutputColor> {
        let video_format = match format {
            ReadbackFormat::I444 => VideoFormat::I444,
            _ => VideoFormat::Nv12,
        };
        let params = ColorParams::for_format(space, range, video_format)?;
        let row = |i: usize| -> sys::vec4 {
            sys::vec4 {
                __bindgen_anon_1: sys::vec4__bindgen_ty_1 {
                    ptr: params.matrix[i..i + 4].try_into().expect("four floats"),
                },
            }
        };
        let forward = sys::matrix4 {
            x: row(0),
            y: row(4),
            z: row(8),
            t: row(12),
        };
        let mut inverse = forward;
        // SAFETY: both point to valid matrices; libobs inverts in place too.
        unsafe { sys::matrix4_inv(&mut inverse, &forward) };
        // SAFETY: every field of the union is plain floats.
        let floats = |v: &sys::vec4| unsafe { v.__bindgen_anon_1.ptr };
        // libobs swaps the first two rows after inverting, then passes
        // floats 4..8, 0..4 and 8..12: rows y, x and z of the swapped
        // matrix, which are rows x, y and z of the inverse.
        Some(OutputColor {
            space,
            range,
            format,
            params,
            vecs: [floats(&inverse.x), floats(&inverse.y), floats(&inverse.z)],
        })
    }
}

/// The scale effect libobs picks to scale a `canvas` to `out`
/// (`get_scale_effect` in `obs-video.c`).
fn scale_effect(
    scale_type: sys::obs_scale_type,
    canvas: (u32, u32),
    out: (u32, u32),
) -> *mut sys::gs_effect_t {
    let close = canvas.0.abs_diff(out.0) <= 16 && canvas.1.abs_diff(out.1) <= 16;
    let kind = if close {
        sys::OBS_EFFECT_DEFAULT
    } else if out.0 < canvas.0 / 2 && out.1 < canvas.1 / 2 {
        sys::OBS_EFFECT_BILINEAR_LOWRES
    } else {
        match scale_type {
            sys::OBS_SCALE_BILINEAR => sys::OBS_EFFECT_DEFAULT,
            sys::OBS_SCALE_LANCZOS => sys::OBS_EFFECT_LANCZOS,
            sys::OBS_SCALE_AREA => sys::OBS_EFFECT_AREA,
            _ => sys::OBS_EFFECT_BICUBIC,
        }
    };
    // SAFETY: no preconditions; base effects live as long as OBS's video.
    unsafe {
        let effect = sys::obs_get_base_effect(kind);
        if !effect.is_null() {
            return effect;
        }
        let bicubic = sys::obs_get_base_effect(sys::OBS_EFFECT_BICUBIC);
        if bicubic.is_null() {
            sys::obs_get_base_effect(sys::OBS_EFFECT_DEFAULT)
        } else {
            bicubic
        }
    }
}

/// `set_render_size` in `obs-video.c`.
///
/// # Safety
/// The graphics context is entered.
unsafe fn set_render_size(width: u32, height: u32) {
    // SAFETY: the caller's contract.
    unsafe {
        sys::gs_enable_depth_test(false);
        sys::gs_set_cull_mode(sys::GS_NEITHER);
        sys::gs_ortho(0.0, width as f32, 0.0, height as f32, -100.0, 100.0);
        sys::gs_set_viewport(0, 0, width as i32, height as i32);
    }
}

/// Cached technique and parameter pointers for one OBS base scale effect,
/// avoiding four string lookups per frame inside OBS's render callback.
#[derive(Clone, Copy)]
struct ScaleParams {
    effect: *mut sys::gs_effect_t,
    tech: *mut sys::gs_technique_t,
    image: *mut sys::gs_eparam_t,
    bres: *mut sys::gs_eparam_t,
    bres_i: *mut sys::gs_eparam_t,
}

impl ScaleParams {
    /// # Safety
    /// `effect` is a live OBS base effect and the graphics context is entered.
    unsafe fn lookup(effect: *mut sys::gs_effect_t) -> Self {
        // SAFETY: the caller's contract; strings are NUL-terminated.
        unsafe {
            ScaleParams {
                effect,
                tech: sys::gs_effect_get_technique(effect, c"Draw".as_ptr()),
                image: sys::gs_effect_get_param_by_name(effect, c"image".as_ptr()),
                bres: sys::gs_effect_get_param_by_name(effect, c"base_dimension".as_ptr()),
                bres_i: sys::gs_effect_get_param_by_name(effect, c"base_dimension_i".as_ptr()),
            }
        }
    }
}

/// Scales `canvas` into `targets.scaled` as `render_output_texture` does.
///
/// # Safety
/// The graphics context is entered; `targets.scaled` is not null.
unsafe fn scale(canvas: *mut sys::gs_texture_t, targets: &Targets, params: &ScaleParams) {
    let (width, height) = targets.out;
    let base = targets.canvas;
    // SAFETY: the caller's contract.
    unsafe {
        if params.tech.is_null() || params.image.is_null() {
            return;
        }
        sys::gs_set_render_target(targets.scaled, std::ptr::null_mut());
        set_render_size(width, height);
        let vec2 = |x: f32, y: f32| sys::vec2 {
            __bindgen_anon_1: sys::vec2__bindgen_ty_1 { ptr: [x, y] },
        };
        if !params.bres.is_null() {
            sys::gs_effect_set_vec2(params.bres, &vec2(base.0 as f32, base.1 as f32));
        }
        if !params.bres_i.is_null() {
            sys::gs_effect_set_vec2(
                params.bres_i,
                &vec2(1.0 / base.0 as f32, 1.0 / base.1 as f32),
            );
        }
        sys::gs_effect_set_texture_srgb(params.image, canvas);
        sys::gs_enable_framebuffer_srgb(true);
        sys::gs_enable_blending(false);
        let passes = sys::gs_technique_begin(params.tech);
        for pass in 0..passes {
            sys::gs_technique_begin_pass(params.tech, pass);
            sys::gs_draw_sprite(canvas, 0, width, height);
            sys::gs_technique_end_pass(params.tech);
        }
        sys::gs_technique_end(params.tech);
        sys::gs_enable_blending(true);
        sys::gs_enable_framebuffer_srgb(false);
    }
}

/// One plane's pass, as `render_convert_plane` in `obs-video.c`.
///
/// # Safety
/// The graphics context is entered.
unsafe fn convert_plane(
    tech: *mut sys::gs_technique_t,
    target: *mut sys::gs_texture_t,
    size: (u32, u32),
) {
    // SAFETY: the caller's contract.
    unsafe {
        sys::gs_set_render_target(target, std::ptr::null_mut());
        set_render_size(size.0, size.1);
        let passes = sys::gs_technique_begin(tech);
        for pass in 0..passes {
            sys::gs_technique_begin_pass(tech, pass);
            sys::gs_draw(sys::GS_TRIS, 0, 3);
            sys::gs_technique_end_pass(tech);
        }
        sys::gs_technique_end(tech);
    }
}

/// Scales `canvas` if the output is scaled and converts it to NV12 in
/// `targets.y` and `targets.uv`, as libobs does for its outputs, leaving
/// OBS's render state as it found it: its render continues after the
/// callback.
///
/// # Safety
/// The graphics context is entered, inside OBS's render.
unsafe fn convert(
    converter: &Converter,
    canvas: *mut sys::gs_texture_t,
    targets: &Targets,
    color: &OutputColor,
    scale_type: sys::obs_scale_type,
    scale_cache: &mut Option<ScaleParams>,
) {
    let vec4 = |v: [f32; 4]| sys::vec4 {
        __bindgen_anon_1: sys::vec4__bindgen_ty_1 { ptr: v },
    };
    // SAFETY: the caller's contract; every pointer is one libobs returned
    // and this readback keeps alive.
    unsafe {
        let target = sys::gs_get_render_target();
        let zstencil = sys::gs_get_zstencil_target();
        let space = sys::gs_get_color_space();
        let cull = sys::gs_get_cull_mode();
        let srgb = sys::gs_framebuffer_srgb_enabled();
        sys::gs_viewport_push();
        sys::gs_projection_push();
        sys::gs_blend_state_push();
        sys::gs_enable_framebuffer_srgb(false);

        let mut source = canvas;
        if !targets.scaled.is_null() {
            let effect = scale_effect(scale_type, targets.canvas, targets.out);
            let params = match scale_cache {
                Some(cached) if cached.effect == effect => *cached,
                _ => {
                    let fresh = ScaleParams::lookup(effect);
                    *scale_cache = Some(fresh);
                    fresh
                }
            };
            scale(canvas, targets, &params);
            source = targets.scaled;
        }

        sys::gs_enable_blending(false);
        match targets.format {
            ReadbackFormat::I444 => {
                sys::gs_effect_set_texture(converter.image, source);
                sys::gs_effect_set_vec4(converter.color_vec0, &vec4(color.vecs[0]));
                convert_plane(converter.planar_y, targets.planes[0], targets.out);
                sys::gs_effect_set_texture(converter.image, source);
                sys::gs_effect_set_vec4(converter.color_vec1, &vec4(color.vecs[1]));
                convert_plane(converter.planar_u, targets.planes[1], targets.out);
                sys::gs_effect_set_texture(converter.image, source);
                sys::gs_effect_set_vec4(converter.color_vec2, &vec4(color.vecs[2]));
                convert_plane(converter.planar_v, targets.planes[2], targets.out);
            }
            ReadbackFormat::Nv12 => {
                sys::gs_effect_set_texture(converter.image, source);
                sys::gs_effect_set_vec4(converter.color_vec0, &vec4(color.vecs[0]));
                convert_plane(converter.nv12_y, targets.planes[0], targets.out);
                sys::gs_effect_set_texture(converter.image, source);
                sys::gs_effect_set_vec4(converter.color_vec1, &vec4(color.vecs[1]));
                sys::gs_effect_set_vec4(converter.color_vec2, &vec4(color.vecs[2]));
                sys::gs_effect_set_float(converter.width_i, 1.0 / targets.out.0 as f32);
                convert_plane(
                    converter.nv12_uv,
                    targets.planes[1],
                    (targets.out.0 / 2, targets.out.1 / 2),
                );
            }
            ReadbackFormat::Bgrx => {}
        }

        sys::gs_set_render_target_with_color_space(target, zstencil, space);
        sys::gs_blend_state_pop();
        sys::gs_projection_pop();
        sys::gs_viewport_pop();
        sys::gs_set_cull_mode(cull);
        sys::gs_enable_framebuffer_srgb(srgb);
    }
}

/// A set of stage surfaces for one frame, one per plane (unused slots null).
/// Created, staged and destroyed under the graphics context; mapped by the
/// mapper thread under it too.
struct Surface {
    planes: [*mut sys::gs_stagesurf_t; 3],
    busy: bool,
}

impl Surface {
    /// # Safety
    /// The graphics context is entered.
    unsafe fn create(format: ReadbackFormat, (w, h): (u32, u32)) -> Option<Surface> {
        // SAFETY: the caller's contract.
        unsafe {
            let planes = match format {
                ReadbackFormat::Bgrx => [
                    sys::gs_stagesurface_create(w, h, sys::GS_BGRA),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ],
                ReadbackFormat::Nv12 => [
                    sys::gs_stagesurface_create(w, h, sys::GS_R8),
                    sys::gs_stagesurface_create(w / 2, h / 2, sys::GS_R8G8),
                    std::ptr::null_mut(),
                ],
                ReadbackFormat::I444 => [
                    sys::gs_stagesurface_create(w, h, sys::GS_R8),
                    sys::gs_stagesurface_create(w, h, sys::GS_R8),
                    sys::gs_stagesurface_create(w, h, sys::GS_R8),
                ],
            };
            let surface = Surface {
                planes,
                busy: false,
            };
            if planes[..format.plane_count()].iter().any(|p| p.is_null()) {
                surface.destroy();
                return None;
            }
            Some(surface)
        }
    }

    /// # Safety
    /// The graphics context is entered and nothing stages or maps it, or
    /// will again.
    unsafe fn destroy(&self) {
        for plane in self.planes {
            if !plane.is_null() {
                // SAFETY: the caller's contract.
                unsafe { sys::gs_stagesurface_destroy(plane) };
            }
        }
    }
}

/// One staged frame waiting to be mapped.
struct Job {
    planes: [*mut sys::gs_stagesurf_t; 3],
    format: ReadbackFormat,
    size: (u32, u32),
    color: ColorParams,
    tick: u64,
    staged: u64,
}

#[derive(Default)]
struct Samples {
    /// Tick → frame copied out of the GPU.
    ready: Vec<u64>,
    /// Waiting to enter the graphics context.
    wait: Vec<u64>,
    /// Holding it: map, copy, unmap.
    held: Vec<u64>,
    /// Time the rendered callback took inside OBS's render.
    stage: Vec<u64>,
    /// Ticks skipped for lack of a surface or superseded before mapping.
    skipped: u32,
    /// Maps that failed.
    failed: u32,
    /// Ticks that could not be read back: the canvas not 8-bit BGRA, an
    /// odd output size, textures or surfaces that could not be made.
    unsupported: u32,
}

/// What was last staged, for the timing line.
#[derive(Clone, Copy, Default)]
struct Shape {
    format: Option<ReadbackFormat>,
    canvas: (u32, u32),
    out: (u32, u32),
}

#[derive(Default)]
struct State {
    /// `None` reads the canvas back as BGRX.
    converter: Option<Converter>,
    scale_cache: Option<ScaleParams>,
    targets: Option<Targets>,
    color: Option<OutputColor>,
    surfaces: Vec<Surface>,
    /// What `surfaces` were made for.
    surfaces_for: Option<(ReadbackFormat, (u32, u32))>,
    /// Surfaces of an earlier size, destroyed once no longer being read.
    retired: Vec<Surface>,
    next: usize,
    /// The tick last staged: the callback runs once per canvas mix.
    last_tick: u64,
    pending: VecDeque<Job>,
    samples: Samples,
    shape: Shape,
    unsupported_reason: Option<&'static str>,
    notified_unsupported: bool,
    stop: bool,
}

// SAFETY: the graphics pointers are only dereferenced by libobs, under the
// graphics context; the state itself is behind a mutex.
unsafe impl Send for State {}

impl State {
    fn release_surface(&mut self, job: &Job) {
        if let Some(surface) = self
            .surfaces
            .iter_mut()
            .chain(&mut self.retired)
            .find(|s| s.planes[0] == job.planes[0])
        {
            surface.busy = false;
        }
    }

    /// Keep a newer stage in flight until it has had its full GPU wait.
    /// Once multiple frames are due, map only the latest of them.
    fn next_due(&mut self, now: u64, map_after: u64) -> Result<Option<Job>, Duration> {
        let Some(first) = self.pending.front() else {
            return Ok(None);
        };
        let due = first.staged.saturating_add(map_after);
        if now < due {
            return Err(Duration::from_nanos(due - now));
        }
        while self
            .pending
            .get(1)
            .is_some_and(|job| job.staged.saturating_add(map_after) <= now)
        {
            let stale = self.pending.pop_front().expect("two pending stages");
            self.release_surface(&stale);
            self.samples.skipped += 1;
        }
        Ok(self.pending.pop_front())
    }

    fn free_surface(&self) -> Option<usize> {
        (0..self.surfaces.len())
            .map(|offset| (self.next + offset) % self.surfaces.len())
            .find(|&index| !self.surfaces[index].busy)
    }
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    /// BGRX frames' stamp.
    jfif: ColorParams,
    /// Request full-chroma I444 (4:4:4) conversion on the GPU even when OBS's
    /// global output format is NV12.
    full_chroma: bool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reads the main canvas back while it lives.
pub struct MainReadback {
    shared: Arc<Shared>,
    mapper: Option<JoinHandle<()>>,
    format: ReadbackFormat,
}

impl MainReadback {
    /// Starts staging every tick and maps each frame `map_after` after it
    /// was staged, copying each into `sink` on a thread of its own.
    /// Mapping at once can hold the graphics context while the GPU finishes
    /// the copy; waiting a little lets it finish first. `name` labels the
    /// timing lines it logs every minute.
    ///
    /// Reads NV12 (or full-chroma I444 when `full_chroma` is set or OBS's own
    /// output format is I444) at the output size if OBS's conversion effect
    /// loads, the canvas as BGRX otherwise; fails, saying why, if neither can
    /// work now: the canvas not 8-bit, an odd output size for NV12, or BGRX
    /// with the output scaled.
    pub fn start(
        name: &str,
        map_after: Duration,
        full_chroma: bool,
        mut sink: impl ReadbackSink,
    ) -> Result<Self, String> {
        let jfif = jfif_color().ok_or("no JFIF colour parameters")?;
        let mut info = sys::obs_video_info::default();
        // SAFETY: `info` is a valid out-pointer; entering graphics from any
        // thread is allowed, and the texture is only read while entered.
        let (canvas, converter) = unsafe {
            if !sys::obs_get_video_info(&mut info) {
                return Err("OBS has no video".into());
            }
            sys::obs_enter_graphics();
            let texture = sys::obs_get_main_texture();
            let canvas = if texture.is_null() {
                Err("OBS has not drawn the canvas yet")
            } else if sys::gs_texture_get_color_format(texture) != sys::GS_BGRA {
                Err(
                    "the canvas is not 8-bit (OBS uses 16-bit floats for HDR and 10-bit colour formats)",
                )
            } else {
                Ok((
                    sys::gs_texture_get_width(texture),
                    sys::gs_texture_get_height(texture),
                ))
            };
            let converter = canvas.is_ok().then(|| take_converter());
            sys::obs_leave_graphics();
            (canvas?, converter)
        };
        let out = (info.output_width, info.output_height);
        let want_i444 = full_chroma || info.output_format == sys::VIDEO_FORMAT_I444;
        let (converter, format) = match converter {
            Some(Ok(converter)) => {
                let format = if want_i444 && converter.supports_i444() {
                    ReadbackFormat::I444
                } else {
                    if want_i444 {
                        log(
                            Level::Warning,
                            &format!(
                                "{name}: OBS's format_conversion.effect lacks Planar_Y/U/V; using NV12"
                            ),
                        );
                    }
                    ReadbackFormat::Nv12
                };
                if format == ReadbackFormat::Nv12 && (out.0 % 2 != 0 || out.1 % 2 != 0) {
                    keep_converter(converter);
                    return Err(format!(
                        "the output size {}x{} is odd; NV12 needs an even width and height",
                        out.0, out.1
                    ));
                }
                (Some(converter), format)
            }
            Some(Err(why)) if canvas != out => {
                return Err(format!(
                    "{why}, and the {}x{} canvas is scaled to {}x{} for output; set Settings → Video → Output (Scaled) Resolution to the Base (Canvas) Resolution",
                    canvas.0, canvas.1, out.0, out.1
                ));
            }
            Some(Err(why)) => {
                log(
                    Level::Warning,
                    &format!("{name}: faster frame capture reads the canvas as BGRX: {why}"),
                );
                (None, ReadbackFormat::Bgrx)
            }
            None => (None, ReadbackFormat::Bgrx),
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                converter,
                ..State::default()
            }),
            wake: Condvar::new(),
            jfif,
            full_chroma,
        });
        let map_after = u64::try_from(map_after.as_nanos()).unwrap_or(u64::MAX);
        let mapper = {
            let shared = shared.clone();
            let name = name.to_owned();
            std::thread::Builder::new()
                .name("teleport-readback".into())
                .spawn(move || {
                    crate::guard("readback thread", (), || {
                        map_frames(&shared, map_after, &name, &mut sink);
                    });
                })
        };
        let mapper = match mapper {
            Ok(mapper) => mapper,
            Err(e) => {
                release(&shared);
                return Err(format!("its thread could not start: {e}"));
            }
        };
        // SAFETY: the pointer is the `Shared` this handle keeps alive until
        // `drop` has removed the callback.
        unsafe {
            sys::obs_add_main_rendered_callback(
                Some(on_rendered),
                Arc::as_ptr(&shared).cast_mut().cast(),
            );
        }
        Ok(MainReadback {
            shared,
            mapper: Some(mapper),
            format,
        })
    }

    /// What this readback hands its sink.
    pub fn format(&self) -> ReadbackFormat {
        self.format
    }
}

/// Destroys every graphics object of `shared` once nothing uses them,
/// keeping the converter for the next readback.
fn release(shared: &Shared) {
    let (surfaces, targets, converter) = {
        let mut state = shared.lock();
        let mut all = std::mem::take(&mut state.surfaces);
        all.append(&mut state.retired);
        (all, state.targets.take(), state.converter.take())
    };
    // SAFETY: nothing stages, maps or draws with these any more;
    // destroying needs the graphics context.
    unsafe {
        sys::obs_enter_graphics();
        for surface in surfaces {
            surface.destroy();
        }
        if let Some(targets) = targets {
            targets.destroy();
        }
        sys::obs_leave_graphics();
    }
    if let Some(converter) = converter {
        keep_converter(converter);
    }
}

impl Drop for MainReadback {
    fn drop(&mut self) {
        // SAFETY: the same pair as added. Removal takes the mutex OBS holds
        // while calling rendered callbacks, so none runs after this returns.
        unsafe {
            sys::obs_remove_main_rendered_callback(
                Some(on_rendered),
                Arc::as_ptr(&self.shared).cast_mut().cast(),
            );
        }
        self.shared.lock().stop = true;
        self.shared.wake.notify_all();
        if let Some(mapper) = self.mapper.take() {
            let _ = mapper.join();
        }
        release(&self.shared);
    }
}

/// OBS's rendered callback: on the graphics thread, inside its render, the
/// graphics context entered, once per canvas mix and tick.
unsafe extern "C" fn on_rendered(param: *mut c_void) {
    crate::guard("readback rendered callback", (), || {
        // SAFETY: `param` is the `Shared` registered in `start`, alive until
        // the callback is removed.
        let shared = unsafe { &*(param as *const Shared) };
        // SAFETY: as documented on this function.
        unsafe { stage(shared) };
    });
}

/// Stages one frame per tick, while the main texture is the render target:
/// the callback also runs for other canvases' mixes. With a converter the
/// canvas is scaled and converted first, so the frame is NV12 at the output
/// size; without, it is the canvas as BGRX.
unsafe fn stage(shared: &Shared) {
    let begin = crate::os_gettime_ns();
    // SAFETY: called with the graphics context entered (`on_rendered`).
    unsafe {
        let texture = sys::obs_get_main_texture();
        if texture.is_null() || sys::gs_get_render_target() != texture {
            return;
        }
        let tick = sys::obs_get_video_frame_time();
        let mut state = shared.lock();
        if state.stop || tick == state.last_tick {
            return;
        }
        state.last_tick = tick;
        state.retired.retain(|surface| {
            if surface.busy {
                return true;
            }
            surface.destroy();
            false
        });
        if sys::gs_texture_get_color_format(texture) != sys::GS_BGRA {
            state.samples.unsupported += 1;
            state.unsupported_reason = Some(
                "the canvas is no longer 8-bit (OBS uses 16-bit floats for HDR and 10-bit colour formats)",
            );
            drop(state);
            shared.wake.notify_one();
            return;
        }
        let canvas = (
            sys::gs_texture_get_width(texture),
            sys::gs_texture_get_height(texture),
        );
        // Not locked by libobs: a plain copy of the main canvas's settings,
        // replaced only by a video reset, which stops this thread first.
        let mut info = sys::obs_video_info::default();
        if !sys::obs_get_video_info(&mut info) {
            state.samples.unsupported += 1;
            return;
        }
        let (format, size, color) = if let Some(converter) = state.converter.as_ref() {
            let out = (info.output_width, info.output_height);
            let want_i444 = (shared.full_chroma || info.output_format == sys::VIDEO_FORMAT_I444)
                && converter.supports_i444();
            let format = if want_i444 {
                ReadbackFormat::I444
            } else {
                ReadbackFormat::Nv12
            };
            if out.0 == 0
                || out.1 == 0
                || (format == ReadbackFormat::Nv12 && (out.0 % 2 != 0 || out.1 % 2 != 0))
            {
                state.samples.unsupported += 1;
                state.unsupported_reason =
                    Some("the output size is odd; NV12 needs even dimensions");
                drop(state);
                shared.wake.notify_one();
                return;
            }
            let fresh = state.color.as_ref().is_some_and(|c| {
                c.space == info.colorspace && c.range == info.range && c.format == format
            });
            if !fresh {
                state.color = OutputColor::new(info.colorspace, info.range, format);
            }
            let Some(color) = state.color else {
                state.samples.unsupported += 1;
                return;
            };
            if state
                .targets
                .as_ref()
                .is_none_or(|t| t.format != format || t.canvas != canvas || t.out != out)
            {
                if let Some(old) = state.targets.take() {
                    old.destroy();
                }
                state.targets = Targets::create(format, canvas, out);
            }
            if state.targets.is_none() {
                state.samples.unsupported += 1;
                return;
            }
            (format, out, color.params)
        } else {
            let out = (info.output_width, info.output_height);
            if canvas != out {
                state.samples.unsupported += 1;
                state.unsupported_reason =
                    Some("the canvas is scaled while BGRX readback requires unscaled output");
                drop(state);
                shared.wake.notify_one();
                return;
            }
            (ReadbackFormat::Bgrx, canvas, shared.jfif)
        };
        if state.surfaces_for != Some((format, size)) || state.surfaces.is_empty() {
            let old = std::mem::take(&mut state.surfaces);
            state.retired.extend(old);
            state.surfaces_for = None;
            let mut surfaces = Vec::with_capacity(SURFACES);
            for _ in 0..SURFACES {
                match Surface::create(format, size) {
                    Some(surface) => surfaces.push(surface),
                    None => break,
                }
            }
            if surfaces.len() < SURFACES {
                for surface in surfaces {
                    surface.destroy();
                }
                state.samples.unsupported += 1;
                return;
            }
            state.surfaces = surfaces;
            state.surfaces_for = Some((format, size));
            state.next = 0;
        }
        let Some(i) = state.free_surface() else {
            state.samples.skipped += 1;
            return;
        };
        let planes = state.surfaces[i].planes;
        let State {
            converter,
            scale_cache,
            targets,
            color: output_color,
            ..
        } = &mut *state;
        match (converter, targets, output_color) {
            (Some(converter), Some(targets), Some(output)) => {
                convert(
                    converter,
                    texture,
                    targets,
                    output,
                    info.scale_type,
                    scale_cache,
                );
                for p in 0..targets.format.plane_count() {
                    sys::gs_stage_texture(planes[p], targets.planes[p]);
                }
            }
            _ => sys::gs_stage_texture(planes[0], texture),
        }
        state.surfaces[i].busy = true;
        state.next = (i + 1) % SURFACES;
        state.shape = Shape {
            format: Some(format),
            canvas,
            out: size,
        };
        let staged = crate::os_gettime_ns();
        state.pending.push_back(Job {
            planes,
            format,
            size,
            color,
            tick,
            staged,
        });
        state.samples.stage.push(staged - begin);
    }
    shared.wake.notify_one();
}

/// Adapts the wait before mapping a staged surface when the GPU stalls
/// `gs_stagesurface_map`, then returns to the user's configured floor once
/// mapping is fast again.
struct AdaptiveWait {
    floor_ns: u64,
    ceiling_ns: u64,
    current_ns: u64,
    slow_streak: u32,
    fast_streak: u32,
    /// The last map was slow.
    last_slow: bool,
}

impl AdaptiveWait {
    const SLOW_HELD_NS: u64 = 4_000_000;
    const FAST_HELD_NS: u64 = 2_500_000;
    const STEP_UP_NS: u64 = 500_000;
    const STEP_DOWN_NS: u64 = 250_000;
    const MAX_EXTRA_NS: u64 = 4_000_000;
    const SLOW_TRIGGER: u32 = 5;
    const FAST_TRIGGER: u32 = 30;

    fn new(base_ns: u64) -> Self {
        Self {
            floor_ns: base_ns,
            ceiling_ns: base_ns.saturating_add(Self::MAX_EXTRA_NS),
            current_ns: base_ns,
            slow_streak: 0,
            fast_streak: 0,
            last_slow: false,
        }
    }

    fn wait_ns(&self) -> u64 {
        self.current_ns
    }

    /// Whether waiting longer may still cure the stall under way: the last
    /// map was slow too (so the wait is climbing) and it is below its
    /// ceiling.
    fn curing(&self) -> bool {
        self.last_slow && self.current_ns < self.ceiling_ns
    }

    fn record(&mut self, held_ns: u64) {
        self.last_slow = held_ns > Self::SLOW_HELD_NS;
        if held_ns > Self::SLOW_HELD_NS {
            self.fast_streak = 0;
            self.slow_streak += 1;
            if self.slow_streak >= Self::SLOW_TRIGGER {
                self.current_ns = self
                    .current_ns
                    .saturating_add(Self::STEP_UP_NS)
                    .min(self.ceiling_ns);
                self.slow_streak = 0;
            }
        } else {
            self.slow_streak = 0;
            if held_ns <= Self::FAST_HELD_NS && self.current_ns > self.floor_ns {
                self.fast_streak += 1;
                if self.fast_streak >= Self::FAST_TRIGGER {
                    self.current_ns = self
                        .current_ns
                        .saturating_sub(Self::STEP_DOWN_NS)
                        .max(self.floor_ns);
                    self.fast_streak = 0;
                }
            } else {
                self.fast_streak = 0;
            }
        }
    }
}

/// Why a readback gave up on its own: [`ReadbackSink::unsupported`] gets
/// this reason, and the program sender keeps OBS's raw output from then on.
pub const READBACK_STALLED: &str =
    "the GPU kept the read-back waiting with OBS's graphics context held";

/// Gives up on the readback when the GPU keeps mapping waiting with the
/// graphics context held, which keeps OBS's render waiting too: at
/// [`StallGuard::GIVE_UP_STALLS`] maps held over
/// [`StallGuard::STALL_HELD_NS`] within the last [`StallGuard::WINDOW`]
/// frames, or [`StallGuard::GIVE_UP_FAILED`] failed maps in a row.
/// [`AdaptiveWait`] tries waiting longer first: a stall that follows a slow
/// map while the wait is below its ceiling does not count. Stalls it cannot
/// cure count: those at its ceiling, and intermittent ones (after a fast
/// map) it never reacts to. A stall the wait can cure so costs one count
/// whatever its length, and a GPU that cannot keep up even at the ceiling
/// gives up within about a second (the wait climbs to it in 0.7 s at 60 fps).
struct StallGuard {
    recent: VecDeque<bool>,
    stalls: u32,
    failed_in_row: u32,
}

impl StallGuard {
    /// A third of a 60 fps frame with the context held: OBS's render (and
    /// so every output) waits about as long.
    const STALL_HELD_NS: u64 = 6_000_000;
    /// Two seconds at 60 fps.
    const WINDOW: usize = 120;
    /// One stall in ten frames.
    const GIVE_UP_STALLS: u32 = 12;
    const GIVE_UP_FAILED: u32 = 3;

    fn new() -> Self {
        Self {
            recent: VecDeque::with_capacity(Self::WINDOW),
            stalls: 0,
            failed_in_row: 0,
        }
    }

    /// Records one map: how long the context was held, or `None` if the
    /// map failed, given the wait as it was for this map (before it
    /// records the map). Returns whether to give up.
    fn record(&mut self, held_ns: Option<u64>, wait: &AdaptiveWait) -> bool {
        let Some(held) = held_ns else {
            self.failed_in_row += 1;
            return self.failed_in_row >= Self::GIVE_UP_FAILED;
        };
        self.failed_in_row = 0;
        let stalled = held > Self::STALL_HELD_NS && !wait.curing();
        if self.recent.len() == Self::WINDOW && self.recent.pop_front() == Some(true) {
            self.stalls -= 1;
        }
        self.recent.push_back(stalled);
        self.stalls += u32::from(stalled);
        self.stalls >= Self::GIVE_UP_STALLS
    }
}

/// The mapper thread: maps each staged frame once it is due, copies it out
/// and hands it over, logging the timings every minute.
fn map_frames(shared: &Shared, map_after: u64, name: &str, sink: &mut dyn ReadbackSink) {
    let mut report = Report::new();
    let mut adaptive = AdaptiveWait::new(map_after);
    let mut guard = StallGuard::new();
    loop {
        let job = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    drop(state);
                    report.log(name, shared, true);
                    return;
                }
                if let Some(reason) = state.unsupported_reason
                    && !state.notified_unsupported
                {
                    state.notified_unsupported = true;
                    drop(state);
                    sink.unsupported(reason);
                    state = shared.lock();
                    continue;
                }
                let wait = match state.next_due(crate::os_gettime_ns(), adaptive.wait_ns()) {
                    Ok(Some(job)) => break Some(job),
                    Ok(None) => Duration::from_secs(1),
                    Err(wait) => wait,
                };
                state = shared
                    .wake
                    .wait_timeout(state, wait)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                // Idle (no receiver takes video, or OBS stalled): still
                // report on time.
                if state.pending.is_empty() && report.due() {
                    break None;
                }
            }
        };
        let Some(job) = job else {
            report.log(name, shared, false);
            continue;
        };
        let shape = job.format.planes(job.size.0, job.size.1);
        // Asked for before entering graphics, so nothing of the sink's runs
        // while OBS cannot render. A buffer too small is skipped like `None`.
        let target = sink
            .buffer(job.format, job.size.0, job.size.1)
            .filter(|planes| {
                planes.iter().zip(shape).all(|(plane, (row, rows))| {
                    rows == 0
                        || (plane.linesize >= row
                            && plane.data.len() >= plane.linesize * (rows - 1) + row)
                })
            });
        let asked = crate::os_gettime_ns();
        // SAFETY: the surfaces stay alive while `busy` (destroyed only by
        // the callback once cleared, or once this thread ended), and are
        // not staged again until then. Mapping needs the graphics context;
        // no lock of ours is held while entering it. Each destination
        // holds its rows, checked above.
        let mapped = target.map(|mut planes| unsafe {
            sys::obs_enter_graphics();
            let entered = crate::os_gettime_ns();
            let mut ok = true;
            for ((surface, plane), (row, rows)) in
                job.planes.iter().zip(planes.iter_mut()).zip(shape)
            {
                if rows == 0 {
                    continue;
                }
                let (mut data, mut linesize) = (std::ptr::null_mut(), 0u32);
                ok = sys::gs_stagesurface_map(*surface, &mut data, &mut linesize);
                if !ok {
                    break;
                }
                copy_rows(data, linesize as usize, plane, row, rows);
                sys::gs_stagesurface_unmap(*surface);
            }
            sys::obs_leave_graphics();
            (entered, ok)
        });
        let done = crate::os_gettime_ns();
        {
            let mut state = shared.lock();
            state.release_surface(&job);
            let samples = &mut state.samples;
            let give_up = match mapped {
                Some((entered, true)) => {
                    let held = done - entered;
                    let give_up = guard.record(Some(held), &adaptive);
                    adaptive.record(held);
                    samples.ready.push(done.saturating_sub(job.tick));
                    samples.wait.push(entered - asked);
                    samples.held.push(held);
                    give_up
                }
                Some((_, false)) => {
                    samples.failed += 1;
                    guard.record(None, &adaptive)
                }
                None => false,
            };
            if give_up && state.unsupported_reason.is_none() {
                state.unsupported_reason = Some(READBACK_STALLED);
            }
        }
        if let Some((_, true)) = mapped {
            sink.filled(job.tick, &job.color);
        }
        if report.due() {
            report.log(name, shared, false);
        }
    }
}

/// Copies `rows` rows of `row` bytes from a mapped surface into `plane`.
///
/// # Safety
/// `data` holds `rows` rows `linesize` apart, each at least `row` bytes;
/// `plane` holds them too (checked by the caller).
unsafe fn copy_rows(
    data: *const u8,
    linesize: usize,
    plane: &mut ReadbackPlane<'_>,
    row: usize,
    rows: usize,
) {
    let (dst, pitch) = (plane.data.as_mut_ptr(), plane.linesize);
    // SAFETY: the caller's contract.
    unsafe {
        if linesize == row && pitch == row {
            std::ptr::copy_nonoverlapping(data, dst, row * rows);
        } else {
            for y in 0..rows {
                std::ptr::copy_nonoverlapping(data.add(y * linesize), dst.add(y * pitch), row);
            }
        }
    }
}

/// The once-a-minute timing line, with OBS's own render health beside it.
struct Report {
    since: u64,
    lagged: u32,
}

impl Report {
    fn new() -> Self {
        Report {
            since: crate::os_gettime_ns(),
            // SAFETY: no preconditions.
            lagged: unsafe { sys::obs_get_lagged_frames() },
        }
    }

    fn due(&self) -> bool {
        crate::os_gettime_ns().saturating_sub(self.since) >= REPORT_EVERY_NS
    }

    fn log(&mut self, name: &str, shared: &Shared, last: bool) {
        let (samples, shape) = {
            let mut state = shared.lock();
            (std::mem::take(&mut state.samples), state.shape)
        };
        let now = crate::os_gettime_ns();
        // SAFETY: no preconditions.
        let (lagged, render) = unsafe {
            (
                sys::obs_get_lagged_frames(),
                sys::obs_get_average_frame_time_ns(),
            )
        };
        let seconds = now.saturating_sub(self.since) as f64 / 1e9;
        let what = match shape.format {
            Some(fmt @ (ReadbackFormat::Nv12 | ReadbackFormat::I444))
                if shape.canvas != shape.out =>
            {
                format!(
                    "{} from the GPU, scaled from {}x{}",
                    fmt.name(),
                    shape.canvas.0,
                    shape.canvas.1
                )
            }
            Some(fmt @ (ReadbackFormat::Nv12 | ReadbackFormat::I444)) => {
                format!("{} from the GPU", fmt.name())
            }
            Some(format @ ReadbackFormat::Bgrx) => format.name().to_owned(),
            None => "none".to_owned(),
        };
        let line = format!(
            "{name}: faster frame capture{}, {seconds:.0} s: {} frames of {}x{} read back ({what}); \
             tick to frame in memory {}; waiting for graphics {}; graphics held {}; \
             staging in OBS's render {}; {} ticks skipped (reader behind), {} failed maps, \
             {} unsupported; OBS renders in {:.2} ms on average, {} frames lagged",
            if last { " (stopped)" } else { "" },
            samples.ready.len(),
            shape.out.0,
            shape.out.1,
            spread(samples.ready),
            spread(samples.wait),
            spread(samples.held),
            spread(samples.stage),
            samples.skipped,
            samples.failed,
            samples.unsupported,
            render as f64 / 1e6,
            lagged.wrapping_sub(self.lagged),
        );
        log(Level::Info, &line);
        self.since = now;
        self.lagged = lagged;
    }
}

/// "p50 / p95 / max ms" of `ns`.
fn spread(mut ns: Vec<u64>) -> String {
    if ns.is_empty() {
        return "n/a".into();
    }
    ns.sort_unstable();
    let at = |q: usize| ns[(ns.len() * q / 100).min(ns.len() - 1)] as f64 / 1e6;
    format!(
        "p50 {:.1} / p95 {:.1} / max {:.1} ms",
        at(50),
        at(95),
        ns[ns.len() - 1] as f64 / 1e6
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapper_releases_only_superseded_surfaces_and_respects_the_gpu_wait() {
        let mut state = State::default();
        for tick in [10, 20, 30] {
            // Opaque identifiers used only for equality, never dereferenced.
            let planes = [
                std::ptr::without_provenance_mut(tick as usize),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ];
            let surface = Surface { planes, busy: true };
            if tick == 10 {
                state.retired.push(surface);
            } else {
                state.surfaces.push(surface);
            }
            state.pending.push_back(Job {
                planes,
                tick,
                staged: tick,
                format: ReadbackFormat::Bgrx,
                size: (2, 2),
                color: ColorParams {
                    matrix: [0.; 16],
                    range_min: [0.; 3],
                    range_max: [1.; 3],
                    full_range: true,
                },
            });
        }
        assert!(matches!(state.next_due(12, 5), Err(wait) if wait == Duration::from_nanos(3)));
        let job = state.next_due(30, 5).unwrap().unwrap();
        assert_eq!(job.tick, 20);
        assert!(!state.retired[0].busy);
        assert_eq!(state.samples.skipped, 1);
        assert_eq!(state.free_surface(), None);
        state.release_surface(&job);
        state.next = 1;
        assert_eq!(state.free_surface(), Some(0));
        assert_eq!(state.next_due(35, 5).unwrap().unwrap().tick, 30);
        assert!(state.next_due(36, 5).unwrap().is_none());
    }

    #[test]
    fn adaptive_wait_backs_off_on_repeated_gpu_stalls_and_recovers() {
        let ms = 1_000_000;
        let mut wait = AdaptiveWait::new(2 * ms);
        assert_eq!(wait.wait_ns(), 2 * ms);
        // Normal map/copy times (~1.5 ms) and isolated stalls do not move it.
        for _ in 0..20 {
            wait.record(2 * ms);
        }
        for _ in 0..4 {
            wait.record(5 * ms);
        }
        wait.record(1_500_000);
        assert_eq!(wait.wait_ns(), 2 * ms);
        // Five consecutive heavy stalls step up by 0.5 ms.
        for _ in 0..5 {
            wait.record(5 * ms);
        }
        assert_eq!(wait.wait_ns(), 2_500_000);
        // Steady normal maps return down to the configured floor, never below it.
        for _ in 0..60 {
            wait.record(1_500_000);
        }
        assert_eq!(wait.wait_ns(), 2 * ms);
        // Ceiling caps runaway growth.
        for _ in 0..100 {
            wait.record(6 * ms);
        }
        assert_eq!(wait.wait_ns(), 6 * ms);
    }

    /// A GPU that finishes each frame 10 ms after staging, with a 2 ms
    /// configured wait: maps first hold the context 8 ms, but AdaptiveWait
    /// can wait up to 6 ms, after which they hold it 4 ms and are healthy.
    /// The guard must leave AdaptiveWait room to cure that ("tries waiting
    /// longer first"), not give up before it has had a chance.
    #[test]
    fn stall_guard_lets_adaptive_wait_cure_a_stall_it_can_cure() {
        let ms = 1_000_000;
        let gpu_done = 10 * ms;
        let mut adaptive = AdaptiveWait::new(2 * ms);
        let mut guard = StallGuard::new();
        for frame in 0..600 {
            let held = gpu_done.saturating_sub(adaptive.wait_ns());
            let gave_up = guard.record(Some(held), &adaptive);
            adaptive.record(held);
            assert!(
                !gave_up,
                "gave up at frame {frame} with the wait at {} ms of a {} ms ceiling",
                adaptive.wait_ns() as f64 / ms as f64,
                adaptive.ceiling_ns / ms
            );
        }
        assert!(gpu_done - adaptive.wait_ns() <= StallGuard::STALL_HELD_NS);
    }

    /// Feeds maps that would hold the context `gpu(frame)` ns without any
    /// wait to a guard and a wait set to 2 ms, as the mapper does; returns
    /// the frame the guard gave up at.
    fn stall_guard_gives_up_at(frames: usize, gpu: impl Fn(usize) -> u64) -> Option<usize> {
        let mut adaptive = AdaptiveWait::new(2_000_000);
        let mut guard = StallGuard::new();
        (0..frames).position(|i| {
            // A map within a millisecond of the GPU finishing holds 1 ms.
            let held = gpu(i).saturating_sub(adaptive.wait_ns()).max(1_000_000);
            let gave_up = guard.record(Some(held), &adaptive);
            adaptive.record(held);
            gave_up
        })
    }

    #[test]
    fn stall_guard_gives_up_on_repeated_stalls_or_failed_maps_only() {
        let ms = 1_000_000;
        let wait = AdaptiveWait::new(2 * ms);
        let mut guard = StallGuard::new();
        // Normal maps, and a stall every 20 frames for minutes: keep going.
        for i in 0..2_000 {
            let held = if i % 20 == 0 { 9 * ms } else { ms / 2 };
            assert!(!guard.record(Some(held), &wait), "gave up at frame {i}");
        }
        // Two failed maps in a row, then a good one: keep going.
        assert!(!guard.record(None, &wait));
        assert!(!guard.record(None, &wait));
        assert!(!guard.record(Some(ms), &wait));
        // One stall in ten frames within two seconds: give up.
        let gave_up = stall_guard_gives_up_at(120, |i| if i % 10 == 0 { 9 * ms } else { ms });
        assert_eq!(gave_up, Some(110));
        // Four stalls in every five frames: the wait never climbs (it
        // needs five slow maps in a row), so they count.
        let gave_up = stall_guard_gives_up_at(120, |i| if i % 5 < 4 { 20 * ms } else { ms });
        assert_eq!(gave_up, Some(55));
        // Three failed maps in a row: give up.
        let mut guard = StallGuard::new();
        assert!(!guard.record(None, &wait));
        assert!(!guard.record(None, &wait));
        assert!(guard.record(None, &wait));
    }

    #[test]
    fn stall_guard_rides_out_a_burst_and_gives_up_on_a_gpu_that_cannot_keep_up() {
        let ms = 1_000_000;
        // Half a second of maps held 30 ms (a scene switch, a game
        // starting), then normal ones: keep going.
        let burst = |i| {
            if (100..130).contains(&i) {
                32 * ms
            } else {
                2 * ms
            }
        };
        assert_eq!(stall_guard_gives_up_at(3_600, burst), None);
        // Bursts like it every ten seconds: keep going.
        let bursts = |i| if i % 600 < 30 { 32 * ms } else { 2 * ms };
        assert_eq!(stall_guard_gives_up_at(3_600, bursts), None);
        // A GPU that needs 20 ms a frame, more than the wait can cover:
        // give up once the wait reaches its ceiling, within a second.
        let gave_up = stall_guard_gives_up_at(3_600, |_| 20 * ms);
        assert!(gave_up.is_some_and(|i| i < 60), "{gave_up:?}");
    }

    #[test]
    fn readback_format_planes_match_bgrx_nv12_and_i444_layouts() {
        assert_eq!(
            ReadbackFormat::Bgrx.planes(2560, 1440),
            [(2560 * 4, 1440), (0, 0), (0, 0)]
        );
        assert_eq!(
            ReadbackFormat::Nv12.planes(2560, 1440),
            [(2560, 1440), (2560, 720), (0, 0)]
        );
        assert_eq!(
            ReadbackFormat::I444.planes(2560, 1440),
            [(2560, 1440), (2560, 1440), (2560, 1440)]
        );
        assert_eq!(ReadbackFormat::Bgrx.plane_count(), 1);
        assert_eq!(ReadbackFormat::Nv12.plane_count(), 2);
        assert_eq!(ReadbackFormat::I444.plane_count(), 3);
    }
}

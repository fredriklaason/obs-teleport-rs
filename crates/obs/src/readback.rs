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
//! The frame is the canvas itself: 8-bit BGRA at the base resolution,
//! alpha ignored (OBS clears to transparent black and its own
//! outputs drop alpha too), in the canvas's SDR colour.
//!
//! Locking: the graphics thread calls the rendered callback holding the
//! graphics context and OBS's `draw_callbacks_mutex`, and takes our state
//! lock inside them. So no thread may hold the state lock while entering
//! graphics or (un)registering the callback.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use obs_sys as sys;

use crate::{ColorParams, Level, VideoFormat, log};

/// Stage surfaces in rotation: one being mapped, one staged, one spare.
const SURFACES: usize = 3;
/// How often the timings are logged.
const REPORT_EVERY_NS: u64 = 60_000_000_000;

/// Where frames read back go. For each frame the mapper thread asks for a
/// buffer before entering the graphics context, copies the frame into it
/// while holding the context, and reports it filled once it has left, so a
/// frame costs one copy and none of the sink's code runs while OBS cannot
/// render.
pub trait ReadbackSink: Send + 'static {
    /// Room for a `width`×`height` frame of packed BGRX (the fourth byte is
    /// undefined): the buffer and its linesize, at least `width * 4`. `None`
    /// skips the frame.
    fn buffer(&mut self, width: u32, height: u32) -> Option<(&mut [u8], usize)>;

    /// The buffer last handed out holds the frame rendered for `timestamp`,
    /// as a raw output would stamp it.
    fn filled(&mut self, timestamp: u64);
}

/// The colour a sender states for these frames when it codes them as JFIF
/// JPEGs (BT.601, full range): the matrix their YCbCr is made with.
pub fn jfif_color() -> Option<ColorParams> {
    ColorParams::for_format(sys::VIDEO_CS_601, sys::VIDEO_RANGE_FULL, VideoFormat::I420)
}

/// The main texture's size, if it has been drawn and is 8-bit BGRA, the
/// only kind read back; otherwise why not.
pub fn main_texture_size() -> Result<(u32, u32), &'static str> {
    // SAFETY: entering graphics from any thread is allowed; the texture is
    // only read while entered, and OBS replaces it only on a video reset,
    // which also enters graphics.
    unsafe {
        sys::obs_enter_graphics();
        let texture = sys::obs_get_main_texture();
        let result = if texture.is_null() {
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
        sys::obs_leave_graphics();
        result
    }
}

/// A stage surface. Created, staged and destroyed under the graphics
/// context; mapped by the mapper thread under it too.
struct Surface {
    ptr: *mut sys::gs_stagesurf_t,
    busy: bool,
}

/// One staged frame waiting to be mapped.
struct Job {
    surface: *mut sys::gs_stagesurf_t,
    size: (u32, u32),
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
    /// Ticks not staged because every surface was still being read.
    skipped: u32,
    /// Maps that failed.
    failed: u32,
    /// Ticks whose canvas was not 8-bit BGRA.
    unsupported: u32,
}

#[derive(Default)]
struct State {
    surfaces: Vec<Surface>,
    size: (u32, u32),
    /// Surfaces of an earlier size, destroyed once no longer being read.
    retired: Vec<Surface>,
    next: usize,
    /// The tick last staged: the callback runs once per canvas mix.
    last_tick: u64,
    pending: VecDeque<Job>,
    samples: Samples,
    stop: bool,
}

// SAFETY: the surface pointers are only dereferenced by libobs, under the
// graphics context; the state itself is behind a mutex.
unsafe impl Send for State {}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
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
}

impl MainReadback {
    /// Starts staging every tick and maps each frame `map_after` after it
    /// was staged, copying each into `sink` on a thread of its own.
    /// Mapping at once can hold the graphics context while the GPU finishes
    /// the copy; waiting a little lets it finish first. `name` labels the
    /// timing lines it logs every minute.
    pub fn start(name: &str, map_after: Duration, mut sink: impl ReadbackSink) -> Option<Self> {
        let shared = Arc::new(Shared::default());
        let map_after = u64::try_from(map_after.as_nanos()).unwrap_or(u64::MAX);
        let name = name.to_owned();
        let mapper = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("teleport-readback".into())
                .spawn(move || {
                    crate::guard("readback thread", (), || {
                        map_frames(&shared, map_after, &name, &mut sink);
                    });
                })
                .ok()?
        };
        // SAFETY: the pointer is the `Shared` this handle keeps alive until
        // `drop` has removed the callback.
        unsafe {
            sys::obs_add_main_rendered_callback(
                Some(on_rendered),
                Arc::as_ptr(&shared).cast_mut().cast(),
            );
        }
        Some(MainReadback {
            shared,
            mapper: Some(mapper),
        })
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
        let surfaces: Vec<Surface> = {
            let mut state = self.shared.lock();
            let mut all = std::mem::take(&mut state.surfaces);
            all.append(&mut state.retired);
            all
        };
        // SAFETY: nothing stages or maps these any more; destroying needs
        // the graphics context.
        unsafe {
            sys::obs_enter_graphics();
            for surface in surfaces {
                sys::gs_stagesurface_destroy(surface.ptr);
            }
            sys::obs_leave_graphics();
        }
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

/// Stages the main texture once per tick, while it is the render target:
/// the callback also runs for other canvases' mixes.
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
            sys::gs_stagesurface_destroy(surface.ptr);
            false
        });
        if sys::gs_texture_get_color_format(texture) != sys::GS_BGRA {
            state.samples.unsupported += 1;
            return;
        }
        let size = (
            sys::gs_texture_get_width(texture),
            sys::gs_texture_get_height(texture),
        );
        if size != state.size || state.surfaces.is_empty() {
            let old = std::mem::take(&mut state.surfaces);
            state.retired.extend(old);
            let mut surfaces = Vec::with_capacity(SURFACES);
            for _ in 0..SURFACES {
                let ptr = sys::gs_stagesurface_create(size.0, size.1, sys::GS_BGRA);
                if ptr.is_null() {
                    break;
                }
                surfaces.push(Surface { ptr, busy: false });
            }
            if surfaces.len() < SURFACES {
                for surface in surfaces {
                    sys::gs_stagesurface_destroy(surface.ptr);
                }
                state.samples.unsupported += 1;
                return;
            }
            state.surfaces = surfaces;
            state.size = size;
            state.next = 0;
        }
        let i = state.next;
        if state.surfaces[i].busy {
            state.samples.skipped += 1;
            return;
        }
        let surface = state.surfaces[i].ptr;
        sys::gs_stage_texture(surface, texture);
        state.surfaces[i].busy = true;
        state.next = (i + 1) % SURFACES;
        let staged = crate::os_gettime_ns();
        state.pending.push_back(Job {
            surface,
            size,
            tick,
            staged,
        });
        state.samples.stage.push(staged - begin);
    }
    shared.wake.notify_one();
}

/// The mapper thread: maps each staged frame once it is due, copies it out
/// and hands it over, logging the timings every minute.
fn map_frames(shared: &Shared, map_after: u64, name: &str, sink: &mut dyn ReadbackSink) {
    let mut report = Report::new();
    loop {
        let job = {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    drop(state);
                    report.log(name, shared, true);
                    return;
                }
                if let Some(job) = state.pending.pop_front() {
                    break Some(job);
                }
                state = shared
                    .wake
                    .wait_timeout(state, Duration::from_secs(1))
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
        let due = job.staged.saturating_add(map_after);
        let now = crate::os_gettime_ns();
        if now < due {
            std::thread::sleep(Duration::from_nanos(due - now));
        }
        let (w, h) = (job.size.0 as usize, job.size.1 as usize);
        let row = w * 4;
        // Asked for before entering graphics, so nothing of the sink's runs
        // while OBS cannot render. A buffer too small is skipped like `None`.
        let target = sink
            .buffer(job.size.0, job.size.1)
            .filter(|(dst, pitch)| *pitch >= row && dst.len() >= pitch * (h - 1) + row);
        let asked = crate::os_gettime_ns();
        // SAFETY: the surface stays alive while `busy` (destroyed only by
        // the callback once cleared, or by `drop` after this thread ended),
        // and is not staged again until then. Mapping needs the graphics
        // context; no lock of ours is held while entering it. `dst` holds
        // `h` rows `pitch` apart, checked above.
        let mapped = target.map(|(dst, pitch)| unsafe {
            sys::obs_enter_graphics();
            let entered = crate::os_gettime_ns();
            let (mut data, mut linesize) = (std::ptr::null_mut(), 0u32);
            let ok = sys::gs_stagesurface_map(job.surface, &mut data, &mut linesize);
            if ok {
                let linesize = linesize as usize;
                if linesize == row && pitch == row {
                    std::ptr::copy_nonoverlapping(data, dst.as_mut_ptr(), row * h);
                } else {
                    for y in 0..h {
                        std::ptr::copy_nonoverlapping(
                            data.add(y * linesize),
                            dst.as_mut_ptr().add(y * pitch),
                            row,
                        );
                    }
                }
                sys::gs_stagesurface_unmap(job.surface);
            }
            sys::obs_leave_graphics();
            (entered, ok)
        });
        let done = crate::os_gettime_ns();
        {
            let mut state = shared.lock();
            let State {
                surfaces, retired, ..
            } = &mut *state;
            if let Some(surface) = surfaces
                .iter_mut()
                .chain(retired.iter_mut())
                .find(|s| s.ptr == job.surface)
            {
                surface.busy = false;
            }
            let samples = &mut state.samples;
            match mapped {
                Some((entered, true)) => {
                    samples.ready.push(done.saturating_sub(job.tick));
                    samples.wait.push(entered - asked);
                    samples.held.push(done - entered);
                }
                Some((_, false)) => samples.failed += 1,
                None => {}
            }
        }
        if let Some((_, true)) = mapped {
            sink.filled(job.tick);
        }
        if report.due() {
            report.log(name, shared, false);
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
        let (samples, size) = {
            let mut state = shared.lock();
            (std::mem::take(&mut state.samples), state.size)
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
        let line = format!(
            "{name}: faster frame capture{}, {seconds:.0} s: {} frames of {}x{} read back; \
             tick to frame in memory {}; waiting for graphics {}; graphics held {}; \
             staging in OBS's render {}; {} ticks skipped (reader behind), {} failed maps, \
             {} unsupported; OBS renders in {:.2} ms on average, {} frames lagged",
            if last { " (stopped)" } else { "" },
            samples.ready.len(),
            size.0,
            size.1,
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

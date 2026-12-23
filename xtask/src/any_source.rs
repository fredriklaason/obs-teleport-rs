//! Smoke test of "Teleport RS (Any Source)": a scene with the filter must
//! send its picture, under the scene's name, to every receiver that comes.

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine::media::{FrameRef, PixelFormat, Plane};
use engine::proto::{Codec, ColorInfo, Transfer};
use engine::{
    AudioFrame, FrameSink, Receiver, ReceiverConfig, Sender, SenderConfig, Status, Target,
};
use libloading::Library;

use super::{Api, func};

const NAME: &str = "  Teleport RS (Any Source) on a scene";
/// The size of the canvas and of the picture, which the scene shows moved
/// half its width to the right: the left half stays empty.
const W: usize = 320;
const H: usize = 180;
const LUMA: u8 = 180;
/// The picture's green, from its luma and chroma.
const GREEN: u8 = 177;
/// Frames that show the filter streams, not just that one got through.
const FRAMES: usize = 20;

#[derive(Default)]
struct Seen {
    /// Frames with the scene's picture, and any others.
    right: usize,
    wrong: usize,
    /// How many of the right ones carry alpha.
    alpha: usize,
    last: String,
    sender: String,
}

#[derive(Default)]
struct Sink(Mutex<Seen>);

impl FrameSink for Sink {
    fn video(&self, frame: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {
        let (format, plane) = (frame.format(), &frame.planes()[0]);
        let alpha = format.has_alpha();
        // Only BGRA carries alpha here; without it, luma or packed BGRX.
        let packed = matches!(
            format,
            PixelFormat::Bgra | PixelFormat::BgrxJfif | PixelFormat::Bgrx
        );
        let at = |x: usize| {
            let row = &plane.data[plane.linesize * (H / 2)..];
            if packed {
                (row[x * 4 + 1], row[x * 4 + 3])
            } else {
                (row[x], 255)
            }
        };
        let mut seen = self.0.lock().unwrap();
        let size = (frame.width() as usize, frame.height() as usize);
        if size != (W, H) {
            seen.wrong += 1;
            seen.last = format!("{format:?} {size:?}");
            return;
        }
        let (empty, picture) = (at(W / 4), at(W * 3 / 4));
        seen.last = format!("{format:?}, empty {empty:?}, picture {picture:?}");
        let level = if packed { GREEN } else { LUMA };
        let shown = picture.0.abs_diff(level) <= 4 && picture.1 >= 250;
        let clear = if alpha { empty.1 <= 5 } else { empty.0 <= 20 };
        if shown && clear {
            seen.right += 1;
            seen.alpha += usize::from(alpha);
        } else {
            seen.wrong += 1;
        }
    }
    fn audio(&self, _: &AudioFrame<'_>) {}
    fn clear(&self) {}
    fn status(&self, status: &Status) {
        if let Status::Connected { sender, .. } = status {
            self.0.lock().unwrap().sender = sender.clone();
        }
    }
}

impl Sink {
    /// Waits for [`FRAMES`] more frames of the picture from a sender named
    /// `<name> (<this computer>)`, with alpha or without.
    fn wait(&self, name: &str, alpha: bool, when: &str) -> Result<(), String> {
        let count = |seen: &Seen| {
            if alpha {
                seen.alpha
            } else {
                seen.right - seen.alpha
            }
        };
        let from = count(&self.0.lock().unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            {
                let seen = self.0.lock().unwrap();
                let named =
                    seen.sender.starts_with(&format!("{name} (")) && seen.sender.ends_with(')');
                if named && count(&seen) >= from + FRAMES {
                    return Ok(());
                }
                if Instant::now() > deadline {
                    return Err(format!(
                        "{NAME}: {when}: {} frames of the picture and {} others (last {:?}) from {:?}, expected {FRAMES} from \"{name} (...)\"",
                        count(&seen) - from,
                        seen.wrong,
                        seen.last,
                        seen.sender
                    ));
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// # Safety
/// libobs is started with a 320x180 canvas and the plugin loaded.
pub unsafe fn exercise(api: &Api, lib: &Library) -> Result<String, String> {
    type SceneAdd = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    // SAFETY: each alias is the symbol's signature in the OBS headers. The
    // scene is public: OBS only announces the renames of public sources.
    let (scene_create, scene_add, set_pos, rename, remove, video_active): (
        unsafe extern "C" fn(*const c_char) -> *mut c_void,
        SceneAdd,
        // `struct vec2` is two floats.
        unsafe extern "C" fn(*mut c_void, *const [f32; 2]),
        unsafe extern "C" fn(*mut c_void, *const c_char),
        unsafe extern "C" fn(*mut c_void),
        unsafe extern "C" fn() -> bool,
    ) = unsafe {
        (
            func(lib, b"obs_scene_create")?,
            func(lib, b"obs_scene_add")?,
            func(lib, b"obs_sceneitem_set_pos")?,
            func(lib, b"obs_source_set_name")?,
            func(lib, b"obs_source_remove")?,
            func(lib, b"obs_video_active")?,
        )
    };

    let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
    let picture = Sender::start(
        SenderConfig {
            id: "smoke-any-picture".into(),
            name: "smoke any picture".into(),
            port: 0,
            bind: None,
            pairing: None,
            codec: Codec::Jpeg,
            quality: 95,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 0,
            tile_tolerance: Default::default(),
        },
        &discovery,
        |_| {},
    )
    .map_err(|e| format!("{NAME}: picture sender: {e}"))?;
    let address = CString::new(format!("127.0.0.1:{}", picture.port())).expect("no NUL");
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map_err(|e| format!("no free port: {e}"))?
        .port();

    // SAFETY: libobs is running; every pointer passed is one libobs just
    // returned and has not released.
    let (source, scene, filter) = unsafe {
        let create = |id: &CStr, name: &CStr, edit: &dyn Fn(*mut c_void)| {
            let settings = (api.data_create)();
            edit(settings);
            let source = (api.create_private)(id.as_ptr(), name.as_ptr(), settings);
            (api.data_release)(settings);
            source
        };
        let source = create(c"obs-teleport-rs-source", c"smoke any receiver", &|s| {
            (api.data_set_string)(s, c"manual-address".as_ptr(), address.as_ptr());
            (api.data_set_bool)(s, c"unbuffered".as_ptr(), true);
        });
        let filter = create(c"obs-teleport-rs-view-filter", c"smoke any filter", &|s| {
            (api.data_set_int)(s, c"port".as_ptr(), i64::from(port));
        });
        let scene = scene_create(c"Smoke scene".as_ptr());
        if source.is_null() || filter.is_null() || scene.is_null() {
            return Err(format!("{NAME}: could not create the scene and filter"));
        }
        let item = scene_add(scene, source);
        set_pos(item, &[W as f32 / 2.0, 0.0]);
        (api.filter_add)((api.scene_source)(scene), filter);
        (source, scene, filter)
    };
    // SAFETY: the scene lives until the end of this function.
    let scene_source = unsafe { (api.scene_source)(scene) };

    let stop = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            let (luma, cb, cr) = (vec![LUMA; W * H], vec![90; W * H / 4], vec![170; W * H / 4]);
            let plane = |data, linesize| Plane { data, linesize };
            let planes = [
                plane(&luma[..], W),
                plane(&cb[..], W / 2),
                plane(&cr[..], W / 2),
            ];
            let frame =
                FrameRef::new(PixelFormat::I420, W as u32, H as u32, &planes).expect("valid frame");
            let color = ColorInfo {
                matrix: [
                    1.164_384, 0.0, 1.792_741, -0.972_945, 1.164_384, -0.213_249, -0.532_909,
                    0.301_483, 1.164_384, 2.112_402, 0.0, -1.133_402, 0.0, 0.0, 0.0, 1.0,
                ],
                range_min: [16.0 / 255.0; 3],
                range_max: [235.0 / 255.0, 240.0 / 255.0, 240.0 / 255.0],
                full_range: false,
            };
            while !stop.load(Ordering::Relaxed) {
                picture.push_video(&frame, engine::clock::now(), &color);
                std::thread::sleep(Duration::from_millis(16));
            }
        });
        let receive = || {
            let sink = Arc::new(Sink::default());
            Receiver::start(
                ReceiverConfig {
                    id: "smoke-any-source".into(),
                    name: "smoke any source".into(),
                    target: Target::Manual(format!("127.0.0.1:{port}")),
                    bind: None,
                    pairing: None,
                    video: true,
                    audio: engine::AudioWanted::None,
                    hold: Duration::ZERO,
                },
                sink.clone(),
                discovery.clone(),
            )
            .map(|receiver| (receiver, sink))
            .map_err(|e| format!("{NAME}: receiver: {e}"))
        };
        // SAFETY: as above.
        let transparency = |on| unsafe {
            let settings = (api.data_create)();
            (api.data_set_bool)(settings, c"transparency".as_ptr(), on);
            (api.source_update)(filter, settings);
            (api.data_release)(settings);
        };
        let result = (|| {
            let (receiver, sink) = receive()?;
            sink.wait("Smoke scene", false, "first receiver")?;
            // SAFETY: as above.
            unsafe { rename(scene_source, c"Smoke renamed".as_ptr()) };
            sink.wait("Smoke renamed", false, "after renaming the scene")?;
            transparency(true);
            sink.wait("Smoke renamed", true, "with Keep Transparency")?;
            transparency(false);
            sink.wait("Smoke renamed", false, "without it again")?;
            drop(receiver);
            // OBS refuses new video settings while anything captures.
            let deadline = Instant::now() + Duration::from_secs(5);
            // SAFETY: libobs is running.
            while unsafe { video_active() } {
                if Instant::now() > deadline {
                    return Err(format!("{NAME}: still capturing with no receiver"));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // Removed below while this one still receives.
            let (receiver, sink) = receive()?;
            sink.wait("Smoke renamed", false, "second receiver")?;
            Ok(receiver)
        })();
        // SAFETY: each was created above and is released once.
        unsafe {
            (api.filter_remove)(scene_source, filter);
            (api.source_release)(filter);
            remove(scene_source);
            (api.scene_release)(scene);
            (api.source_release)(source);
        }
        stop.store(true, Ordering::Relaxed);
        result.map(drop)
    });
    result?;
    Ok(format!(
        "{NAME}: its picture arrives under its name, after a rename, with and without transparency, for a second receiver and until removed while sending"
    ))
}

//! Scenes of this OBS: the one being edited, what is in one, and adding a
//! source to one.

use std::ffi::c_void;
use std::ptr::NonNull;

use obs_sys as sys;
use obs_sys::frontend as fe;

use crate::{SourceHandle, SourceRef, cstring, guard};

/// How [`Scene::add`] places a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// At its own size in the top left corner, as OBS adds one.
    Natural,
    /// Scaled to fit the canvas and centred, as OBS's Fit to Screen. It
    /// stays fitted when the source's size changes, and works before the
    /// source has one.
    FitCanvas,
}

/// A scene of the main canvas, kept alive by a reference.
pub struct Scene(SourceHandle);

impl Scene {
    /// The scene the user is editing: the preview's in Studio Mode, else the
    /// current one. `None` without a frontend. Call on the UI thread.
    pub fn edited() -> Option<Scene> {
        // SAFETY: both return a new reference or NULL, also without a
        // frontend; the preview's is NULL outside Studio Mode.
        let raw = unsafe {
            let preview = fe::obs_frontend_get_current_preview_scene();
            if preview.is_null() {
                fe::obs_frontend_get_current_scene()
            } else {
                preview
            }
        };
        NonNull::new(raw).map(|raw| Scene(SourceHandle::from_owned(raw)))
    }

    /// Every scene of the main canvas, groups left out.
    pub fn all() -> Vec<Scene> {
        unsafe extern "C" fn collect(param: *mut c_void, source: *mut sys::obs_source_t) -> bool {
            guard("obs_enum_scenes", false, || {
                // SAFETY: `param` is the Vec below, alive for the enumeration.
                let found = unsafe { &mut *param.cast::<Vec<Scene>>() };
                // SAFETY: the source is live for this call.
                if !unsafe { sys::obs_source_is_group(source) } {
                    found.extend(SourceRef::from_raw(source).get_ref().map(Scene));
                }
                true
            })
        }
        let mut found: Vec<Scene> = Vec::new();
        // SAFETY: `collect` matches the callback type; `found` outlives the call.
        unsafe { sys::obs_enum_scenes(Some(collect), (&raw mut found).cast()) };
        found
    }

    pub fn name(&self) -> String {
        self.0.source().name()
    }

    /// Whether `source` is in this scene, also inside a group. Not through a
    /// scene nested in this one.
    pub fn contains(&self, source: SourceRef) -> bool {
        let name = cstring(&source.name());
        // SAFETY: the scene is alive, and OBS returns an item it holds or
        // NULL. OBS keeps the names of saved sources unique; comparing the
        // source rules out a private one with the same name.
        unsafe {
            let item = sys::obs_scene_find_source_recursive(self.scene(), name.as_ptr());
            !item.is_null() && sys::obs_sceneitem_get_source(item) == source.as_ptr()
        }
    }

    /// Adds `source` on top of this scene, which then keeps it alive. False
    /// if OBS refused, for example a scene added to itself.
    pub fn add(&self, source: SourceRef, placement: Placement) -> bool {
        // SAFETY: both are alive; OBS returns an item the scene owns or NULL.
        let item = unsafe { sys::obs_scene_add(self.scene(), source.as_ptr()) };
        if item.is_null() {
            return false;
        }
        if placement == Placement::FitCanvas
            && let Some(info) = fit_canvas()
        {
            // SAFETY: the item is alive, this scene holds it.
            unsafe { sys::obs_sceneitem_set_info2(item, &info) };
        }
        true
    }

    fn scene(&self) -> *mut sys::obs_scene_t {
        // SAFETY: the source is a scene (constructors) and alive.
        unsafe { sys::obs_scene_from_source(self.0.source().as_ptr()) }
    }
}

/// The transform of OBS's Fit to Screen on the current canvas.
fn fit_canvas() -> Option<sys::obs_transform_info> {
    let mut video = sys::obs_video_info::default();
    // SAFETY: OBS fills the struct, and returns false without video.
    if !unsafe { sys::obs_get_video_info(&mut video) } {
        return None;
    }
    let vec2 = |x: f32, y: f32| sys::vec2 {
        __bindgen_anon_1: sys::vec2__bindgen_ty_1 { ptr: [x, y] },
    };
    Some(sys::obs_transform_info {
        pos: vec2(0., 0.),
        rot: 0.,
        scale: vec2(1., 1.),
        alignment: sys::OBS_ALIGN_LEFT | sys::OBS_ALIGN_TOP,
        bounds_type: sys::OBS_BOUNDS_SCALE_INNER,
        bounds_alignment: sys::OBS_ALIGN_CENTER,
        bounds: vec2(video.base_width as f32, video.base_height as f32),
        crop_to_bounds: false,
    })
}

/// `base`, or `base 2`, `base 3` and so on: the first no source has.
pub fn free_source_name(base: &str) -> String {
    let taken = |name: &str| {
        let name = cstring(name);
        // SAFETY: a valid string; OBS returns a new reference or NULL.
        NonNull::new(unsafe { sys::obs_get_source_by_name(name.as_ptr()) })
            .map(SourceHandle::from_owned)
            .is_some()
    };
    let mut name = base.to_owned();
    let mut n = 2;
    while taken(&name) {
        name = format!("{base} {n}");
        n += 1;
    }
    name
}

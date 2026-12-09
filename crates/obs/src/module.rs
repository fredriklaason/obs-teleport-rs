use std::ffi::CStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicPtr, Ordering};

use obs_sys as sys;

use crate::cstring;

static MODULE: AtomicPtr<sys::obs_module_t> = AtomicPtr::new(std::ptr::null_mut());

/// Stores the module pointer OBS hands to `obs_module_set_pointer`.
pub fn set_module_pointer(module: *mut sys::obs_module_t) {
    MODULE.store(module, Ordering::Release);
}

/// The module pointer, for `obs_current_module`.
pub fn module_pointer() -> *mut sys::obs_module_t {
    MODULE.load(Ordering::Acquire)
}

/// Path of `file` in this module's config folder (in the OBS profile), with
/// the folder created. `None` before the module is loaded, if OBS has no
/// config path, or if the folder cannot be created.
pub fn module_config_path(file: &str) -> Option<PathBuf> {
    let module = module_pointer();
    if module.is_null() {
        return None;
    }
    let file = cstring(file);
    // SAFETY: `module` is this module; OBS returns NULL or a bmalloc'd string
    // that we free below.
    let raw = unsafe { sys::obs_module_get_config_path(module, file.as_ptr()) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a NUL-terminated string owned by us until `bfree`.
    let path = unsafe { CStr::from_ptr(raw) }
        .to_str()
        .ok()
        .map(PathBuf::from);
    // SAFETY: `raw` came from bmalloc and is freed once.
    unsafe { sys::bfree(raw.cast()) };
    let path = path?;
    std::fs::create_dir_all(path.parent()?).ok()?;
    Some(path)
}

/// Version of the running libobs, which may be newer than the vendored headers.
pub fn runtime_version() -> u32 {
    // SAFETY: no preconditions.
    unsafe { sys::obs_get_version() }
}

/// Declares the exports OBS requires of a module (`OBS_DECLARE_MODULE` in C),
/// plus `obs_module_load`/`obs_module_unload` wrapped in the panic guard.
///
/// ```ignore
/// obs::declare_module!(load: on_load, unload: on_unload,
///     name: c"obs-teleport-rs", description: c"...");
/// ```
#[macro_export]
macro_rules! declare_module {
    (load: $load:path, unload: $unload:path, name: $name:expr, description: $description:expr $(,)?) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn obs_module_set_pointer(module: *mut $crate::sys::obs_module_t) {
            $crate::set_module_pointer(module);
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn obs_current_module() -> *mut $crate::sys::obs_module_t {
            $crate::__module_pointer()
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn obs_module_ver() -> u32 {
            $crate::sys::LIBOBS_API_VER
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn obs_module_load() -> bool {
            $crate::guard("obs_module_load", false, $load)
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn obs_module_unload() {
            $crate::guard("obs_module_unload", (), $unload)
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn obs_module_name() -> *const ::std::ffi::c_char {
            const NAME: &::std::ffi::CStr = $name;
            NAME.as_ptr()
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn obs_module_description() -> *const ::std::ffi::c_char {
            const DESCRIPTION: &::std::ffi::CStr = $description;
            DESCRIPTION.as_ptr()
        }
    };
}

#[doc(hidden)]
pub fn __module_pointer() -> *mut sys::obs_module_t {
    module_pointer()
}

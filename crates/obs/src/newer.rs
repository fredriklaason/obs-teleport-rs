//! libobs functions newer than the vendored 32.0 headers, looked up in the
//! running libobs so the plugin still loads on OBS 32.

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use obs_sys as sys;

type GetMonitoringEnabled = unsafe extern "C" fn(*const sys::obs_source_t) -> bool;
type SetMonitoringEnabled = unsafe extern "C" fn(*mut sys::obs_source_t, bool);

/// OBS 33 replaced the monitoring type (off, monitor only, monitor and
/// output) with monitoring on or off; the type functions log a deprecation
/// warning on every call there.
pub(crate) struct Monitoring {
    pub get: GetMonitoringEnabled,
    pub set: SetMonitoringEnabled,
}

pub(crate) fn monitoring() -> Option<&'static Monitoring> {
    static MONITORING: OnceLock<Option<Monitoring>> = OnceLock::new();
    MONITORING
        .get_or_init(|| {
            let get = lookup(c"obs_source_get_monitoring_enabled")?;
            let set = lookup(c"obs_source_set_monitoring_enabled")?;
            // SAFETY: OBS 33's declarations of these two functions.
            Some(unsafe {
                Monitoring {
                    get: std::mem::transmute::<*mut c_void, GetMonitoringEnabled>(get),
                    set: std::mem::transmute::<*mut c_void, SetMonitoringEnabled>(set),
                }
            })
        })
        .as_ref()
}

/// `name` in the libobs this module runs in, found through the image that
/// holds `obs_get_version`, so it works however the host loaded libobs.
#[cfg(unix)]
fn lookup(name: &CStr) -> Option<*mut c_void> {
    // SAFETY: `info` is plain data that dladdr fills; the path it returns
    // lives while the image is loaded, which it is for this whole call.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        let libobs = sys::obs_get_version as *const c_void;
        if libc::dladdr(libobs, &mut info) == 0 || info.dli_fname.is_null() {
            return None;
        }
        // RTLD_NOLOAD: only a handle to the loaded image, never a load.
        let handle = libc::dlopen(info.dli_fname, libc::RTLD_LAZY | libc::RTLD_NOLOAD);
        if handle.is_null() {
            return None;
        }
        let symbol = libc::dlsym(handle, name.as_ptr());
        // Drops the reference RTLD_NOLOAD added; OBS keeps libobs loaded.
        libc::dlclose(handle);
        (!symbol.is_null()).then_some(symbol)
    }
}

#[cfg(windows)]
fn lookup(name: &CStr) -> Option<*mut c_void> {
    let obs = libloading::os::windows::Library::open_already_loaded("obs").ok()?;
    // SAFETY: only the address is read; the caller gives it its type. OBS
    // keeps obs.dll loaded after `obs` drops its reference.
    unsafe { obs.get::<*mut c_void>(name.to_bytes_with_nul()) }
        .ok()
        .map(|symbol| *symbol)
}

//! OBS's UI (`obs-frontend-api`): Tools menu, frontend events and the
//! properties dialog.
//!
//! Callbacks are plain `fn`s, passed to OBS as their own `private_data`, so
//! nothing is allocated that would have to outlive the module. State they need
//! is the plugin's module state.
//!
//! Only call these from the UI thread (the module load, frontend events, or
//! another frontend callback). Without a frontend (a headless libobs host)
//! OBS logs a warning and does nothing.

use std::ffi::{CStr, c_void};

use obs_sys::frontend as fe;

use crate::{SourceRef, guard};

/// Frontend events the plugin reacts to; the rest arrive as `Other`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontendEvent {
    /// The UI and the scene collection are loaded.
    FinishedLoading,
    /// OBS is closing; sent before modules unload.
    Exit,
    /// Any other `enum obs_frontend_event` value.
    Other,
}

impl FrontendEvent {
    fn from_raw(raw: fe::obs_frontend_event) -> Self {
        match raw {
            fe::OBS_FRONTEND_EVENT_FINISHED_LOADING => Self::FinishedLoading,
            fe::OBS_FRONTEND_EVENT_EXIT => Self::Exit,
            _ => Self::Other,
        }
    }
}

/// Adds an item to OBS's Tools menu that runs `callback` when chosen. The
/// item lasts as long as the UI; OBS offers no way to remove it.
pub fn add_tools_menu_item(name: &CStr, callback: fn()) {
    // SAFETY: `name` is copied by OBS. `private_data` is `callback` itself,
    // which `tools_menu` turns back into the same `fn()`.
    unsafe {
        fe::obs_frontend_add_tools_menu_item(
            name.as_ptr(),
            Some(tools_menu),
            callback as *const () as *mut c_void,
        )
    };
}

unsafe extern "C" fn tools_menu(private_data: *mut c_void) {
    guard("tools menu", (), || {
        // SAFETY: `private_data` is the `fn()` passed to `add_tools_menu_item`;
        // data and function pointers have the same size on every OBS platform.
        let callback = unsafe { std::mem::transmute::<*mut c_void, fn()>(private_data) };
        callback();
    });
}

/// A registered frontend event callback, removed on drop.
pub struct EventCallback {
    private_data: *mut c_void,
}

// SAFETY: `private_data` is a function pointer, not data; removal happens
// through the thread-safe frontend API.
unsafe impl Send for EventCallback {}

/// Runs `callback` for every frontend event until the returned value drops.
pub fn add_event_callback(callback: fn(FrontendEvent)) -> EventCallback {
    let private_data = callback as *const () as *mut c_void;
    // SAFETY: `private_data` is `callback` itself, which `event` turns back
    // into the same `fn(FrontendEvent)`.
    unsafe { fe::obs_frontend_add_event_callback(Some(event), private_data) };
    EventCallback { private_data }
}

impl Drop for EventCallback {
    fn drop(&mut self) {
        // SAFETY: the same pair that was added; OBS ignores unknown pairs.
        unsafe { fe::obs_frontend_remove_event_callback(Some(event), self.private_data) };
    }
}

unsafe extern "C" fn event(raw: fe::obs_frontend_event, private_data: *mut c_void) {
    guard("frontend event", (), || {
        // SAFETY: `private_data` is the `fn(FrontendEvent)` passed to
        // `add_event_callback`; see `tools_menu`.
        let callback =
            unsafe { std::mem::transmute::<*mut c_void, fn(FrontendEvent)>(private_data) };
        callback(FrontendEvent::from_raw(raw));
    });
}

/// Opens OBS's properties dialog for `source`, such as a private settings
/// source (see [`crate::SettingsSource`]).
pub fn open_source_properties(source: SourceRef) {
    // SAFETY: the source is valid (`SourceRef` contract); the dialog takes its
    // own reference.
    unsafe { fe::obs_frontend_open_source_properties(source.as_ptr()) };
}

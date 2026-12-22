use std::ffi::{CStr, CString};
use std::marker::PhantomData;
use std::path::Path;
use std::ptr::NonNull;

use obs_sys as sys;

use crate::cstring;

/// Borrowed `obs_data_t` (settings) for the duration of one callback.
#[derive(Clone, Copy)]
pub struct DataRef<'a> {
    raw: *mut sys::obs_data_t,
    _borrow: PhantomData<&'a sys::obs_data_t>,
}

impl DataRef<'_> {
    /// # Safety
    /// `raw` must be a valid `obs_data_t` for the returned lifetime.
    pub unsafe fn from_raw(raw: *mut sys::obs_data_t) -> Self {
        Self {
            raw,
            _borrow: PhantomData,
        }
    }

    pub fn as_ptr(self) -> *mut sys::obs_data_t {
        self.raw
    }

    pub fn string(&self, key: &CStr) -> String {
        // SAFETY: `raw` is valid per `from_raw`; OBS returns "" for missing keys.
        let value = unsafe { sys::obs_data_get_string(self.raw, key.as_ptr()) };
        if value.is_null() {
            return String::new();
        }
        // SAFETY: OBS returns a NUL-terminated string owned by the data object.
        unsafe { CStr::from_ptr(value) }
            .to_string_lossy()
            .into_owned()
    }

    pub fn int(&self, key: &CStr) -> i64 {
        // SAFETY: `raw` is valid per `from_raw`; OBS returns 0 for missing keys.
        unsafe { sys::obs_data_get_int(self.raw, key.as_ptr()) }
    }

    pub fn bool(&self, key: &CStr) -> bool {
        // SAFETY: as above; OBS returns false for missing keys.
        unsafe { sys::obs_data_get_bool(self.raw, key.as_ptr()) }
    }

    /// Whether `key` holds a value of its own, not just a default.
    pub fn is_set(&self, key: &CStr) -> bool {
        // SAFETY: `raw` is valid per `from_raw`.
        unsafe { sys::obs_data_has_user_value(self.raw, key.as_ptr()) }
    }

    /// Sets `key`. Interior NULs in `value` are dropped.
    pub fn set_string(&self, key: &CStr, value: &str) {
        let value = cstring(value);
        // SAFETY: `raw` is valid per `from_raw`; OBS copies both strings.
        unsafe { sys::obs_data_set_string(self.raw, key.as_ptr(), value.as_ptr()) };
    }

    pub fn set_int(&self, key: &CStr, value: i64) {
        // SAFETY: `raw` is valid per `from_raw`; OBS copies the key.
        unsafe { sys::obs_data_set_int(self.raw, key.as_ptr(), value) };
    }

    pub fn set_bool(&self, key: &CStr, value: bool) {
        // SAFETY: as above.
        unsafe { sys::obs_data_set_bool(self.raw, key.as_ptr(), value) };
    }

    /// Removes the value set for `key`, so its default counts again.
    pub fn unset(&self, key: &CStr) {
        // SAFETY: `raw` is valid per `from_raw`; OBS ignores missing keys.
        unsafe { sys::obs_data_unset_user_value(self.raw, key.as_ptr()) };
    }

    pub fn set_default_string(&self, key: &CStr, value: &str) {
        let value = cstring(value);
        // SAFETY: `raw` is valid per `from_raw`; OBS copies both strings.
        unsafe { sys::obs_data_set_default_string(self.raw, key.as_ptr(), value.as_ptr()) };
    }

    pub fn set_default_int(&self, key: &CStr, value: i64) {
        // SAFETY: `raw` is valid per `from_raw`; OBS copies the key.
        unsafe { sys::obs_data_set_default_int(self.raw, key.as_ptr(), value) };
    }

    pub fn set_default_bool(&self, key: &CStr, value: bool) {
        // SAFETY: as above.
        unsafe { sys::obs_data_set_default_bool(self.raw, key.as_ptr(), value) };
    }
}

/// An owned reference to an `obs_data_t`, released on drop.
pub struct Data(NonNull<sys::obs_data_t>);

// SAFETY: the reference count is atomic, so the owned reference may move to
// another thread. `Data` is not `Sync`: obs_data contents are unsynchronised.
unsafe impl Send for Data {}

impl Data {
    pub fn new() -> Self {
        // SAFETY: no preconditions; OBS returns a new object with one reference.
        let raw = unsafe { sys::obs_data_create() };
        Self(NonNull::new(raw).expect("obs_data_create returned NULL"))
    }

    /// Takes over one reference to `raw`; `None` if it is NULL.
    ///
    /// # Safety
    /// `raw` must be NULL or a valid `obs_data_t` whose reference the caller
    /// owns and hands over.
    pub(crate) unsafe fn from_owned_raw(raw: *mut sys::obs_data_t) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    /// Reads a JSON file written by [`Data::save_json_file`], falling back to
    /// its `.bak` copy. `None` if neither exists or parses.
    pub fn from_json_file(path: &Path) -> Option<Self> {
        let path = path_cstring(path)?;
        // SAFETY: both strings are valid for the call; OBS returns NULL or a
        // new object with one reference, which `Data` takes over.
        unsafe {
            Self::from_owned_raw(sys::obs_data_create_from_json_file_safe(
                path.as_ptr(),
                c"bak".as_ptr(),
            ))
        }
    }

    /// Writes JSON through a `.tmp` file and keeps the previous file as `.bak`,
    /// so a crash mid-write never loses the settings.
    pub fn save_json_file(&self, path: &Path) -> bool {
        let Some(path) = path_cstring(path) else {
            return false;
        };
        // SAFETY: `self` holds a reference; the strings are valid for the call.
        unsafe {
            sys::obs_data_save_json_safe(
                self.0.as_ptr(),
                path.as_ptr(),
                c"tmp".as_ptr(),
                c"bak".as_ptr(),
            )
        }
    }

    /// Borrow for getters and setters.
    pub fn view(&self) -> DataRef<'_> {
        // SAFETY: `self` holds a reference for at least the borrow.
        unsafe { DataRef::from_raw(self.0.as_ptr()) }
    }

    pub fn as_ptr(&self) -> *mut sys::obs_data_t {
        self.0.as_ptr()
    }
}

impl Default for Data {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        // SAFETY: `self` owns exactly one reference.
        unsafe { sys::obs_data_release(self.0.as_ptr()) };
    }
}

/// OBS takes UTF-8 paths on every platform.
fn path_cstring(path: &Path) -> Option<CString> {
    CString::new(path.to_str()?).ok()
}

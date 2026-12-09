//! Captures libobs's log in the smoke child, so a check can read what OBS
//! itself reported (an encoder's settings, say). Lines still go to stdout as
//! with libobs's default handler.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::Mutex;

/// `LOG_WARNING` in `util/base.h`.
pub const WARNING: c_int = 200;
/// `LOG_INFO`; debug lines (400) are dropped, as libobs's release handler does.
const INFO: c_int = 300;

static LINES: Mutex<Vec<(c_int, String)>> = Mutex::new(Vec::new());

/// `log_handler_t`. On the platforms OBS supports, a `va_list` parameter is
/// passed as one pointer, which `vsnprintf` takes back unchanged.
type Handler = unsafe extern "C" fn(c_int, *const c_char, *mut c_void, *mut c_void);

unsafe extern "C" {
    fn vsnprintf(buf: *mut c_char, size: usize, format: *const c_char, args: *mut c_void) -> c_int;
}

unsafe extern "C" fn handler(
    level: c_int,
    format: *const c_char,
    args: *mut c_void,
    _: *mut c_void,
) {
    if level > INFO {
        return;
    }
    let mut buf = [0 as c_char; 4096];
    // SAFETY: libobs passes a format and its arguments; `buf` is writable
    // for its length and vsnprintf NUL-terminates within it.
    let line = unsafe {
        vsnprintf(buf.as_mut_ptr(), buf.len(), format, args);
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    };
    println!("{line}");
    // One message can span lines (an encoder's settings block).
    if let Ok(mut lines) = LINES.lock() {
        lines.extend(line.lines().map(|l| (level, l.to_owned())));
    }
}

/// Installs the handler through libobs's `base_set_log_handler`.
///
/// # Safety
/// `set_handler` is libobs's `base_set_log_handler`.
pub unsafe fn install(set_handler: unsafe extern "C" fn(Option<Handler>, *mut c_void)) {
    // SAFETY: per the function contract; the handler is a static function.
    unsafe { set_handler(Some(handler), std::ptr::null_mut()) };
}

/// Every line logged since `from` (an index from [`len`]), with its level.
pub fn since(from: usize) -> Vec<(c_int, String)> {
    LINES
        .lock()
        .map(|l| l[from.min(l.len())..].to_vec())
        .unwrap_or_default()
}

/// How many lines have been logged.
pub fn len() -> usize {
    LINES.lock().map(|l| l.len()).unwrap_or(0)
}

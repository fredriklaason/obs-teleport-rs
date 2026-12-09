use std::ffi::CString;

use obs_sys as sys;

/// OBS log levels (`util/base.h`).
#[derive(Clone, Copy, Debug)]
pub enum Level {
    Error,
    Warning,
    Info,
    Debug,
}

impl Level {
    fn raw(self) -> i32 {
        (match self {
            Level::Error => sys::LOG_ERROR,
            Level::Warning => sys::LOG_WARNING,
            Level::Info => sys::LOG_INFO,
            Level::Debug => sys::LOG_DEBUG,
        }) as i32
    }
}

/// Writes one line to the OBS log, prefixed with the plugin name.
///
/// The message is passed as a `%s` argument, never as the format string, so
/// text from the network cannot act as a format.
pub fn log(level: Level, message: &str) {
    let line = CString::new(format!("[obs-teleport-rs] {message}"))
        .unwrap_or_else(|_| c"[obs-teleport-rs] <log line contained NUL>".to_owned());
    // SAFETY: both pointers are valid NUL-terminated strings for the call.
    unsafe { sys::blog(level.raw(), c"%s".as_ptr(), line.as_ptr()) };
}

/// `log!(Level::Info, "connected to {addr}")`
#[macro_export]
macro_rules! log {
    ($level:expr, $($arg:tt)*) => {
        $crate::log($level, &::std::format!($($arg)*))
    };
}

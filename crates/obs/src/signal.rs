//! Connections to libobs's global signals.

use std::ffi::{CStr, CString, c_void};

use obs_sys as sys;

use crate::guard;

type Callback = Box<dyn Fn() + Send + Sync>;

/// Calls a closure on every emission of one global signal while alive.
/// Signals are emitted on whichever thread raised them; keep the closure
/// short and hand real work to a thread of your own.
pub struct GlobalSignal {
    signal: CString,
    callback: Box<Callback>,
}

impl GlobalSignal {
    /// `None` before libobs is started.
    pub fn connect(signal: &CStr, callback: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        // SAFETY: no preconditions; NULL before startup.
        let handler = unsafe { sys::obs_get_signal_handler() };
        if handler.is_null() {
            return None;
        }
        let connection = GlobalSignal {
            signal: signal.to_owned(),
            callback: Box::new(Box::new(callback)),
        };
        // SAFETY: the param points into a box that lives until `Drop`
        // disconnects it.
        unsafe {
            sys::signal_handler_connect(
                handler,
                connection.signal.as_ptr(),
                Some(trampoline),
                connection.param(),
            )
        };
        Some(connection)
    }

    fn param(&self) -> *mut c_void {
        (&*self.callback as *const Callback).cast_mut().cast()
    }
}

impl Drop for GlobalSignal {
    fn drop(&mut self) {
        // SAFETY: as in `connect`; the handler outlives every connection made
        // before shutdown. Disconnecting waits for a running callback.
        unsafe {
            let handler = sys::obs_get_signal_handler();
            if !handler.is_null() {
                sys::signal_handler_disconnect(
                    handler,
                    self.signal.as_ptr(),
                    Some(trampoline),
                    self.param(),
                );
            }
        }
    }
}

unsafe extern "C" fn trampoline(param: *mut c_void, _data: *mut sys::calldata_t) {
    guard("signal", (), || {
        // SAFETY: `param` is the live box from `connect`.
        if let Some(callback) = unsafe { param.cast::<Callback>().as_ref() } {
            callback();
        }
    });
}

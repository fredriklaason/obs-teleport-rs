//! Connections to libobs's global signals and to one source's signals.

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

/// The parameters of one signal emission.
pub struct SignalData<'a>(&'a sys::calldata_t);

impl SignalData<'_> {
    /// An integer parameter, `None` if absent or of another size.
    pub fn int(&self, name: &CStr) -> Option<i64> {
        let mut value: std::ffi::c_longlong = 0;
        // SAFETY: the calldata is alive for the emission; OBS copies the
        // value only if it was stored with exactly this size.
        let found = unsafe {
            sys::calldata_get_data(
                self.0,
                name.as_ptr(),
                (&raw mut value).cast(),
                std::mem::size_of_val(&value),
            )
        };
        found.then_some(value)
    }

    /// The `audio_monitoring` signal's new monitoring type (OBS 33 reports
    /// on as [`crate::Monitoring::On`]). OBS emits it before storing the
    /// type, so the source still reports the old one.
    pub fn monitoring(&self) -> Option<crate::Monitoring> {
        self.int(c"type").map(crate::Monitoring::from_raw)
    }
}

type SourceCallback = Box<dyn Fn(&SignalData<'_>) + Send + Sync>;

/// Calls a closure on every emission of one of a source's signals while
/// alive. Drop it before the source is destroyed: a source input does so in
/// its `destroy`, which OBS calls first.
pub struct SourceSignal {
    source: crate::SourceRef,
    signal: CString,
    callback: Box<SourceCallback>,
}

impl SourceSignal {
    pub fn connect(
        source: crate::SourceRef,
        signal: &CStr,
        callback: impl Fn(&SignalData<'_>) + Send + Sync + 'static,
    ) -> Option<Self> {
        // SAFETY: the source is valid (`SourceRef` docs).
        let handler = unsafe { sys::obs_source_get_signal_handler(source.as_ptr()) };
        if handler.is_null() {
            return None;
        }
        let connection = SourceSignal {
            source,
            signal: signal.to_owned(),
            callback: Box::new(Box::new(callback)),
        };
        // SAFETY: the param points into a box that lives until `Drop`
        // disconnects it.
        unsafe {
            sys::signal_handler_connect(
                handler,
                connection.signal.as_ptr(),
                Some(source_trampoline),
                connection.param(),
            )
        };
        Some(connection)
    }

    fn param(&self) -> *mut c_void {
        (&*self.callback as *const SourceCallback).cast_mut().cast()
    }
}

impl Drop for SourceSignal {
    fn drop(&mut self) {
        // SAFETY: the source is still valid (type docs). Disconnecting waits
        // for a running callback.
        unsafe {
            let handler = sys::obs_source_get_signal_handler(self.source.as_ptr());
            if !handler.is_null() {
                sys::signal_handler_disconnect(
                    handler,
                    self.signal.as_ptr(),
                    Some(source_trampoline),
                    self.param(),
                );
            }
        }
    }
}

unsafe extern "C" fn source_trampoline(param: *mut c_void, data: *mut sys::calldata_t) {
    guard("source signal", (), || {
        // SAFETY: `param` is the live box from `connect`; `data` is OBS's
        // calldata for this emission, or NULL.
        let (callback, data) = unsafe {
            (
                param.cast::<SourceCallback>().as_ref(),
                data.cast_const().as_ref(),
            )
        };
        if let (Some(callback), Some(data)) = (callback, data) {
            callback(&SignalData(data));
        }
    });
}

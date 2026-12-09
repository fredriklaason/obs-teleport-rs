use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::{Level, log};

/// Runs `f` and returns `fallback` if it panics, logging where it happened.
///
/// Every function OBS calls into must go through this: a Rust panic unwinding
/// into C is undefined behaviour, and aborting would take OBS down with it.
pub fn guard<R>(context: &str, fallback: R, f: impl FnOnce() -> R) -> R {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(payload) => {
            let reason = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic".to_owned());
            log(Level::Error, &format!("panic in {context}: {reason}"));
            fallback
        }
    }
}

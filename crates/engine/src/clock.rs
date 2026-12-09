//! The process clock all engine timestamps use. The plugin sets it to OBS's
//! `os_gettime_ns` at load, so capture timestamps, ping times and output
//! timestamps share one domain; tests use the default monotonic clock.

use std::sync::OnceLock;
use std::time::Instant;

static CLOCK: OnceLock<fn() -> u64> = OnceLock::new();

/// Sets the clock once per process; later calls are ignored.
pub fn set(clock: fn() -> u64) {
    let _ = CLOCK.set(clock);
}

/// Now, in nanoseconds on the process clock.
pub fn now() -> u64 {
    match CLOCK.get() {
        Some(clock) => clock(),
        None => monotonic(),
    }
}

fn monotonic() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    // Offset from zero so timestamps never look like "unset".
    1_000_000_000 + EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

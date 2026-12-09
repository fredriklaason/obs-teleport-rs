//! Forwards the engine's `log` records to the OBS log.

use obs::Level;

struct ObsLogger;

static LOGGER: ObsLogger = ObsLogger;

impl log::Log for ObsLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            log::Level::Error => Level::Error,
            log::Level::Warn => Level::Warning,
            log::Level::Info => Level::Info,
            log::Level::Debug | log::Level::Trace => Level::Debug,
        };
        obs::log(level, &record.args().to_string());
    }

    fn flush(&self) {}
}

/// Installs the forwarder. A second call (module reloaded in one process) is
/// a no-op: the first logger stays and still works.
pub fn init() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

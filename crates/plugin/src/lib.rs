//! obs-teleport-rs OBS module: refuses old OBS, registers the receiver
//! source, the sender filters, the program outputs and the Tools-dialog
//! settings source, and owns the process-wide discovery.

mod add_stream;
mod any_source;
mod bridge;
mod encoding;
mod lifecycle;
mod lineup;
mod logger;
mod program;
mod receiver;
mod sender;
mod streams;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use engine::Discovery;

use obs::frontend::{self, EventCallback, FrontendEvent};
use obs::{Data, DataRef, FilterKind, GlobalSignal, Level, SourceHandle, sys};

use crate::lifecycle::Lifecycle;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Lowest OBS this plugin supports (docs/DESIGN.md, decision O2): the vendored headers.
const MIN_OBS: u32 = sys::LIBOBS_API_VER;

/// Name of the Tools menu item, the settings dialog and the program output.
const DISPLAY_NAME: &std::ffi::CStr = c"Teleport RS";

/// Settings file in the module config folder, written when OBS exits.
const CONFIG_FILE: &str = "obs-teleport-rs.json";

obs::declare_module!(
    load: load,
    unload: unload,
    name: c"obs-teleport-rs",
    description: c"Send scenes and sources between OBS instances on a LAN",
);

/// Module state. It is global because OBS's frontend callbacks are: the event
/// registration must be found again in `obs_module_unload`, and the Tools
/// menu item reaches the settings source through it.
static MODULE: Mutex<Module> = Mutex::new(Module {
    events: None,
    discovery: None,
    ui: None,
});

/// Re-applies the Tools settings when a canvas appears, goes or resets. The
/// work runs on its own thread: signals can fire with libobs locks held.
struct CanvasWatch {
    _signals: Vec<GlobalSignal>,
    _lifecycle: Arc<Lifecycle>,
}

impl CanvasWatch {
    fn new() -> CanvasWatch {
        let lifecycle = Arc::new(Lifecycle::new());
        let signals = [
            c"canvas_create",
            c"canvas_remove",
            c"canvas_video_reset",
            c"video_reset",
        ]
        .into_iter()
        .filter_map(|signal| {
            let lifecycle = lifecycle.clone();
            GlobalSignal::connect(signal, move || lifecycle.run(reapply_program))
        })
        .collect();
        CanvasWatch {
            _signals: signals,
            _lifecycle: lifecycle,
        }
    }
}

/// Applies the saved Tools settings again.
fn reapply_program() {
    let source = module().ui.as_ref().map(|ui| ui.settings.source());
    if let Some(source) = source {
        program::apply(source.settings().view());
    }
}

struct Module {
    events: Option<EventCallback>,
    /// One mDNS browser and announcer for every sender and receiver.
    discovery: Option<Arc<Discovery>>,
    /// Exists from `FINISHED_LOADING` to `EXIT`.
    ui: Option<Ui>,
}

struct Ui {
    settings: SourceHandle,
    // Dropped before `settings`: a queued re-apply reads them.
    canvases: Option<CanvasWatch>,
}

fn module() -> MutexGuard<'static, Module> {
    // A panic while holding the lock is caught by `obs::guard`; the state is
    // still consistent, so keep using it.
    MODULE.lock().unwrap_or_else(PoisonError::into_inner)
}

const ADVANCED: &std::ffi::CStr = c"advanced";
const ADVANCED_GROUP: &std::ffi::CStr = c"advanced-settings";

fn version_header<S: 'static>(props: &mut obs::Properties<S>) {
    props.add_info(
        c"plugin-version",
        &format!("Teleport RS v{VERSION}"),
        obs::InfoKind::Normal,
    );
}

/// The same disclosure and saved preference in every properties view.
fn advanced_group<S: 'static>(
    props: &mut obs::Properties<S>,
    build: impl FnOnce(&mut obs::Properties<S>),
) {
    props
        .add_bool(ADVANCED, "Show Advanced")
        .on_modified(|_, props, settings| {
            show_advanced(props, settings);
            true
        });
    props.add_group(ADVANCED_GROUP, "Advanced settings", build);
}

/// Shows the advanced settings while their box is ticked and itself shown:
/// the Tools dialog hides it while it sends nothing.
fn show_advanced(props: &obs::PropertiesView<'_>, settings: DataRef<'_>) {
    let offered = props.get(ADVANCED).is_some_and(|p| p.is_visible());
    if let Some(group) = props.get(ADVANCED_GROUP) {
        group.set_visible(offered && settings.bool(ADVANCED));
    }
}

/// The guide button at the end of every settings view: opens the README's
/// usage section.
fn help_link<S: 'static>(props: &mut obs::Properties<S>) {
    props
        .add_link(
            c"help",
            "Setup guide",
            "https://github.com/fredriklaason/obs-teleport-rs#use",
        )
        .long_description("Opens the Teleport RS guide in your browser.");
}

/// A list property of this machine's interface addresses, value "" for
/// `any` and the address otherwise.
fn interface_list<'p, S: 'static>(
    props: &'p mut obs::Properties<S>,
    name: &std::ffi::CStr,
    description: &str,
    any: &str,
) -> obs::Property<'p, S> {
    let mut list = props.add_list(name, description).item(any, "");
    for interface in engine::interfaces() {
        let ip = interface.ip.to_string();
        list = list.item(&format!("{} ({ip})", interface.name), &ip);
    }
    list
}

/// The process-wide discovery; `None` if it could not start.
fn discovery() -> Option<Arc<Discovery>> {
    module().discovery.clone()
}

fn load() -> bool {
    logger::init();
    // Capture timestamps from OBS are on this clock; the engine maps them
    // and its ping times on the same one (docs/DESIGN.md §7).
    engine::clock::set(obs::os_gettime_ns);
    let running = obs::runtime_version();
    let (major, minor, patch) = obs::version_parts(running);
    if running < MIN_OBS {
        let (min_major, min_minor, min_patch) = obs::version_parts(MIN_OBS);
        obs::log!(
            Level::Error,
            "OBS {major}.{minor}.{patch} is too old; version {VERSION} needs OBS {min_major}.{min_minor}.{min_patch} or newer. Not loading."
        );
        return false;
    }

    log::info!("version {VERSION} loaded");
    obs::register_input::<receiver::Receiver<receiver::Av>>();
    obs::register_input::<receiver::Receiver<receiver::AudioTrack>>();
    obs::register_filter::<sender::SenderFilter>(
        FilterKind::AudioVideo,
        sender::FILTER_ID,
        c"Teleport RS",
    );
    obs::register_filter::<sender::SenderFilter>(
        FilterKind::Video,
        sender::VIDEO_FILTER_ID,
        c"Teleport RS (Video)",
    );
    obs::register_filter::<sender::SenderFilter>(
        FilterKind::Audio,
        sender::AUDIO_FILTER_ID,
        c"Teleport RS (Audio)",
    );
    obs::register_view_filter::<any_source::AnySourceFilter>(
        any_source::ID,
        c"Teleport RS (Any Source)",
    );
    obs::register_output::<obs::TapOutput>();
    obs::register_output::<program::RawCanvasOutput>();
    obs::register_encoded_output::<program::EncodedCanvasOutput>();
    obs::register_settings_source::<program::SettingsDialog>();

    let discovery = match Discovery::new() {
        Ok(discovery) => Some(Arc::new(discovery)),
        Err(e) => {
            obs::log!(Level::Error, "mDNS discovery failed to start: {e}");
            None
        }
    };
    let mut module = module();
    module.discovery = discovery;
    module.events = Some(frontend::add_event_callback(on_frontend_event));
    drop(module);

    obs::log!(
        Level::Info,
        "version {VERSION} loaded on OBS {major}.{minor}.{patch}"
    );
    true
}

fn unload() {
    // Normally stopped at EXIT already. Without EXIT (a host with no
    // frontend) its threads must still end before the code unloads.
    program::shutdown();
    engine::media::jpeg::shutdown();
    let mut module = module();
    module.events = None;
    if let Some(ui) = module.ui.take() {
        // EXIT always precedes unload in the OBS app. If it did not, libobs
        // may already have freed these objects, so leak rather than release.
        obs::log!(Level::Warning, "frontend state left at unload; leaking it");
        std::mem::forget(ui);
    }
    // Sources, filters and outputs are destroyed before unload, so nothing
    // else uses discovery now.
    if let Some(discovery) = module.discovery.take() {
        discovery.shutdown();
    }
}

fn on_frontend_event(event: FrontendEvent) {
    match event {
        FrontendEvent::FinishedLoading => {
            frontend::add_tools_menu_item(DISPLAY_NAME, open_settings);
            let saved = obs::module_config_path(CONFIG_FILE).and_then(|p| Data::from_json_file(&p));
            let settings =
                SourceHandle::create_private(program::SETTINGS_ID, DISPLAY_NAME, saved.as_ref());
            match settings {
                Some(settings) => {
                    let source = settings.source();
                    module().ui = Some(Ui {
                        settings,
                        canvases: Some(CanvasWatch::new()),
                    });
                    program::apply(source.settings().view());
                }
                None => obs::log!(Level::Error, "could not create the settings source"),
            }
        }
        FrontendEvent::Exit => {
            let ui = module().ui.take();
            if let Some(mut ui) = ui {
                // Joins a running re-apply before the routes go.
                drop(ui.canvases.take());
                program::shutdown();
                obs::release_readback_cache();
                let settings = ui.settings.source().settings();
                // The dialog may still be open with a code typed in it.
                add_stream::forget(settings.view());
                let saved = obs::module_config_path(CONFIG_FILE)
                    .is_some_and(|path| settings.save_json_file(&path));
                drop(settings);
                if !saved {
                    obs::log!(Level::Warning, "could not save {CONFIG_FILE}");
                }
                drop(ui.settings);
            }
        }
        FrontendEvent::Other => {}
    }
}

/// Tools → Teleport RS.
fn open_settings() {
    let source = module().ui.as_ref().map(|ui| ui.settings.source());
    if let Some(source) = source {
        frontend::open_source_properties(source);
    }
}

//! Repository tasks: `cargo xtask <command>`.
//!
//! - `bundle [--release]`: build the plugin and lay it out the way OBS loads it.
//! - `smoke [--release] [--bundle <path>] [--libobs <path>]`: load the
//!   bundled plugin (or the bundle or plugin folder at `--bundle`) into a
//!   headless libobs from an installed OBS, check it registers every type,
//!   and stream video and audio through it (see `tone.rs`). With
//!   `--drift`, the steps up to OBS's latency run, then sound against
//!   picture with the sender's clock off, for about seven minutes.
//!   Use `--chaos 20s` for repeated source updates, destruction and
//!   (on macOS) camera and multitrack checks. See docs/RELIABILITY.md.
//!   `--any-source` runs only the Any Source filter's picture check (macOS).
//! - `package [--target <triple>]`: build a release package for users in
//!   `dist/` (see `package.rs`).
//!
//! Builds go to `CARGO_TARGET_DIR` when it is set, else `<workspace>/target`.

use std::env;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[cfg(target_os = "macos")]
mod any_source;
mod chaos;
mod obslog;
mod package;
mod relay;
#[cfg(target_os = "macos")]
mod split;
mod tone;
mod tools;

const PLUGIN: &str = "obs-teleport-rs";
const REPOSITORY: &str = "https://github.com/fredriklaason/obs-teleport-rs";
/// The plugin's identity: the macOS bundle identifier and `id` in
/// `manifest.json`. Never change it; OBS will match updates by it.
const PLUGIN_ID: &str = "com.obs-teleport-rs.plugin";

/// Source and filter types the plugin must register: (id, display name).
const SOURCE_TYPES: &[(&CStr, &str)] = &[
    (c"obs-teleport-rs-source", "Teleport RS"),
    (c"obs-teleport-rs-audio-source", "Teleport RS Audio Track"),
    (c"obs-teleport-rs-filter", "Teleport RS"),
    (c"obs-teleport-rs-video-filter", "Teleport RS (Video)"),
    (c"obs-teleport-rs-audio-filter", "Teleport RS (Audio)"),
    (c"obs-teleport-rs-view-filter", "Teleport RS (Any Source)"),
    (c"obs-teleport-rs-settings", "Teleport RS"),
];

/// Output types the plugin must register: (id, display name).
const OUTPUT_TYPES: &[(&CStr, &str)] = &[
    (c"obs-teleport-rs-tap-output", "Teleport RS (source)"),
    (c"obs-teleport-rs-output", "Teleport RS"),
    (c"obs-teleport-rs-encoded-output", "Teleport RS (encoded)"),
];

/// Instances created once each to exercise create → properties → destroy:
/// (type id, a property a modified callback hides at default settings).
const LIFECYCLE: &[(&CStr, &CStr)] = &[
    (c"obs-teleport-rs-settings", c"quality-warning"),
    // JPEG is the default codec, so the encoder choice is hidden.
    (c"obs-teleport-rs-settings", c"encoder"),
    (c"obs-teleport-rs-source", c"advanced-settings"),
    (c"obs-teleport-rs-audio-source", c"advanced-settings"),
    (c"obs-teleport-rs-filter", c"advanced-settings"),
    (c"obs-teleport-rs-video-filter", c"advanced-settings"),
    (c"obs-teleport-rs-audio-filter", c"advanced-settings"),
    (c"obs-teleport-rs-view-filter", c"advanced-settings"),
];

/// libobs's `OBS_SOURCE_VIDEO`, `OBS_SOURCE_AUDIO` and `OBS_SOURCE_ASYNC`.
const VIDEO: u32 = 1 << 0;
const AUDIO: u32 = 1 << 1;
const ASYNC: u32 = 1 << 2;

/// A list in OBS's Filters dialog.
#[derive(Clone, Copy, Debug, PartialEq)]
enum FilterList {
    AudioVideo,
    Effect,
}

/// Where OBS's Filters dialog offers each filter, for sources like these:
/// (source, its output flags, filter id, the list it must be in). A filter
/// in neither list cannot be added by hand at all.
const FILTER_LISTS: &[(&str, u32, &CStr, Option<FilterList>)] = &[
    // Windows Display Capture, Image, scenes and groups: no audio.
    (
        "Display Capture",
        VIDEO,
        c"obs-teleport-rs-view-filter",
        Some(FilterList::Effect),
    ),
    ("Display Capture", VIDEO, c"obs-teleport-rs-filter", None),
    // macOS Screen Capture, Game Capture with audio.
    (
        "Screen Capture",
        VIDEO | AUDIO,
        c"obs-teleport-rs-view-filter",
        Some(FilterList::Effect),
    ),
    (
        "Screen Capture",
        VIDEO | AUDIO,
        c"obs-teleport-rs-audio-filter",
        Some(FilterList::AudioVideo),
    ),
    // Video Capture Device, Media Source.
    (
        "camera",
        VIDEO | ASYNC | AUDIO,
        c"obs-teleport-rs-filter",
        Some(FilterList::AudioVideo),
    ),
    (
        "camera",
        VIDEO | ASYNC | AUDIO,
        c"obs-teleport-rs-video-filter",
        Some(FilterList::AudioVideo),
    ),
    (
        "camera",
        VIDEO | ASYNC | AUDIO,
        c"obs-teleport-rs-audio-filter",
        Some(FilterList::AudioVideo),
    ),
    (
        "camera",
        VIDEO | ASYNC | AUDIO,
        c"obs-teleport-rs-view-filter",
        Some(FilterList::Effect),
    ),
    (
        "camera without audio",
        VIDEO | ASYNC,
        c"obs-teleport-rs-filter",
        Some(FilterList::AudioVideo),
    ),
    (
        "microphone",
        AUDIO,
        c"obs-teleport-rs-audio-filter",
        Some(FilterList::AudioVideo),
    ),
];

/// The list OBS's Filters dialog offers a filter in, on a source with
/// `source` output flags: OBS's `filter_compatible` and the dialog's hiding
/// of a list (frontend/dialogs/OBSBasicFilters.cpp, OBS 32).
fn filter_list(source: u32, filter: u32) -> Option<FilterList> {
    let filter_video = filter & VIDEO != 0;
    let filter_async = filter & ASYNC != 0;
    let filter_audio = filter & AUDIO != 0;
    let audio = source & AUDIO != 0;
    let audio_only = source & VIDEO == 0;
    let async_source = source & ASYNC != 0;
    let audio_video = !((audio_only && filter_video)
        || (!audio && !async_source)
        || (filter_audio && !audio)
        || (!async_source && !filter_audio))
        && (filter_audio || filter_async);
    let effect = !audio_only && !filter_audio && !filter_async;
    match (audio_video, effect) {
        (true, _) => Some(FilterList::AudioVideo),
        (false, true) => Some(FilterList::Effect),
        (false, false) => None,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let release = args.iter().any(|a| a == "--release");
    let drift = args.iter().any(|a| a == "--drift");
    if matches!(
        args.first().map(String::as_str),
        Some("smoke") | Some(SMOKE_CHILD)
    ) && let Err(e) = chaos::Options::parse(&args)
    {
        eprintln!("xtask: {e}");
        return ExitCode::FAILURE;
    }
    let result = match args.first().map(String::as_str) {
        Some("bundle") => bundle(release).map(|path| println!("{}", path.display())),
        Some("smoke") => match flag_value(&args, "--bundle") {
            // An installed or packaged bundle, as users get it.
            Some(bundle) => smoke(&bundle, flag_value(&args, "--libobs"), drift),
            None => bundle(release)
                .and_then(|bundle| smoke(&bundle, flag_value(&args, "--libobs"), drift)),
        },
        Some("package") => {
            let target = flag_value(&args, "--target").map(|t| t.display().to_string());
            package::package(target.as_deref()).map(|path| println!("{}", path.display()))
        }
        Some(SMOKE_CHILD) => match (args.get(1), args.get(2)) {
            (Some(binary), Some(libobs)) => {
                smoke_in_process(Path::new(binary), Path::new(libobs), drift)
            }
            _ => Err("internal: smoke child needs <plugin binary> <libobs>".into()),
        },
        _ => Err(
            "usage: cargo xtask bundle [--release] | smoke [--release] [--bundle <path>] [--libobs <path>] [--drift] | package [--target <triple>]"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("xtask: {message}");
            ExitCode::FAILURE
        }
    }
}

fn flag_value(args: &[String], flag: &str) -> Option<PathBuf> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .to_path_buf()
}

/// Builds the cdylib for the host and returns the path OBS would load it
/// from: the `.plugin` bundle on macOS, the plugin folder on Linux and
/// Windows.
fn bundle(release: bool) -> Result<PathBuf, String> {
    let profile_dir = build(release, None)?;
    let os_arch = format!("{}-{}", env::consts::OS, env::consts::ARCH);
    lay_out(
        &profile_dir,
        &profile_dir.join(library_file(None)),
        &os_arch,
    )
}

/// Runs `cargo build` for the plugin and returns the directory the library
/// lands in.
fn build(release: bool, target: Option<&str>) -> Result<PathBuf, String> {
    let root = workspace_root();
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut build = Command::new(cargo);
    build
        .current_dir(&root)
        .args(["build", "--package", PLUGIN]);
    if release {
        build.arg("--release");
    }
    if let Some(target) = target {
        build.args(["--target", target]);
    }
    let status = build
        .status()
        .map_err(|e| format!("running cargo build: {e}"))?;
    if !status.success() {
        return Err("cargo build failed".into());
    }

    // A relative CARGO_TARGET_DIR is relative to where cargo ran: `root`.
    let mut dir = env::var_os("CARGO_TARGET_DIR")
        .map(|dir| root.join(dir))
        .unwrap_or_else(|| root.join("target"));
    if let Some(target) = target {
        dir.push(target);
    }
    dir.push(if release { "release" } else { "debug" });
    Ok(dir)
}

/// The library cargo builds for `target` (the host if `None`).
fn library_file(target: Option<&str>) -> String {
    let lib_name = PLUGIN.replace('-', "_");
    let os = target.map_or(env::consts::OS, |t| {
        if t.contains("apple") {
            "macos"
        } else if t.contains("windows") {
            "windows"
        } else {
            "linux"
        }
    });
    match os {
        "macos" => format!("lib{lib_name}.dylib"),
        "windows" => format!("{lib_name}.dll"),
        _ => format!("lib{lib_name}.so"),
    }
}

/// Lays `library` out in `dir` the way OBS loads it and returns the bundle or
/// plugin folder. The OS is the host's: macOS bundles are signed here.
fn lay_out(dir: &Path, library: &Path, os_arch: &str) -> Result<PathBuf, String> {
    if cfg!(target_os = "macos") {
        let bundle = dir.join(format!("{PLUGIN}.plugin"));
        let macos = bundle.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).map_err(|e| e.to_string())?;
        copy(library, &macos.join(PLUGIN))?;
        std::fs::write(bundle.join("Contents/Info.plist"), info_plist())
            .map_err(|e| e.to_string())?;
        // Written before signing: the signature seals Resources.
        write_manifest(&bundle.join("Contents/Resources"), os_arch)?;
        let signed = Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .arg(&bundle)
            .status()
            .map_err(|e| format!("running codesign: {e}"))?;
        if !signed.success() {
            return Err("ad-hoc codesign failed".into());
        }
        Ok(bundle)
    } else {
        let extension = if cfg!(target_os = "windows") {
            "dll"
        } else {
            "so"
        };
        // Both layouts in one folder. OBS 33 loads `<plugin>/<plugin>.<ext>`
        // and skips the copy in `bin/64bit`; OBS 32 knows only `bin/64bit`,
        // which OBS 33 flags as legacy and OBS 34 will stop loading.
        let folder = dir.join(PLUGIN);
        let bin = folder.join("bin/64bit");
        std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
        let file = format!("{PLUGIN}.{extension}");
        copy(library, &folder.join(&file))?;
        copy(library, &bin.join(&file))?;
        write_manifest(&folder.join("data"), os_arch)?;
        Ok(folder)
    }
}

/// `manifest.json` in the plugin's data folder. OBS 32 reads it for the
/// name and version its Plugin Manager shows (`obs_module_load_metadata`),
/// and it identifies the plugin to OBS's plugin catalog once that exists.
/// `id` must never change: it is how OBS will tell this plugin apart.
fn write_manifest(data: &Path, os_arch: &str) -> Result<(), String> {
    std::fs::create_dir_all(data).map_err(|e| e.to_string())?;
    let manifest = format!(
        r#"{{
  "id": "{PLUGIN_ID}",
  "name": "{PLUGIN}",
  "display_name": "Teleport RS",
  "version": "{version}",
  "os_arch": "{os_arch}",
  "description": "Send scenes and sources between OBS instances on a LAN",
  "long_description": "Sends video and audio between OBS Studio instances on a local network: a whole output, a scene or a single source, to a Teleport RS source on another machine.",
  "urls": {{
    "repository": "{REPOSITORY}",
    "website": "{REPOSITORY}",
    "support": "{REPOSITORY}/issues"
  }},
  "has_banner": false,
  "has_icon": false
}}
"#,
        version = env!("CARGO_PKG_VERSION")
    );
    let path = data.join("manifest.json");
    std::fs::write(&path, manifest).map_err(|e| format!("writing {}: {e}", path.display()))
}

fn copy(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::copy(from, to)
        .map(|_| ())
        .map_err(|e| format!("copy {} → {}: {e}", from.display(), to.display()))
}

fn info_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple Computer//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key>
	<string>{PLUGIN}</string>
	<key>CFBundleIdentifier</key>
	<string>{PLUGIN_ID}</string>
	<key>CFBundlePackageType</key>
	<string>BNDL</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
</dict>
</plist>
"#,
        version = env!("CARGO_PKG_VERSION")
    )
}

fn default_libobs() -> Option<PathBuf> {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &["/Applications/OBS.app/Contents/Frameworks/libobs.framework/libobs"]
    } else if cfg!(target_os = "windows") {
        &["C:\\Program Files\\obs-studio\\bin\\64bit\\obs.dll"]
    } else {
        &[
            "/usr/lib/x86_64-linux-gnu/libobs.so.0",
            "/usr/lib/aarch64-linux-gnu/libobs.so.0",
            "/usr/lib/libobs.so.0",
        ]
    };
    candidates.iter().map(PathBuf::from).find(|p| p.exists())
}

const SMOKE_CHILD: &str = "__smoke-child";

/// Runs the smoke test in a child process whose library search path points at
/// the OBS install, so libobs resolves OBS's own FFmpeg and not, for example,
/// a Homebrew one (libobs's rpath is relative to the OBS executable).
fn smoke(bundle: &Path, libobs: Option<PathBuf>, drift: bool) -> Result<(), String> {
    let libobs = libobs
        .or_else(default_libobs)
        .ok_or("no libobs found; pass --libobs <path>")?;
    let binary = if cfg!(target_os = "macos") {
        bundle.join("Contents/MacOS").join(PLUGIN)
    } else if cfg!(target_os = "windows") {
        bundle.join(format!("{PLUGIN}.dll"))
    } else {
        bundle.join(format!("{PLUGIN}.so"))
    };

    let mut child = Command::new(env::current_exe().map_err(|e| e.to_string())?);
    child.arg(SMOKE_CHILD).arg(&binary).arg(&libobs);
    if drift {
        child.arg("--drift");
    }
    let args: Vec<_> = env::args().skip(1).collect();
    let options = chaos::Options::parse(&args)?;
    for flag in ["--lifecycle", "--chaos"] {
        if let Some(value) = flag_value(&args, flag) {
            child.arg(flag).arg(value);
        }
    }
    for flag in ["--multitrack", "--camera-chaos", "--any-source"] {
        if args.iter().any(|a| a == flag) {
            child.arg(flag);
        }
    }
    if cfg!(target_os = "macos") {
        let frameworks = libobs
            .ancestors()
            .find(|p| p.ends_with("Frameworks"))
            .ok_or("libobs is not inside an OBS.app Frameworks folder")?;
        child
            .env("DYLD_LIBRARY_PATH", frameworks)
            .env("DYLD_FRAMEWORK_PATH", frameworks);
    } else if cfg!(target_os = "windows") {
        let bin = libobs.parent().ok_or("libobs has no parent folder")?;
        let path = env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin.to_path_buf()];
        paths.extend(env::split_paths(&path));
        child.env("PATH", env::join_paths(paths).map_err(|e| e.to_string())?);
    }
    let status = if options.enabled() {
        let mut running = child.spawn().map_err(|e| e.to_string())?;
        let deadline = std::time::Instant::now() + options.timeout();
        loop {
            if let Some(status) = running.try_wait().map_err(|e| e.to_string())? {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = running.kill();
                let _ = running.wait();
                return Err("chaos child did not finish before its shutdown deadline".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    } else {
        child
            .status()
            .map_err(|e| format!("running smoke child: {e}"))?
    };
    if status.success() {
        Ok(())
    } else {
        Err(format!("smoke test failed ({status})"))
    }
}

/// Starts libobs without a UI or graphics, loads the plugin the way OBS does
/// (`obs_open_module` + `obs_init_module`), checks every registered type, and
/// runs one instance of each source type through create → properties → release.
/// Module config goes to a temporary directory, so no OBS profile is touched.
fn smoke_in_process(binary: &Path, libobs: &Path, drift: bool) -> Result<(), String> {
    let config = env::temp_dir().join(format!("{PLUGIN}-smoke-{}", std::process::id()));
    std::fs::create_dir_all(&config).map_err(|e| e.to_string())?;
    // SAFETY: see `run_smoke`.
    let outcome = unsafe { run_smoke(binary, libobs, &config, drift) };
    let _ = std::fs::remove_dir_all(&config);

    let report = outcome?;
    println!(
        "smoke ok: {} loaded into {}\n{report}",
        binary.display(),
        libobs.display()
    );
    Ok(())
}

/// The frontend library that ships next to libobs in an OBS install.
fn frontend_library(libobs: &Path) -> Option<PathBuf> {
    let path = if cfg!(target_os = "macos") {
        libobs
            .ancestors()
            .find(|p| p.ends_with("Frameworks"))?
            .join("obs-frontend-api.dylib")
    } else if cfg!(target_os = "windows") {
        libobs.parent()?.join("obs-frontend-api.dll")
    } else {
        libobs.parent()?.join("libobs-frontend-api.so.0")
    };
    path.exists().then_some(path)
}

/// Opens a library with its symbols in the global namespace, as they are when
/// the OBS executable links it: the plugin resolves libobs and frontend
/// symbols from there.
///
/// # Safety
/// Runs the library's initialisers.
unsafe fn open_global(path: &Path) -> Result<libloading::Library, String> {
    #[cfg(unix)]
    // SAFETY: per the function contract.
    let lib = unsafe {
        libloading::os::unix::Library::open(
            Some(path),
            libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_GLOBAL,
        )
    }
    .map(Into::into);
    #[cfg(windows)]
    // SAFETY: per the function contract.
    let lib = unsafe { libloading::Library::new(path) };
    lib.map_err(|e| format!("loading {}: {e}", path.display()))
}

type Startup = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void) -> bool;
type OpenModule = unsafe extern "C" fn(*mut *mut c_void, *const c_char, *const c_char) -> c_int;
type InitModule = unsafe extern "C" fn(*mut c_void) -> bool;
type ModuleString = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type DisplayName = unsafe extern "C" fn(*const c_char) -> *const c_char;
type TypeFlags = unsafe extern "C" fn(*const c_char) -> u32;
type SceneCreate = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type CreatePrivate = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void) -> *mut c_void;
type Unary = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type Release = unsafe extern "C" fn(*mut c_void);
type PropertiesGet = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type PropertyVisible = unsafe extern "C" fn(*mut c_void) -> bool;
type PropertyCallback = unsafe extern "C" fn(*mut c_void, *mut c_void) -> bool;
type PropertyTextType = unsafe extern "C" fn(*mut c_void) -> c_int;
type DataGetInt = unsafe extern "C" fn(*mut c_void, *const c_char) -> i64;
type DataCreate = unsafe extern "C" fn() -> *mut c_void;
type DataSetInt = unsafe extern "C" fn(*mut c_void, *const c_char, i64);
type DataSetString = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char);
type PropertyDescription = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type DataGetString = unsafe extern "C" fn(*mut c_void, *const c_char) -> *const c_char;
type Shutdown = unsafe extern "C" fn();
/// `struct obs_audio_info`.
#[repr(C)]
struct AudioInfo {
    samples_per_sec: u32,
    speakers: c_int,
}
type ResetAudio = unsafe extern "C" fn(*const AudioInfo) -> bool;
type FilterAdd = unsafe extern "C" fn(*mut c_void, *mut c_void);
type DataSetBool = unsafe extern "C" fn(*mut c_void, *const c_char, bool);
type SourceUpdate = unsafe extern "C" fn(*mut c_void, *mut c_void);
type SetEnabled = unsafe extern "C" fn(*mut c_void, bool);
type PostLoad = unsafe extern "C" fn();
type DataGetBool = unsafe extern "C" fn(*mut c_void, *const c_char) -> bool;
type GetMixers = unsafe extern "C" fn(*mut c_void) -> u32;
type SetMixers = unsafe extern "C" fn(*mut c_void, u32);
type GetMonitoringEnabled = unsafe extern "C" fn(*mut c_void) -> bool;
type GetMonitoringType = unsafe extern "C" fn(*mut c_void) -> c_int;
type ResetVideo = unsafe extern "C" fn(*mut VideoInfo) -> c_int;
type SetLogHandler = unsafe extern "C" fn(
    Option<unsafe extern "C" fn(c_int, *const c_char, *mut c_void, *mut c_void)>,
    *mut c_void,
);

/// `struct obs_video_info`.
#[repr(C)]
struct VideoInfo {
    graphics_module: *const c_char,
    fps_num: u32,
    fps_den: u32,
    base_width: u32,
    base_height: u32,
    output_width: u32,
    output_height: u32,
    output_format: c_int,
    adapter: u32,
    gpu_conversion: bool,
    colorspace: c_int,
    range: c_int,
    scale_type: c_int,
}

struct Api {
    create_private: CreatePrivate,
    source_properties: Unary,
    properties_first: Unary,
    properties_get: PropertiesGet,
    property_visible: PropertyVisible,
    property_modified: PropertyCallback,
    button_clicked: PropertyCallback,
    text_type: PropertyTextType,
    properties_destroy: Release,
    source_settings: Unary,
    data_get_int: DataGetInt,
    data_get_string: DataGetString,
    data_release: Release,
    source_release: Release,
    data_create: DataCreate,
    data_set_int: DataSetInt,
    data_set_string: DataSetString,
    property_description: PropertyDescription,
    filter_add: FilterAdd,
    data_set_bool: DataSetBool,
    source_update: SourceUpdate,
    post_load_modules: PostLoad,
    encoder_name: DisplayName,
    data_get_bool: DataGetBool,
    get_mixers: GetMixers,
    set_mixers: SetMixers,
    monitoring_enabled: Option<GetMonitoringEnabled>,
    monitoring_type: GetMonitoringType,
    scene_create: SceneCreate,
    scene_source: Unary,
    scene_release: Release,
    filter_parent: Unary,
    filter_remove: FilterAdd,
    set_enabled: SetEnabled,
}

/// # Safety
/// `F` must be the symbol's signature in the OBS 32 headers.
unsafe fn func<F: Copy>(lib: &libloading::Library, name: &[u8]) -> Result<F, String> {
    // SAFETY: per the function contract.
    unsafe { lib.get::<F>(name) }
        .map(|s| *s)
        .map_err(|e| format!("libobs symbol {}: {e}", String::from_utf8_lossy(name)))
}
/// # Safety
/// `libobs` must be an OBS 32 libobs: its symbols are called with the
/// signatures from the vendored headers, in the order libobs requires
/// (startup → modules → shutdown).
unsafe fn run_smoke(
    binary: &Path,
    libobs: &Path,
    config: &Path,
    drift: bool,
) -> Result<String, String> {
    /// `SPEAKERS_STEREO` in `enum speaker_layout`.
    const SPEAKERS_STEREO: c_int = 2;

    let cstr = |p: &Path| CString::new(p.to_string_lossy().as_bytes()).expect("path without NUL");
    let (config_c, binary_c) = (cstr(config), cstr(binary));
    // Where OBS looks for the plugin's data, `manifest.json` included:
    // `Contents/Resources` in the bundle, else `<plugin>/data` beside
    // `<plugin>/<plugin>.<ext>` (OBS 33's layout, which the smoke test loads).
    let data = if cfg!(target_os = "macos") {
        binary
            .parent()
            .and_then(Path::parent)
            .map(|c| c.join("Resources"))
    } else {
        binary.parent().map(|p| p.join("data"))
    }
    .ok_or("the plugin binary is not inside a plugin folder")?;
    let data_c = cstr(&data);

    // SAFETY: libobs is an OBS 32 libobs (function contract).
    let lib = unsafe { open_global(libobs) }?;
    // The plugin binds `obs_frontend_*` when it loads (macOS uses
    // `-undefined dynamic_lookup`), so the frontend library must already be
    // global, as it is inside the OBS app. It stays loaded past shutdown,
    // where the plugin removes its frontend callback.
    let frontend_path = frontend_library(libobs).ok_or("no obs-frontend-api next to libobs")?;
    // SAFETY: the frontend library of the same OBS install.
    let frontend = unsafe { open_global(&frontend_path) }?;

    // SAFETY: in every `func` call, each alias is the symbol's signature in the
    // OBS 32 headers; `lib` stays loaded until this function returns.
    let (startup, open_module, init_module, shutdown): (Startup, OpenModule, InitModule, Shutdown) = unsafe {
        (
            func(&lib, b"obs_startup")?,
            func(&lib, b"obs_open_module")?,
            func(&lib, b"obs_init_module")?,
            func(&lib, b"obs_shutdown")?,
        )
    };
    // SAFETY: as above.
    let reset_audio: ResetAudio = unsafe { func(&lib, b"obs_reset_audio")? };
    // SAFETY: as above.
    let (reset_video, set_log_handler): (ResetVideo, SetLogHandler) = unsafe {
        (
            func(&lib, b"obs_reset_video")?,
            func(&lib, b"base_set_log_handler")?,
        )
    };
    // SAFETY: `set_log_handler` is base_set_log_handler.
    unsafe { obslog::install(set_log_handler) };
    // SAFETY: as above.
    let (module_name, module_version): (ModuleString, ModuleString) = unsafe {
        (
            func(&lib, b"obs_get_module_name")?,
            func(&lib, b"obs_get_module_version")?,
        )
    };
    // SAFETY: as above.
    let (source_name, output_name): (DisplayName, DisplayName) = unsafe {
        (
            func(&lib, b"obs_source_get_display_name")?,
            func(&lib, b"obs_output_get_display_name")?,
        )
    };
    // SAFETY: as above.
    let type_flags: TypeFlags = unsafe { func(&lib, b"obs_get_source_output_flags")? };
    // SAFETY: as above.
    let api = unsafe {
        Api {
            create_private: func(&lib, b"obs_source_create_private")?,
            source_properties: func(&lib, b"obs_source_properties")?,
            properties_first: func(&lib, b"obs_properties_first")?,
            properties_get: func(&lib, b"obs_properties_get")?,
            property_visible: func(&lib, b"obs_property_visible")?,
            property_modified: func(&lib, b"obs_property_modified")?,
            button_clicked: func(&lib, b"obs_property_button_clicked")?,
            text_type: func(&lib, b"obs_property_text_type")?,
            properties_destroy: func(&lib, b"obs_properties_destroy")?,
            source_settings: func(&lib, b"obs_source_get_settings")?,
            data_get_int: func(&lib, b"obs_data_get_int")?,
            data_get_string: func(&lib, b"obs_data_get_string")?,
            data_release: func(&lib, b"obs_data_release")?,
            source_release: func(&lib, b"obs_source_release")?,
            data_create: func(&lib, b"obs_data_create")?,
            data_set_int: func(&lib, b"obs_data_set_int")?,
            data_set_string: func(&lib, b"obs_data_set_string")?,
            property_description: func(&lib, b"obs_property_description")?,
            filter_add: func(&lib, b"obs_source_filter_add")?,
            data_set_bool: func(&lib, b"obs_data_set_bool")?,
            source_update: func(&lib, b"obs_source_update")?,
            post_load_modules: func(&lib, b"obs_post_load_modules")?,
            encoder_name: func(&lib, b"obs_encoder_get_display_name")?,
            data_get_bool: func(&lib, b"obs_data_get_bool")?,
            get_mixers: func(&lib, b"obs_source_get_audio_mixers")?,
            set_mixers: func(&lib, b"obs_source_set_audio_mixers")?,
            // OBS 33 and newer; OBS 32 has only the type.
            monitoring_enabled: func(&lib, b"obs_source_get_monitoring_enabled").ok(),
            monitoring_type: func(&lib, b"obs_source_get_monitoring_type")?,
            scene_create: func(&lib, b"obs_scene_create_private")?,
            scene_source: func(&lib, b"obs_scene_get_source")?,
            scene_release: func(&lib, b"obs_scene_release")?,
            filter_parent: func(&lib, b"obs_filter_get_parent")?,
            filter_remove: func(&lib, b"obs_source_filter_remove")?,
            set_enabled: func(&lib, b"obs_source_set_enabled")?,
        }
    };

    /// Checks one registered type's display name.
    /// The name and version libobs read from the plugin's `manifest.json`;
    /// without one, the name falls back to `obs_module_name` and the version
    /// is null.
    fn check_manifest(name: *const c_char, version: *const c_char) -> Result<String, String> {
        // SAFETY: libobs returns NUL-terminated strings owned by the module.
        let read = |s: *const c_char| {
            (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
        };
        let (name, version) = (read(name), read(version));
        let expected = (Some("Teleport RS"), Some(env!("CARGO_PKG_VERSION")));
        if (name.as_deref(), version.as_deref()) == expected {
            Ok(format!(
                "  manifest.json: {:?} {:?}",
                expected.0.unwrap_or_default(),
                expected.1.unwrap_or_default()
            ))
        } else {
            Err(format!(
                "libobs reports the module as {name:?} version {version:?}, expected {:?} {:?}; is manifest.json in the data folder?",
                expected.0.unwrap_or_default(),
                expected.1.unwrap_or_default()
            ))
        }
    }

    fn check_filter_list(
        flags: u32,
        (source, source_flags, id, expected): &(&str, u32, &CStr, Option<FilterList>),
    ) -> Result<String, String> {
        let list = filter_list(*source_flags, flags);
        if list == *expected {
            Ok(format!("  filter {id:?} on {source}: {list:?}"))
        } else {
            Err(format!(
                "OBS's Filters dialog offers {id:?} on {source} in {list:?}, expected {expected:?}"
            ))
        }
    }

    fn check_name(
        kind: &str,
        name: *const c_char,
        id: &CStr,
        expected: &str,
    ) -> Result<String, String> {
        if name.is_null() {
            return Err(format!("{kind} type {id:?} is not registered"));
        }
        // SAFETY: OBS returns a NUL-terminated name owned by the type.
        let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
        if name == expected {
            Ok(format!("  {kind} {id:?} = {name:?}"))
        } else {
            Err(format!(
                "{kind} type {id:?} is named {name:?}, expected {expected:?}"
            ))
        }
    }

    /// Creates a private source of type `id`, builds its properties (which
    /// runs their modified callbacks), checks the callbacks hid `hidden`,
    /// and releases both.
    ///
    /// # Safety
    /// libobs is started and the plugin loaded.
    /// Adds "Teleport RS (Any Source)" to a scene, which has no audio:
    /// libobs drops a filter whose flags don't fit its parent's, as it did
    /// while the filter declared audio.
    unsafe fn any_source_on_scene(api: &Api) -> Result<String, String> {
        // SAFETY: libobs is running; every pointer passed is one libobs
        // just returned and has not released.
        unsafe {
            let scene = (api.scene_create)(c"smoke scene".as_ptr());
            if scene.is_null() {
                return Err("could not create a scene".into());
            }
            let source = (api.scene_source)(scene);
            let filter = (api.create_private)(
                c"obs-teleport-rs-view-filter".as_ptr(),
                c"smoke any source".as_ptr(),
                std::ptr::null_mut(),
            );
            if filter.is_null() {
                (api.scene_release)(scene);
                return Err("could not create a Teleport RS (Any Source) filter".into());
            }
            (api.filter_add)(source, filter);
            let attached = (api.filter_parent)(filter) == source;
            if attached {
                (api.filter_remove)(source, filter);
            }
            (api.source_release)(filter);
            (api.scene_release)(scene);
            if attached {
                Ok("  Teleport RS (Any Source) attaches to a scene".into())
            } else {
                Err("libobs refused Teleport RS (Any Source) on a scene".into())
            }
        }
    }

    /// Exercise the same cross-group callbacks as the properties dialog,
    /// without applying any edits to the running source.
    ///
    /// # Safety
    /// The source and its properties are alive for the call.
    unsafe fn check_controls(
        api: &Api,
        id: &CStr,
        source: *mut c_void,
        props: *mut c_void,
    ) -> Result<(), String> {
        // SAFETY: all property pointers belong to props. The scratch settings
        // live until the modified callbacks have returned.
        unsafe {
            let get = |key: &CStr| (api.properties_get)(props, key.as_ptr());
            let visible = |key: &CStr| !get(key).is_null() && (api.property_visible)(get(key));
            let header = (api.properties_first)(props);
            if header.is_null() || !(api.property_visible)(header) {
                return Err(format!("{id:?}: missing visible version header"));
            }
            let label = (api.property_description)(header);
            let expected = concat!("Teleport RS v", env!("CARGO_PKG_VERSION"));
            if label.is_null() || CStr::from_ptr(label).to_bytes() != expected.as_bytes() {
                return Err(format!(
                    "{id:?}: expected first property to read {expected:?}"
                ));
            }
            let code = get(c"pairing-code");
            const OBS_TEXT_PASSWORD: c_int = 1;
            if code.is_null() || (api.text_type)(code) != OBS_TEXT_PASSWORD {
                return Err(format!("{id:?}: pairing code missing or unmasked"));
            }
            if !visible(c"refresh") || !(api.button_clicked)(get(c"refresh"), source) {
                return Err(format!("{id:?}: Refresh did not rebuild the properties"));
            }
            if id == c"obs-teleport-rs-audio-filter"
                && (visible(c"quality") || visible(c"adaptive-quality"))
            {
                return Err("audio filter offers video quality controls".into());
            }
            let settings = (api.data_create)();
            if id == c"obs-teleport-rs-settings" {
                // Its settings show only while it sends.
                (api.data_set_bool)(settings, c"enabled".as_ptr(), true);
                (api.property_modified)(get(c"enabled"), settings);
            }
            (api.data_set_bool)(settings, c"advanced".as_ptr(), true);
            (api.property_modified)(get(c"advanced"), settings);
            let network = if id.to_bytes().ends_with(b"-source") {
                c"manual-address"
            } else {
                c"port"
            };
            let advanced = visible(c"advanced-settings") && visible(network);
            let mut quality = true;
            if id == c"obs-teleport-rs-settings" {
                (api.data_set_int)(settings, c"quality".as_ptr(), 95);
                (api.property_modified)(get(c"quality"), settings);
                quality = visible(c"quality-warning") && !visible(c"adaptive-bitrate");
                (api.data_set_string)(settings, c"codec".as_ptr(), c"hevc".as_ptr());
                (api.property_modified)(get(c"codec"), settings);
                quality &= !visible(c"quality-warning")
                    && !visible(c"quality")
                    && visible(c"encoder")
                    && visible(c"adaptive-bitrate");
                (api.data_set_string)(settings, c"codec".as_ptr(), c"h264".as_ptr());
                (api.property_modified)(get(c"codec"), settings);
                quality &= visible(c"adaptive-bitrate") && !visible(c"adaptive-quality");
                (api.data_set_string)(settings, c"codec".as_ptr(), c"jpeg".as_ptr());
                (api.property_modified)(get(c"codec"), settings);
                quality &= !visible(c"adaptive-bitrate") && visible(c"adaptive-quality");
            }
            (api.data_release)(settings);
            if !advanced || !quality {
                return Err(format!(
                    "{id:?}: advanced controls correct: {advanced}, codec controls correct: {quality}"
                ));
            }
            Ok(())
        }
    }

    unsafe fn lifecycle(api: &Api, id: &CStr, hidden: &CStr) -> Result<String, String> {
        // SAFETY: libobs is running; every pointer passed is one
        // libobs just returned and has not released.
        unsafe {
            let source = (api.create_private)(id.as_ptr(), c"smoke".as_ptr(), std::ptr::null_mut());
            if source.is_null() {
                return Err(format!("could not create a {id:?} source"));
            }
            let settings = (api.source_settings)(source);
            let quality = (api.data_get_int)(settings, c"quality".as_ptr());
            let adaptive = (api.data_get_bool)(settings, c"adaptive-quality".as_ptr());
            let immediate = (api.data_get_bool)(settings, c"unbuffered".as_ptr());
            let fast = (api.data_get_bool)(settings, c"fast-capture".as_ptr());
            let program = id == c"obs-teleport-rs-settings";
            let jpeg = program
                && CStr::from_ptr((api.data_get_string)(settings, c"codec".as_ptr())) == c"jpeg";
            (api.data_release)(settings);

            let props = (api.source_properties)(source);
            let result = if props.is_null() {
                Err(format!("{id:?} returned no properties"))
            } else {
                let property = (api.properties_get)(props, hidden.as_ptr());
                let result = if property.is_null() {
                    Err(format!("{id:?} has no {hidden:?} property"))
                } else if (api.property_visible)(property) {
                    Err(format!(
                        "{id:?}: {hidden:?} visible at default settings; its modified callback did not run"
                    ))
                } else if id == c"obs-teleport-rs-source" && immediate {
                    Err(format!("{id:?}: expected buffered playback by default"))
                } else if program && (!jpeg || !fast) {
                    Err(format!(
                        "{id:?}: expected JPEG and Faster Frame Capture by default"
                    ))
                } else if !id.to_bytes().ends_with(b"-source") && (quality != 90 || adaptive) {
                    Err(format!(
                        "{id:?}: expected fixed quality 90, got {quality}, adaptive={adaptive}"
                    ))
                } else {
                    check_controls(api, id, source, props).map(|()| format!(
                        "  {id:?}: defaults hid {hidden:?}, checked pairing, Refresh and Show Advanced"
                    ))
                };
                (api.properties_destroy)(props);
                result
            };
            (api.source_release)(source);
            result
        }
    }

    /// Starts a sender filter on a fixed local port and a receiver source
    /// pointed at it by manual address, and waits until the receiver's status
    /// property reports the connection.
    ///
    /// # Safety
    /// libobs is started and the plugin loaded.
    unsafe fn connect(api: &Api) -> Result<String, String> {
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_err(|e| format!("no free port: {e}"))?
            .port();
        let address = CString::new(format!("127.0.0.1:{port}")).expect("no NUL");
        // SAFETY: libobs is running; every pointer passed is one libobs just
        // returned and has not released.
        unsafe {
            let settings = (api.data_create)();
            (api.data_set_int)(settings, c"port".as_ptr(), i64::from(port));
            // On no source, so it has none to be named after.
            (api.data_set_string)(settings, c"identifier".as_ptr(), c"smoke sender".as_ptr());
            // Paired, so the smoke covers the encrypted path end to end.
            (api.data_set_string)(settings, c"security".as_ptr(), c"paired".as_ptr());
            let sender = (api.create_private)(
                c"obs-teleport-rs-filter".as_ptr(),
                c"smoke sender".as_ptr(),
                settings,
            );
            (api.data_release)(settings);
            // The sender generated a code into its settings, and the
            // receiver needs it.
            let sender_settings = (api.source_settings)(sender);
            let code = CStr::from_ptr((api.data_get_string)(
                sender_settings,
                c"pairing-code".as_ptr(),
            ))
            .to_owned();
            (api.data_release)(sender_settings);
            if code.is_empty() {
                (api.source_release)(sender);
                return Err("the sender filter has no pairing code".into());
            }

            let settings = (api.data_create)();
            (api.data_set_string)(settings, c"manual-address".as_ptr(), address.as_ptr());
            (api.data_set_string)(settings, c"pairing-code".as_ptr(), code.as_ptr());
            let receiver = (api.create_private)(
                c"obs-teleport-rs-source".as_ptr(),
                c"smoke receiver".as_ptr(),
                settings,
            );
            (api.data_release)(settings);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let status = loop {
                let props = (api.source_properties)(receiver);
                let property = (api.properties_get)(props, c"status".as_ptr());
                let text = if property.is_null() {
                    String::new()
                } else {
                    let raw = (api.property_description)(property);
                    if raw.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(raw).to_string_lossy().into_owned()
                    }
                };
                (api.properties_destroy)(props);
                if text.contains("<b>Receiving</b>") || std::time::Instant::now() > deadline {
                    break text;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            };

            // libobs destroys released sources on its own thread; the engine's
            // Drop joins every thread there, and shutdown waits for it.
            (api.source_release)(receiver);
            (api.source_release)(sender);

            if status.contains("<b>Receiving</b>") {
                Ok(format!(
                    "  receiver source connected to sender filter at {}: {status:?}",
                    address.to_string_lossy()
                ))
            } else {
                Err(format!(
                    "receiver never connected to {address:?}; status {status:?}"
                ))
            }
        }
    }

    /// Edits a Teleport RS (Audio) filter the way the Filters dialog does:
    /// a new Stream Name must reach the running sender without a restart
    /// of OBS, and turning the filter's eye icon off must stop its sender
    /// (its port closes) until it is turned back on.
    ///
    /// # Safety
    /// libobs is started and the plugin loaded.
    unsafe fn filter_follows_edits(api: &Api) -> Result<String, String> {
        use std::net::{SocketAddr, TcpStream};
        use std::time::{Duration, Instant};

        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_err(|e| format!("no free port: {e}"))?
            .port();
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let open = || TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok();
        // SAFETY: libobs is running; `filter` is the live source created below.
        let status = |filter: *mut c_void| unsafe {
            let props = (api.source_properties)(filter);
            let property = (api.properties_get)(props, c"receivers".as_ptr());
            let raw = if property.is_null() {
                std::ptr::null()
            } else {
                (api.property_description)(property)
            };
            let text = if raw.is_null() {
                String::new()
            } else {
                CStr::from_ptr(raw).to_string_lossy().into_owned()
            };
            (api.properties_destroy)(props);
            text
        };
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done() {
                if Instant::now() > deadline {
                    return Err(format!("{what} within 5 s"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(())
        };

        // SAFETY: libobs is running; every pointer passed is one libobs just
        // returned and has not released.
        let filter = unsafe {
            let settings = (api.data_create)();
            (api.data_set_int)(settings, c"port".as_ptr(), i64::from(port));
            (api.data_set_string)(settings, c"identifier".as_ptr(), c"smoke before".as_ptr());
            let filter = (api.create_private)(
                c"obs-teleport-rs-audio-filter".as_ptr(),
                c"smoke edited sender".as_ptr(),
                settings,
            );
            (api.data_release)(settings);
            filter
        };
        if filter.is_null() {
            return Err("could not create the audio filter".into());
        }
        let result = (|| {
            wait("the sender never started", &|| {
                status(filter).contains("smoke before")
            })?;
            let edited = Instant::now();
            // SAFETY: as above.
            unsafe {
                let settings = (api.data_create)();
                (api.data_set_string)(settings, c"identifier".as_ptr(), c"smoke after".as_ptr());
                (api.source_update)(filter, settings);
                (api.data_release)(settings);
            }
            wait("the new Stream Name never reached the sender", &|| {
                status(filter).contains("smoke after")
            })?;
            let renamed = edited.elapsed();

            // SAFETY: as above.
            unsafe { (api.set_enabled)(filter, false) };
            wait("hiding the filter did not stop its sender", &|| !open())?;
            let hidden = status(filter);
            if hidden != "Not sending while this filter is hidden." {
                return Err(format!("a hidden filter reports {hidden:?}"));
            }
            // SAFETY: as above.
            unsafe { (api.set_enabled)(filter, true) };
            wait("showing the filter did not start its sender again", &|| {
                open() && status(filter).contains("smoke after")
            })?;
            Ok(format!(
                "  sender filter follows edits: renamed {} ms after the edit, port {port} closed while hidden and open again when shown",
                renamed.as_millis()
            ))
        })();
        // SAFETY: created above and not released.
        unsafe { (api.source_release)(filter) };
        result
    }

    /// Streams [`tone::PACKETS`] audio packets on `track` (1-6) from an
    /// engine sender that sends tracks 1 and 2 to a receiving source of type
    /// `source_id` set to play that track, through OBS to a Teleport RS
    /// (Audio) filter on it, and to an engine receiver, and checks every
    /// sample came back. An audio-track source must also have connected
    /// for audio only.
    ///
    /// # Safety
    /// libobs is started with audio and the plugin loaded.
    unsafe fn audio_round_trip(api: &Api, source_id: &CStr, track: u8) -> Result<String, String> {
        use engine::proto::Codec;
        use engine::{Receiver, ReceiverConfig, Sender, SenderConfig, Target};
        use std::sync::Arc;
        use std::time::Duration;

        let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
        // Let asynchronous teardowns from the preceding smoke step settle so
        // they do not starve the initial handshake clock ping on small CI VMs.
        std::thread::sleep(Duration::from_millis(250));
        let sender = Sender::start(
            SenderConfig {
                id: "smoke-tone".into(),
                name: "smoke tone".into(),
                port: 0,
                bind: None,
                pairing: None,
                codec: Codec::Jpeg,
                quality: 90,
                adaptive_quality: false,
                has_video: false,
                audio_tracks: 0b11,
                tile_tolerance: Default::default(),
            },
            &discovery,
            |_| {},
        )
        .map_err(|e| format!("tone sender: {e}"))?;
        let audio_only = source_id != c"obs-teleport-rs-source";
        let filter_port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_err(|e| format!("no free port: {e}"))?
            .port();
        let source_address = CString::new(format!("127.0.0.1:{}", sender.port())).expect("no NUL");

        // SAFETY: libobs is running; every pointer passed is one libobs just
        // returned and has not released.
        let (source, filter) = unsafe {
            let settings = (api.data_create)();
            (api.data_set_string)(
                settings,
                c"manual-address".as_ptr(),
                source_address.as_ptr(),
            );
            (api.data_set_int)(settings, c"audio-track".as_ptr(), i64::from(track));
            let source = (api.create_private)(
                source_id.as_ptr(),
                c"smoke audio receiver".as_ptr(),
                settings,
            );
            (api.data_release)(settings);
            let settings = (api.data_create)();
            (api.data_set_int)(settings, c"port".as_ptr(), i64::from(filter_port));
            let filter = (api.create_private)(
                c"obs-teleport-rs-audio-filter".as_ptr(),
                c"smoke audio sender".as_ptr(),
                settings,
            );
            (api.data_release)(settings);
            if source.is_null() || filter.is_null() {
                return Err("could not create the audio source or filter".into());
            }
            (api.filter_add)(source, filter);
            (source, filter)
        };

        let listener = Arc::new(tone::Listener::default());
        let result = Receiver::start(
            ReceiverConfig {
                id: "smoke-listener".into(),
                name: "smoke listener".into(),
                target: Target::Manual(format!("127.0.0.1:{filter_port}")),
                bind: None,
                pairing: None,
                video: true,
                audio: engine::AudioWanted::Track(0),
                hold: Duration::from_secs(5),
            },
            listener.clone(),
            discovery.clone(),
        )
        .map_err(|e| format!("listener: {e}"))
        .and_then(|receiver| {
            listener.wait_connected(Duration::from_secs(10))?;
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while sender.receiver_count() == 0 {
                if std::time::Instant::now() > deadline {
                    return Err("the Teleport RS source never connected".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let wanted = sender
                .receivers()
                .iter()
                .any(|r| r.video != audio_only && r.tracks & (1 << (track - 1)) != 0);
            if !wanted {
                return Err(format!(
                    "the source subscribed wrongly: {:?}",
                    sender.receivers()
                ));
            }
            // Wait past the second 500 ms clock ping so any handshake RTT
            // jitter has settled before checking bit-exact audio samples.
            std::thread::sleep(Duration::from_millis(750));
            let pushed = tone::send(&sender, track - 1);
            std::thread::sleep(Duration::from_millis(500));
            drop(receiver);
            listener.verdict(&pushed)
        });

        // SAFETY: both were created above and not released; the source
        // holds its own reference to the filter.
        unsafe {
            (api.source_release)(filter);
            (api.source_release)(source);
        }
        let what = if audio_only {
            format!("audio-only track {track}")
        } else {
            format!("audio track {track}")
        };
        result.map(|line| format!("  {what} through OBS and back: {line}"))
    }

    /// Turns on the program sender with tracks 1 and 2 and connects an
    /// audio-only receiver for track 2: OBS's mix must reach it while the
    /// program's video output stays off (no video is set up here, so an
    /// attempt to start it would log a warning), and turning the sender off
    /// must stop the audio tap promptly.
    ///
    /// # Safety
    /// libobs is started with audio and video and the plugin loaded, no
    /// output running.
    #[cfg(target_os = "macos")]
    unsafe fn program_audio_only(api: &Api) -> Result<String, String> {
        use engine::media::FrameRef;
        use engine::proto::{ColorInfo, Transfer};
        use engine::{AudioFrame, FrameSink, Receiver, ReceiverConfig, Status, Target};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        #[derive(Default)]
        struct Counter {
            frames: AtomicU64,
            packets: AtomicU64,
        }
        impl FrameSink for Counter {
            fn video(&self, _: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {
                self.frames.fetch_add(1, Ordering::Relaxed);
            }
            fn audio(&self, _: &AudioFrame<'_>) {
                self.packets.fetch_add(1, Ordering::Relaxed);
            }
            fn clear(&self) {}
            fn status(&self, _: &Status) {}
        }

        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_err(|e| format!("no free port: {e}"))?
            .port();
        let from = obslog::len();
        // SAFETY: libobs is running; every pointer passed is one libobs just
        // returned and has not released.
        let (program, settings) = unsafe {
            let settings = (api.data_create)();
            (api.data_set_bool)(settings, c"enabled".as_ptr(), true);
            (api.data_set_int)(settings, c"port".as_ptr(), i64::from(port));
            (api.data_set_bool)(settings, c"track-1".as_ptr(), true);
            (api.data_set_bool)(settings, c"track-2".as_ptr(), true);
            let program = (api.create_private)(
                c"obs-teleport-rs-settings".as_ptr(),
                c"smoke audio-only program".as_ptr(),
                settings,
            );
            if program.is_null() {
                (api.data_release)(settings);
                return Err("could not create the program settings source".into());
            }
            (api.source_update)(program, settings);
            (program, settings)
        };

        let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
        let counter = Arc::new(Counter::default());
        let received = Receiver::start(
            ReceiverConfig {
                id: "smoke-program-audio".into(),
                name: "smoke program audio".into(),
                target: Target::Manual(format!("127.0.0.1:{port}")),
                bind: None,
                pairing: None,
                video: false,
                audio: engine::AudioWanted::Only(1),
                hold: Duration::ZERO,
            },
            counter.clone(),
            discovery,
        )
        .map(|receiver| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while counter.packets.load(Ordering::Relaxed) < 20 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            drop(receiver);
        })
        .map_err(|e| format!("audio-only receiver: {e}"));

        let stopping = Instant::now();
        // SAFETY: as above; turning the sender off removes the audio tap.
        unsafe {
            (api.data_set_bool)(settings, c"enabled".as_ptr(), false);
            (api.source_update)(program, settings);
            (api.data_release)(settings);
            (api.source_release)(program);
        }
        let stopped_ms = stopping.elapsed().as_millis();
        received?;
        let (packets, frames) = (
            counter.packets.load(Ordering::Relaxed),
            counter.frames.load(Ordering::Relaxed),
        );
        let warnings: Vec<String> = obslog::since(from)
            .into_iter()
            .filter(|(level, l)| *level <= obslog::WARNING && l.contains("obs-teleport-rs"))
            .map(|(_, l)| l)
            .collect();
        if packets < 20 || frames > 0 || !warnings.is_empty() || stopped_ms > 2_000 {
            return Err(format!(
                "program sender to an audio-only receiver: {packets} audio packets, {frames} frames, stopped in {stopped_ms} ms, warnings {warnings:?}"
            ));
        }
        Ok(format!(
            "  program audio to an audio-only receiver: {packets} packets of track 2, no video captured, stopped in {stopped_ms} ms"
        ))
    }

    /// CPU this process has used, user and system, in seconds.
    #[cfg(target_os = "macos")]
    fn cpu_seconds() -> f64 {
        /// `struct timeval` on macOS.
        #[repr(C)]
        #[derive(Default)]
        struct Timeval {
            sec: i64,
            usec: i32,
        }
        /// `struct rusage`: the two times, then fourteen longs.
        #[repr(C)]
        #[derive(Default)]
        struct Rusage {
            user: Timeval,
            system: Timeval,
            rest: [i64; 14],
        }
        unsafe extern "C" {
            fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
        }
        let mut usage = Rusage::default();
        // SAFETY: RUSAGE_SELF (0) and a valid out-pointer of the C layout.
        if unsafe { getrusage(0, &mut usage) } != 0 {
            return 0.0;
        }
        let t = |t: &Timeval| t.sec as f64 + f64::from(t.usec) / 1e6;
        t(&usage.user) + t(&usage.system)
    }

    /// Sends the program as JPEG through OBS's raw output, then with Faster
    /// Frame Capture, to a video receiver on 127.0.0.1, `frames_wanted`
    /// frames each: both must deliver frames of OBS's output size on its
    /// tick grid, the readback about a tick sooner after its tick, and log
    /// that it ran and its timings when stopped. Says, for each, the
    /// sender's mean encode time and this process's CPU per frame.
    ///
    /// # Safety
    /// As [`program_audio_only`].
    #[cfg(target_os = "macos")]
    unsafe fn program_fast_capture(
        api: &Api,
        lib: &libloading::Library,
        frames_wanted: usize,
    ) -> Result<String, String> {
        use engine::media::{FrameRef, PixelFormat};
        use engine::proto::{ColorInfo, Transfer};
        use engine::{AudioFrame, FrameSink, Receiver, ReceiverConfig, Status, Target};
        use std::sync::{Arc, Mutex, OnceLock};
        use std::time::{Duration, Instant};

        const NAME: &str = "  faster frame capture";
        const SETTLE: usize = 30;
        type Gettime = unsafe extern "C" fn() -> u64;
        type Interval = unsafe extern "C" fn() -> u64;
        type Count = unsafe extern "C" fn() -> u32;
        type GetVideoInfo = unsafe extern "C" fn(*mut VideoInfo) -> bool;
        static GETTIME: OnceLock<Gettime> = OnceLock::new();
        // SAFETY: the symbols' signatures in the OBS 32 headers.
        let (interval, lagged_frames, total_frames, get_video_info): (
            Interval,
            Count,
            Count,
            GetVideoInfo,
        ) = unsafe {
            let _ = GETTIME.set(func(lib, b"os_gettime_ns")?);
            (
                func(lib, b"obs_get_frame_interval_ns")?,
                func(lib, b"obs_get_lagged_frames")?,
                func(lib, b"obs_get_total_frames")?,
                func(lib, b"obs_get_video_info")?,
            )
        };
        let frames_wanted = frames_wanted.max(SETTLE + 10);
        // SAFETY: an all-zero `obs_video_info` is valid to be written over,
        // and `video` is a valid out-pointer.
        let size = unsafe {
            let mut video: VideoInfo = std::mem::zeroed();
            if !get_video_info(&mut video) {
                return Ok(format!("{NAME}: skipped, OBS has no video"));
            }
            (video.output_width, video.output_height)
        };
        fn now() -> u64 {
            // SAFETY: os_gettime_ns, set above.
            unsafe { GETTIME.get().expect("set first")() }
        }
        // SAFETY: libobs is running.
        let tick = unsafe { interval() };

        /// Arrival − frame timestamp, timestamp, format, width, height.
        type Seen = (u64, u64, Option<PixelFormat>, u32, u32);
        #[derive(Default)]
        struct Frames(Mutex<Vec<Seen>>);
        impl FrameSink for Frames {
            fn video(&self, frame: &FrameRef<'_>, ts: u64, _: &ColorInfo, _: Transfer) {
                let late = now().saturating_sub(ts);
                self.0.lock().unwrap().push((
                    late,
                    ts,
                    Some(frame.format()),
                    frame.width(),
                    frame.height(),
                ));
            }
            fn audio(&self, _: &AudioFrame<'_>) {}
            fn clear(&self) {}
            fn status(&self, _: &Status) {}
        }

        let mut lines = Vec::new();
        let mut medians = Vec::new();
        // Whether OBS rendered nearly every tick while its raw output fed
        // the sender. A machine that cannot render and encode 1080p60 (a
        // CI VM without a GPU) lags and drops frames whichever path reads
        // them, so there only the frames' format and tick stamps are
        // checked, not how many arrive or how soon.
        let mut kept_up = true;
        for fast in [false, true] {
            let what = if fast {
                "faster frame capture"
            } else {
                "OBS's raw output"
            };
            let port = std::net::TcpListener::bind(("127.0.0.1", 0))
                .and_then(|l| l.local_addr())
                .map_err(|e| format!("no free port: {e}"))?
                .port();
            let from = obslog::len();
            // SAFETY: libobs is running.
            let (lagged_from, total_from) = unsafe { (lagged_frames(), total_frames()) };
            // SAFETY: libobs is running; every pointer passed is one libobs
            // just returned and has not released.
            let (program, settings) = unsafe {
                let settings = (api.data_create)();
                (api.data_set_bool)(settings, c"enabled".as_ptr(), true);
                (api.data_set_int)(settings, c"port".as_ptr(), i64::from(port));
                (api.data_set_bool)(settings, c"track-1".as_ptr(), false);
                (api.data_set_bool)(settings, c"fast-capture".as_ptr(), fast);
                (api.data_set_int)(settings, c"fast-capture-after-ms".as_ptr(), 2);
                let program = (api.create_private)(
                    c"obs-teleport-rs-settings".as_ptr(),
                    c"smoke fast capture program".as_ptr(),
                    settings,
                );
                if program.is_null() {
                    (api.data_release)(settings);
                    return Err("could not create the program settings source".into());
                }
                (api.source_update)(program, settings);
                (program, settings)
            };
            let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
            let frames = Arc::new(Frames::default());
            let received = Receiver::start(
                ReceiverConfig {
                    id: "smoke-fast-capture".into(),
                    name: "smoke fast capture".into(),
                    target: Target::Manual(format!("127.0.0.1:{port}")),
                    bind: None,
                    pairing: None,
                    video: true,
                    audio: engine::AudioWanted::None,
                    hold: Duration::ZERO,
                },
                frames.clone(),
                discovery,
            )
            .map(|receiver| {
                let deadline = Instant::now() + Duration::from_secs(10 + frames_wanted as u64 / 60);
                let mut cpu_from = None;
                while frames.0.lock().unwrap().len() < frames_wanted && Instant::now() < deadline {
                    if cpu_from.is_none() && frames.0.lock().unwrap().len() >= SETTLE {
                        cpu_from = Some((cpu_seconds(), frames.0.lock().unwrap().len()));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                let encode = receiver.stats().and_then(|s| s.encode_ms);
                let cpu = cpu_from.map(|(from, n)| {
                    let shown = frames.0.lock().unwrap().len().saturating_sub(n).max(1);
                    (cpu_seconds() - from) * 1e3 / shown as f64
                });
                drop(receiver);
                (encode, cpu)
            })
            .map_err(|e| format!("{what}: receiver: {e}"));
            // SAFETY: as above; turning the sender off stops the capture.
            unsafe {
                (api.data_set_bool)(settings, c"enabled".as_ptr(), false);
                (api.source_update)(program, settings);
                (api.data_release)(settings);
                (api.source_release)(program);
            }
            let (encode, cpu) = received?;
            // SAFETY: libobs is running.
            let (lagged, rendered) = unsafe {
                (
                    lagged_frames().wrapping_sub(lagged_from),
                    total_frames().wrapping_sub(total_from),
                )
            };
            // More than one tick in twenty lagged: OBS fell behind. With
            // OBS's own output that is the machine; if OBS kept up then but
            // lags with faster frame capture, the readback stalled it.
            if lagged * 20 > rendered + lagged {
                if fast && kept_up {
                    return Err(format!(
                        "{NAME}: OBS lagged {lagged} of {} frames with it on, none to speak of with OBS's raw output",
                        rendered + lagged
                    ));
                }
                kept_up = false;
                lines.push(format!(
                    "{what}: OBS lagged {lagged} of {} frames, so frame counts and timing are not checked",
                    rendered + lagged
                ));
            }
            let log = obslog::since(from);
            let warnings: Vec<&String> = log
                .iter()
                .filter(|(level, l)| *level <= obslog::WARNING && l.contains("obs-teleport-rs"))
                .map(|(_, l)| l)
                .collect();
            let frames = std::mem::take(&mut *frames.0.lock().unwrap());
            let enough = if kept_up { frames_wanted } else { SETTLE + 10 };
            if frames.len() < enough || (kept_up && !warnings.is_empty()) {
                return Err(format!(
                    "{NAME}, {what}: {} frames, warnings {warnings:?}",
                    frames.len()
                ));
            }
            let measured = &frames[SETTLE..];
            if let Some(bad) = measured
                .iter()
                .find(|f| (f.3, f.4) != size || f.2 != Some(PixelFormat::I420))
            {
                return Err(format!(
                    "{NAME}, {what}: a {}x{} {:?} frame, expected {}x{} I420",
                    bad.3, bad.4, bad.2, size.0, size.1
                ));
            }
            // Stamped with its tick: consecutive frames a whole number of
            // ticks apart. The receiver maps timestamps to its own clock
            // through an estimate that corrects itself by microseconds now
            // and then; a frame stamped when staged or read would be off by
            // a millisecond or more.
            const SLACK_NS: u64 = 250_000;
            if let Some(pair) = measured.windows(2).find(|w| {
                let r = w[1].1.abs_diff(w[0].1) % tick;
                r.min(tick - r) > SLACK_NS
            }) {
                return Err(format!(
                    "{NAME}, {what}: frames at {} and {} are not a whole number of {tick} ns ticks apart",
                    pair[0].1, pair[1].1
                ));
            }
            let mut late: Vec<u64> = measured.iter().map(|f| f.0).collect();
            late.sort_unstable();
            let ms = |ns: u64| ns as f64 / 1e6;
            let (p50, p95) = (late[late.len() / 2], late[late.len() * 95 / 100]);
            medians.push(p50);
            lines.push(format!(
                "{what}: frames arrive {:.1} / {:.1} ms (p50 / p95) after their tick; the sender encodes in {} ms on average; this process uses {} ms of CPU per frame",
                ms(p50),
                ms(p95),
                encode.map_or("n/a".into(), |e| format!("{e:.2}")),
                cpu.map_or("n/a".into(), |c| format!("{c:.2}")),
            ));
            if fast {
                let on = log
                    .iter()
                    .any(|(_, l)| l.contains("faster frame capture on"));
                let Some((_, timings)) = log
                    .iter()
                    .find(|(_, l)| l.contains("faster frame capture (stopped)"))
                else {
                    return Err(format!("{NAME}: no timing line logged when it stopped"));
                };
                if !on {
                    return Err(format!("{NAME}: never said it was on"));
                }
                let timings = timings
                    .split_once(": faster")
                    .map_or(timings.as_str(), |(_, t)| t);
                lines.push(format!("logged: faster{timings}"));
            }
        }
        let gained = medians[0] as f64 - medians[1] as f64;
        if kept_up && gained < tick as f64 / 2.0 {
            return Err(format!(
                "{NAME}: only {:.1} ms sooner than OBS's raw output; {}",
                gained / 1e6,
                lines.join("; ")
            ));
        }
        Ok(format!(
            "{NAME}: {:.1} ms sooner than OBS's raw output\n    {}",
            gained / 1e6,
            lines.join("\n    ")
        ))
    }

    /// Faster Frame Capture against OBS's own NV12: with a still test
    /// picture on the program, the program is sent as JPEG at quality 100
    /// through OBS's raw output, then with Faster Frame Capture, unscaled
    /// and scaled with each of OBS's scale filters. Each pair must decode to
    /// the same pixels: the readback scaled and converted exactly as OBS
    /// does for its raw output.
    ///
    /// # Safety
    /// As [`program_fast_capture`]; OBS's video is reset to other output
    /// sizes and back.
    #[cfg(target_os = "macos")]
    unsafe fn fast_capture_matches(api: &Api, lib: &libloading::Library) -> Result<String, String> {
        use engine::media::{FrameRef, PixelFormat, Plane};
        use engine::proto::{Codec, ColorInfo, Transfer};
        use engine::{
            AudioFrame, FrameSink, Receiver, ReceiverConfig, Sender, SenderConfig, Status, Target,
        };
        use std::hash::{DefaultHasher, Hasher};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        const NAME: &str = "  faster frame capture matches OBS's NV12";
        // Wants FRAMES, but makes do with ENOUGH when OBS lags (a CI
        // runner without a real GPU renders a few frames a second).
        const FRAMES: usize = 40;
        const ENOUGH: usize = 20;
        const SETTLE: usize = 10;
        type GetVideoInfo = unsafe extern "C" fn(*mut VideoInfo) -> bool;
        type SetOutputSource = unsafe extern "C" fn(u32, *mut c_void);
        type Count = unsafe extern "C" fn() -> u32;
        // SAFETY: the symbols' signatures in the OBS 32 headers.
        let (reset_video, get_video_info, set_output_source, lagged_frames, total_frames): (
            ResetVideo,
            GetVideoInfo,
            SetOutputSource,
            Count,
            Count,
        ) = unsafe {
            (
                func(lib, b"obs_reset_video")?,
                func(lib, b"obs_get_video_info")?,
                func(lib, b"obs_set_output_source")?,
                func(lib, b"obs_get_lagged_frames")?,
                func(lib, b"obs_get_total_frames")?,
            )
        };
        // SAFETY: an all-zero `obs_video_info` is valid to be written over.
        let mut original: VideoInfo = unsafe { std::mem::zeroed() };
        // SAFETY: `original` is a valid out-pointer.
        if !unsafe { get_video_info(&mut original) } {
            return Ok(format!("{NAME}: skipped, OBS has no video"));
        }
        let (w, h) = (original.base_width as usize, original.base_height as usize);

        // The picture: ramps, edges at every phase and fine checks in luma,
        // and chroma that changes along both axes, so a filter, a matrix or
        // chroma siting that differs from OBS's shows.
        let luma: Vec<u8> = (0..h)
            .flat_map(|y| {
                (0..w).map(move |x| {
                    let v = if y < h / 2 {
                        x * 219 / (w - 1)
                    } else if x < w / 2 {
                        let cell = x / (w / 8) + 1;
                        if (x / cell + y / cell) % 2 == 0 {
                            30
                        } else {
                            200
                        }
                    } else {
                        (x * x + y * y * 3) / 97 % 219
                    };
                    16 + v as u8
                })
            })
            .collect();
        let (cw, ch) = (w / 2, h / 2);
        let cb: Vec<u8> = (0..ch)
            .flat_map(|y| (0..cw).map(move |x| (16 + (y * 224 / ch + x / 7 % 3 * 20) % 225) as u8))
            .collect();
        let cr: Vec<u8> = (0..ch)
            .flat_map(|y| {
                (0..cw).map(move |x| (16 + (x * 224 / cw + (x + y) % 11 * 9) % 225) as u8)
            })
            .collect();
        let color = ColorInfo {
            matrix: [
                1.164_384, 0.0, 1.792_741, -0.972_945, 1.164_384, -0.213_249, -0.532_909,
                0.301_483, 1.164_384, 2.112_402, 0.0, -1.133_402, 0.0, 0.0, 0.0, 1.0,
            ],
            range_min: [16.0 / 255.0; 3],
            range_max: [235.0 / 255.0, 240.0 / 255.0, 240.0 / 255.0],
            full_range: false,
        };
        let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
        let picture = Sender::start(
            SenderConfig {
                id: "smoke-picture".into(),
                name: "smoke picture".into(),
                port: 0,
                bind: None,
                pairing: None,
                codec: Codec::Jpeg,
                quality: 95,
                adaptive_quality: false,
                has_video: true,
                audio_tracks: 0,
                tile_tolerance: Default::default(),
            },
            &discovery,
            |_| {},
        )
        .map_err(|e| format!("{NAME}: picture sender: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let address = CString::new(format!("127.0.0.1:{}", picture.port())).expect("no NUL");
        let pusher = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let planes = [
                    Plane {
                        data: &luma,
                        linesize: w,
                    },
                    Plane {
                        data: &cb,
                        linesize: cw,
                    },
                    Plane {
                        data: &cr,
                        linesize: cw,
                    },
                ];
                let frame = FrameRef::new(PixelFormat::I420, w as u32, h as u32, &planes)
                    .expect("valid frame");
                while !stop.load(Ordering::Relaxed) {
                    picture.push_video(&frame, engine::clock::now(), &color);
                    std::thread::sleep(Duration::from_millis(16));
                }
            })
        };
        // SAFETY: libobs is running; every pointer passed is one libobs just
        // returned and has not released.
        let source = unsafe {
            let settings = (api.data_create)();
            (api.data_set_string)(settings, c"manual-address".as_ptr(), address.as_ptr());
            (api.data_set_bool)(settings, c"unbuffered".as_ptr(), true);
            let source = (api.create_private)(
                c"obs-teleport-rs-source".as_ptr(),
                c"smoke picture receiver".as_ptr(),
                settings,
            );
            (api.data_release)(settings);
            set_output_source(0, source);
            source
        };

        /// Each frame's planes hashed, and the first measured frame's
        /// planes kept to say how a pair differs.
        #[derive(Default)]
        struct Seen {
            hashes: Vec<u64>,
            size: (u32, u32),
            format: Option<PixelFormat>,
            kept: Option<[Vec<u8>; 3]>,
        }
        #[derive(Default)]
        struct Frames(Mutex<Seen>);
        impl FrameSink for Frames {
            fn video(&self, frame: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {
                let (fw, fh) = (frame.width() as usize, frame.height() as usize);
                let rows = |i: usize| {
                    let (row, n) = if i == 0 {
                        (fw, fh)
                    } else {
                        (fw.div_ceil(2), fh.div_ceil(2))
                    };
                    let plane = frame.planes()[i];
                    (0..n)
                        .flat_map(|y| &plane.data[y * plane.linesize..y * plane.linesize + row])
                        .copied()
                        .collect::<Vec<u8>>()
                };
                let mut seen = self.0.lock().unwrap();
                seen.size = (frame.width(), frame.height());
                seen.format = Some(frame.format());
                if frame.format() != PixelFormat::I420 {
                    seen.hashes.push(0);
                    return;
                }
                let planes = [rows(0), rows(1), rows(2)];
                let mut hasher = DefaultHasher::new();
                for plane in &planes {
                    hasher.write(plane);
                }
                seen.hashes.push(hasher.finish());
                if seen.hashes.len() == SETTLE + 1 {
                    seen.kept = Some(planes);
                }
            }
            fn audio(&self, _: &AudioFrame<'_>) {}
            fn clear(&self) {}
            fn status(&self, _: &Status) {}
        }

        // Sends the program once, raw or read back, and returns what the
        // receiver decoded after it settled.
        let send = |fast: bool| -> Result<Seen, String> {
            let what = if fast {
                "faster frame capture"
            } else {
                "OBS's raw output"
            };
            let port = std::net::TcpListener::bind(("127.0.0.1", 0))
                .and_then(|l| l.local_addr())
                .map_err(|e| format!("no free port: {e}"))?
                .port();
            let from = obslog::len();
            // SAFETY: as above.
            let (program, settings) = unsafe {
                let settings = (api.data_create)();
                (api.data_set_bool)(settings, c"enabled".as_ptr(), true);
                (api.data_set_int)(settings, c"port".as_ptr(), i64::from(port));
                (api.data_set_bool)(settings, c"track-1".as_ptr(), false);
                (api.data_set_int)(settings, c"quality".as_ptr(), 100);
                (api.data_set_bool)(settings, c"adaptive-quality".as_ptr(), false);
                (api.data_set_bool)(settings, c"fast-capture".as_ptr(), fast);
                (api.data_set_int)(settings, c"fast-capture-after-ms".as_ptr(), 2);
                let program = (api.create_private)(
                    c"obs-teleport-rs-settings".as_ptr(),
                    c"smoke fast capture match".as_ptr(),
                    settings,
                );
                if program.is_null() {
                    (api.data_release)(settings);
                    return Err("could not create the program settings source".into());
                }
                (api.source_update)(program, settings);
                (program, settings)
            };
            let frames = Arc::new(Frames::default());
            let received = Receiver::start(
                ReceiverConfig {
                    id: "smoke-fast-capture-match".into(),
                    name: "smoke fast capture match".into(),
                    target: Target::Manual(format!("127.0.0.1:{port}")),
                    bind: None,
                    pairing: None,
                    video: true,
                    audio: engine::AudioWanted::None,
                    hold: Duration::ZERO,
                },
                frames.clone(),
                discovery.clone(),
            )
            .map(|receiver| {
                let start = Instant::now();
                loop {
                    let n = frames.0.lock().unwrap().hashes.len();
                    let waited = start.elapsed();
                    if n >= FRAMES
                        || (n >= ENOUGH && waited >= Duration::from_secs(10))
                        || waited >= Duration::from_secs(30)
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                drop(receiver);
            })
            .map_err(|e| format!("{what}: receiver: {e}"));
            // SAFETY: as above; turning the sender off stops the capture.
            unsafe {
                (api.data_set_bool)(settings, c"enabled".as_ptr(), false);
                (api.source_update)(program, settings);
                (api.data_release)(settings);
                (api.source_release)(program);
            }
            received?;
            if fast
                && !obslog::since(from)
                    .iter()
                    .any(|(_, l)| l.contains("faster frame capture on (NV12"))
            {
                return Err(format!(
                    "{what} did not say it converts to NV12 on the GPU: {:?}",
                    obslog::since(from)
                        .iter()
                        .filter(|(_, l)| l.contains("faster frame capture"))
                        .collect::<Vec<_>>()
                ));
            }
            Ok(std::mem::take(&mut *frames.0.lock().unwrap()))
        };

        // (output size, scale filter, what OBS scales with there).
        let cases: [((u32, u32), c_int, &str); 6] = [
            ((original.base_width, original.base_height), 2, "unscaled"),
            ((1280, 720), 2, "bicubic"),
            ((1280, 720), 3, "bilinear"),
            ((1280, 720), 4, "lanczos"),
            ((1280, 720), 5, "area"),
            ((640, 360), 2, "bilinear low resolution"),
        ];
        let mut checked = Vec::new();
        let mut unchecked = None;
        let mut result = Ok(());
        for ((ow, oh), scale_type, label) in cases {
            let mut video = VideoInfo {
                output_width: ow,
                output_height: oh,
                scale_type,
                ..original
            };
            // SAFETY: `video` is valid and outlives the call; nothing is
            // output, so OBS can reset.
            let reset = unsafe { reset_video(&mut video) };
            if reset != 0 {
                result = Err(format!(
                    "{NAME}: obs_reset_video to {ow}x{oh} returned {reset}"
                ));
                break;
            }
            // The picture source shows its next frame on the new canvas.
            std::thread::sleep(Duration::from_millis(500));
            // SAFETY: libobs is running.
            let (lagged_from, total_from) = unsafe { (lagged_frames(), total_frames()) };
            let pair = send(false).and_then(|raw| send(true).map(|fast| (raw, fast)));
            let (raw, fast) = match pair {
                Ok(pair) => pair,
                Err(e) => {
                    result = Err(format!("{NAME}, {ow}x{oh} {label}: {e}"));
                    break;
                }
            };
            let short = [("OBS's raw output", &raw), ("faster frame capture", &fast)]
                .into_iter()
                .find(|(_, seen)| seen.hashes.len() < ENOUGH);
            if let Some((what, seen)) = short {
                // SAFETY: libobs is running.
                let (lagged, rendered) = unsafe {
                    (
                        lagged_frames().wrapping_sub(lagged_from),
                        total_frames().wrapping_sub(total_from),
                    )
                };
                let frames = seen.hashes.len();
                // As in the step before: more than one tick in twenty lagged
                // is a machine that cannot render, not a readback that broke.
                if lagged * 20 > rendered + lagged {
                    unchecked = Some(format!(
                        "OBS lagged {lagged} of {} frames from {ow}x{oh} {label} on ({what} sent {frames}), so the rest is not checked",
                        rendered + lagged
                    ));
                    break;
                }
                result = Err(format!(
                    "{NAME}, {ow}x{oh} {label}: {what} sent {frames} frames in 30 s"
                ));
                break;
            }
            let mut failed = None;
            for (what, seen) in [("OBS's raw output", &raw), ("faster frame capture", &fast)] {
                if seen.size != (ow, oh) || seen.format != Some(PixelFormat::I420) {
                    failed = Some(format!(
                        "{what} sent {}x{} {:?}, expected {ow}x{oh} I420",
                        seen.size.0, seen.size.1, seen.format
                    ));
                } else if seen.hashes[SETTLE..]
                    .iter()
                    .any(|&x| x != seen.hashes[SETTLE])
                {
                    failed = Some(format!(
                        "the picture was not still through {what}: {} different frames",
                        seen.hashes[SETTLE..]
                            .iter()
                            .collect::<std::collections::HashSet<_>>()
                            .len()
                    ));
                }
            }
            // A blank canvas would match trivially: the picture must be
            // there, luma from dark to bright and chroma off grey.
            if failed.is_none() {
                let Some([y, cb, _]) = &raw.kept else {
                    unreachable!("kept with the hash");
                };
                let (lo, hi) = (y.iter().min().copied(), y.iter().max().copied());
                let coloured = cb.iter().filter(|&&c| c.abs_diff(128) > 20).count();
                if lo.zip(hi).is_none_or(|(lo, hi)| hi - lo < 150) || coloured < cb.len() / 4 {
                    failed = Some(format!(
                        "the test picture is not on the canvas: luma {lo:?}..{hi:?}, {coloured} of {} chroma samples coloured",
                        cb.len()
                    ));
                }
            }
            if failed.is_none() && raw.hashes[SETTLE] != fast.hashes[SETTLE] {
                let (Some(a), Some(b)) = (&raw.kept, &fast.kept) else {
                    unreachable!("kept with the hash");
                };
                let differ: Vec<String> = ["Y", "Cb", "Cr"]
                    .iter()
                    .zip(a.iter().zip(b))
                    .map(|(name, (a, b))| {
                        let (n, max) = a.iter().zip(b).fold((0, 0), |(n, max), (x, y)| {
                            let d = x.abs_diff(*y);
                            (n + usize::from(d > 0), max.max(d))
                        });
                        format!("{name} {n} of {} differ, by up to {max}", a.len())
                    })
                    .collect();
                failed = Some(format!(
                    "decoded differently from OBS's raw output: {}",
                    differ.join(", ")
                ));
            }
            if let Some(why) = failed {
                result = Err(format!("{NAME}, {ow}x{oh} {label}: {why}"));
                break;
            }
            checked.push(format!("{ow}x{oh} {label}"));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = pusher.join();
        // SAFETY: as above; the source is ours to release.
        unsafe {
            set_output_source(0, std::ptr::null_mut());
            (api.source_release)(source);
        }
        let mut video = VideoInfo { ..original };
        // SAFETY: as above.
        let reset = unsafe { reset_video(&mut video) };
        result?;
        if reset != 0 {
            return Err(format!("{NAME}: obs_reset_video back returned {reset}"));
        }
        let checked = if checked.is_empty() {
            String::from("nothing")
        } else {
            checked.join(", ")
        };
        Ok(match unchecked {
            Some(why) => format!(
                "{NAME}: decoded the same as OBS's raw output at quality 100: {checked}; {why}"
            ),
            None => {
                format!("{NAME}: decoded the same as OBS's raw output at quality 100, {checked}")
            }
        })
    }

    /// The echo check and the Play Only on This PC box. An audio-track
    /// source receives from a tone sender on 127.0.0.1 while the program
    /// sender sends track 1 to a receiver on 127.0.0.1: the source's audio
    /// goes back to the PC it comes from, so the Tools dialog and the
    /// source's status warn. Ticking the box turns monitoring on and
    /// unticks every track, which clears both; changing the tracks moves the
    /// box; unticking it ticks them again. On OBS 33 the plugin must not call
    /// the deprecated monitoring-type functions.
    ///
    /// # Safety
    /// As [`program_audio_only`].
    #[cfg(target_os = "macos")]
    unsafe fn echo_warning(api: &Api) -> Result<String, String> {
        use engine::media::FrameRef;
        use engine::proto::{Codec, ColorInfo, Transfer};
        use engine::{AudioFrame, FrameSink, Receiver, ReceiverConfig, Sender, SenderConfig};
        use engine::{Status, Target};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        #[derive(Default)]
        struct Counter(AtomicU64);
        impl FrameSink for Counter {
            fn video(&self, _: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {}
            fn audio(&self, _: &AudioFrame<'_>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            fn clear(&self) {}
            fn status(&self, _: &Status) {}
        }

        /// The description of `name` in `source`'s properties, if shown.
        unsafe fn info(api: &Api, source: *mut c_void, name: &CStr) -> Option<String> {
            // SAFETY: `source` is alive; the properties are destroyed here.
            unsafe {
                let props = (api.source_properties)(source);
                let property = (api.properties_get)(props, name.as_ptr());
                let text = (!property.is_null() && (api.property_visible)(property)).then(|| {
                    let text = (api.property_description)(property);
                    if text.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(text).to_string_lossy().into_owned()
                    }
                });
                (api.properties_destroy)(props);
                text
            }
        }
        /// Polls `check` for up to 5 s.
        fn wait(mut check: impl FnMut() -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !check() {
                if Instant::now() > deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            true
        }

        let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
        let tone = Sender::start(
            SenderConfig {
                id: "smoke-echo-tone".into(),
                name: "smoke echo tone".into(),
                port: 0,
                bind: None,
                pairing: None,
                codec: Codec::Jpeg,
                quality: 90,
                adaptive_quality: false,
                has_video: false,
                audio_tracks: 0b1,
                tile_tolerance: Default::default(),
            },
            &discovery,
            |_| {},
        )
        .map_err(|e| format!("tone sender: {e}"))?;
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_err(|e| format!("no free port: {e}"))?
            .port();
        let tone_address = CString::new(format!("127.0.0.1:{}", tone.port())).expect("no NUL");
        let from = obslog::len();

        // SAFETY: libobs is running; every pointer passed is one libobs just
        // returned and has not released.
        let (source, program, program_settings) = unsafe {
            let settings = (api.data_create)();
            (api.data_set_string)(settings, c"manual-address".as_ptr(), tone_address.as_ptr());
            (api.data_set_int)(settings, c"audio-track".as_ptr(), 1);
            let source = (api.create_private)(
                c"obs-teleport-rs-audio-source".as_ptr(),
                c"smoke alerts".as_ptr(),
                settings,
            );
            (api.data_release)(settings);
            let program_settings = (api.data_create)();
            (api.data_set_bool)(program_settings, c"enabled".as_ptr(), true);
            (api.data_set_int)(program_settings, c"port".as_ptr(), i64::from(port));
            (api.data_set_bool)(program_settings, c"track-1".as_ptr(), true);
            let program = (api.create_private)(
                c"obs-teleport-rs-settings".as_ptr(),
                c"smoke echo program".as_ptr(),
                program_settings,
            );
            if source.is_null() || program.is_null() {
                return Err("could not create the source or the program settings".into());
            }
            (api.source_update)(program, program_settings);
            (source, program, program_settings)
        };

        let counter = Arc::new(Counter::default());
        let result = Receiver::start(
            ReceiverConfig {
                id: "smoke-echo-receiver".into(),
                name: "smoke echo receiver".into(),
                target: Target::Manual(format!("127.0.0.1:{port}")),
                bind: None,
                pairing: None,
                video: false,
                audio: engine::AudioWanted::Only(0),
                hold: Duration::ZERO,
            },
            counter.clone(),
            discovery,
        )
        .map_err(|e| format!("program receiver: {e}"))
        .and_then(|receiver| {
            // SAFETY (all blocks below): `source` and `program` are alive
            // until released after this closure.
            let connected = wait(|| {
                counter.0.load(Ordering::Relaxed) > 0 && !tone.receivers().is_empty()
            });
            let warning = wait(|| unsafe { info(api, program, c"echo") }.is_some());
            let dialog = unsafe { info(api, program, c"echo") }.unwrap_or_default();
            let status = unsafe { info(api, source, c"echo") }.unwrap_or_default();
            if !connected
                || !warning
                || !dialog.contains("smoke alerts")
                || !dialog.contains("Track 1")
                || !status.contains("Audio echo")
                || !status.contains("Track 1")
            {
                return Err(format!(
                    "echo not reported: connected {connected}, dialog {dialog:?}, status {status:?}"
                ));
            }

            let set_box = |ticked| unsafe {
                let settings = (api.data_create)();
                (api.data_set_bool)(settings, c"monitor-only".as_ptr(), ticked);
                (api.source_update)(source, settings);
                (api.data_release)(settings);
            };
            let read_box = || unsafe {
                let settings = (api.source_settings)(source);
                let ticked = (api.data_get_bool)(settings, c"monitor-only".as_ptr());
                (api.data_release)(settings);
                ticked
            };
            let monitoring = || unsafe {
                match api.monitoring_enabled {
                    Some(enabled) => enabled(source),
                    None => (api.monitoring_type)(source) != 0,
                }
            };
            let before = unsafe { (api.get_mixers)(source) };

            // Tick the box: monitoring on, no tracks, and the warning goes.
            set_box(true);
            let (mixers, monitored) = (unsafe { (api.get_mixers)(source) }, monitoring());
            let cleared = unsafe { info(api, program, c"echo") };
            let status = unsafe { info(api, source, c"echo") };
            if mixers != 0 || !monitored || cleared.is_some() || status.is_some() {
                return Err(format!(
                    "ticking the box: tracks {mixers:#x}, monitoring {monitored}, dialog {cleared:?}, status {status:?}"
                ));
            }

            // Ticking a track in Advanced Audio Properties unticks the box,
            // and unticking it again ticks the box.
            let follows = |mixers| unsafe {
                (api.set_mixers)(source, mixers);
                read_box()
            };
            let (on_track, no_track) = (follows(0b1), follows(0));
            if on_track || !no_track {
                return Err(format!(
                    "the box did not follow the tracks: track 1 gave {on_track}, none gave {no_track}"
                ));
            }

            // Untick the box: its tracks come back and monitoring goes off.
            set_box(false);
            let (mixers, monitored) = (unsafe { (api.get_mixers)(source) }, monitoring());
            if mixers != before || monitored || read_box() {
                return Err(format!(
                    "unticking the box: tracks {mixers:#x} (had {before:#x}), monitoring {monitored}"
                ));
            }
            let deprecated: Vec<String> = obslog::since(from)
                .into_iter()
                .map(|(_, l)| l)
                .filter(|l| l.contains("monitoring_type is deprecated"))
                .collect();
            if api.monitoring_enabled.is_some() && !deprecated.is_empty() {
                return Err(format!("deprecated monitoring calls: {deprecated:?}"));
            }
            drop(receiver);
            Ok(String::from(
                "  echo: warned for a source playing on a track sent back to its sender; Play Only on This PC turns monitoring on, unticks its tracks (clearing the warning), follows them, and restores them",
            ))
        });

        // SAFETY: as above; turning the sender off removes the audio tap.
        unsafe {
            (api.data_set_bool)(program_settings, c"enabled".as_ptr(), false);
            (api.source_update)(program, program_settings);
            (api.data_release)(program_settings);
            (api.source_release)(program);
            (api.source_release)(source);
        }
        drop(tone);
        result
    }

    /// Starts OBS's video, loads OBS's VideoToolbox plugin, turns on the
    /// program sender with H.264 and connects a receiver, then reads OBS's
    /// log: the encoder must be Apple's hardware one with constant bitrate,
    /// as the plugin asks. Skips where there is no hardware H.264 encoder
    /// (CI's virtual Macs) or no graphics.
    ///
    /// # Safety
    /// libobs is started with the plugin loaded and no output running;
    /// the functions are libobs's.
    #[cfg(target_os = "macos")]
    unsafe fn h264_through_videotoolbox(
        api: &Api,
        libobs: &Path,
        reset_video: ResetVideo,
        open_module: OpenModule,
        init_module: InitModule,
    ) -> Result<String, String> {
        use engine::media::FrameRef;
        use engine::proto::{ColorInfo, Transfer};
        use engine::{AudioFrame, FrameSink, Receiver, ReceiverConfig, Status, Target};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        const NAME: &str = "  H.264 through OBS's VideoToolbox encoder";
        let skip = |why: &str| Ok(format!("{NAME}: skipped, {why}"));
        let Some(contents) = libobs.ancestors().find(|p| p.ends_with("Contents")) else {
            return skip("libobs is not inside OBS.app");
        };
        let bundle = contents.join("PlugIns/mac-videotoolbox.plugin/Contents");
        let binary = bundle.join("MacOS/mac-videotoolbox");
        if !binary.exists() {
            return skip("OBS has no mac-videotoolbox plugin");
        }
        let cstr = |p: &Path| CString::new(p.to_string_lossy().as_bytes()).expect("no NUL");
        // A bare name gets ".so" appended; OBS's frontend passes the file.
        let graphics = cstr(&contents.join("Frameworks/libobs-opengl.dylib"));
        let from = obslog::len();
        let mut video = VideoInfo {
            graphics_module: graphics.as_ptr(),
            fps_num: 60,
            fps_den: 1,
            base_width: 1920,
            base_height: 1080,
            output_width: 1920,
            output_height: 1080,
            output_format: 2, // VIDEO_FORMAT_NV12
            adapter: 0,
            gpu_conversion: true,
            colorspace: 2, // VIDEO_CS_709
            range: 1,      // VIDEO_RANGE_PARTIAL
            scale_type: 2, // OBS_SCALE_BICUBIC
        };
        // SAFETY: per the function contract; `video` outlives the call.
        let reset = unsafe { reset_video(&mut video) };
        if reset != 0 {
            return skip(&format!("obs_reset_video returned {reset}"));
        }
        let (binary_c, data_c) = (cstr(&binary), cstr(&bundle.join("Resources")));
        let mut module = std::ptr::null_mut();
        // SAFETY: OBS's own plugin, loaded as OBS loads it.
        let opened = unsafe { open_module(&mut module, binary_c.as_ptr(), data_c.as_ptr()) };
        if opened != 0 || !unsafe { init_module(module) } {
            return Err(format!("could not load {} ({opened})", binary.display()));
        }
        // SAFETY: libobs is running; the encoder id is a static string.
        let hardware = unsafe {
            // The plugin registers its encoders after every module loaded.
            (api.post_load_modules)();
            !(api.encoder_name)(c"com.apple.videotoolbox.videoencoder.ave.avc".as_ptr()).is_null()
        };
        if !hardware {
            return skip("this Mac has no hardware H.264 encoder");
        }

        #[derive(Default)]
        struct Counter {
            frames: AtomicU64,
            status: Mutex<Option<Status>>,
        }
        impl FrameSink for Counter {
            fn video(&self, _: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {
                self.frames.fetch_add(1, Ordering::Relaxed);
            }
            fn audio(&self, _: &AudioFrame<'_>) {}
            fn clear(&self) {}
            fn status(&self, status: &Status) {
                *self.status.lock().unwrap() = Some(status.clone());
            }
        }

        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_err(|e| format!("no free port: {e}"))?
            .port();
        // SAFETY: libobs is running; every pointer passed is one libobs just
        // returned and has not released. The settings source applies its
        // settings on update, as the Tools dialog does.
        let (program, settings) = unsafe {
            let settings = (api.data_create)();
            (api.data_set_bool)(settings, c"enabled".as_ptr(), true);
            (api.data_set_string)(settings, c"codec".as_ptr(), c"h264".as_ptr());
            (api.data_set_int)(settings, c"port".as_ptr(), i64::from(port));
            let program = (api.create_private)(
                c"obs-teleport-rs-settings".as_ptr(),
                c"smoke program".as_ptr(),
                settings,
            );
            if program.is_null() {
                (api.data_release)(settings);
                return Err("could not create the program settings source".into());
            }
            (api.source_update)(program, settings);
            (program, settings)
        };

        let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
        let counter = Arc::new(Counter::default());
        let received = Receiver::start(
            ReceiverConfig {
                id: "smoke-h264".into(),
                name: "smoke H.264 receiver".into(),
                target: Target::Manual(format!("127.0.0.1:{port}")),
                bind: None,
                pairing: None,
                video: true,
                audio: engine::AudioWanted::Track(0),
                hold: Duration::from_secs(5),
            },
            counter.clone(),
            discovery,
        )
        .map(|receiver| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while counter.frames.load(Ordering::Relaxed) < 30 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            drop(receiver);
            counter.frames.load(Ordering::Relaxed)
        })
        .map_err(|e| format!("H.264 receiver: {e}"));

        // SAFETY: as above; turning the sender off stops the encoder.
        unsafe {
            (api.data_set_bool)(settings, c"enabled".as_ptr(), false);
            (api.source_update)(program, settings);
            (api.data_release)(settings);
            (api.source_release)(program);
        }
        let frames = received?;

        let log = obslog::since(from);
        let encoder = |text: &str| {
            log.iter()
                .any(|(_, l)| l.contains("[VideoToolbox") && l.contains(text))
        };
        let setting = |key: &str| {
            log.iter()
                .find(|(_, l)| l.trim_start().starts_with(key))
                .map(|(_, l)| l.trim_start()[key.len()..].trim().to_owned())
        };
        let warnings: Vec<&str> = log
            .iter()
            .filter(|(level, l)| *level <= obslog::WARNING && l.contains("VideoToolbox"))
            .map(|(_, l)| l.as_str())
            .collect();
        let rate_control = setting("rate_control:");
        // The plugin's default Keyframe Interval reaches the encoder.
        let keyint = setting("keyint:");
        let status = counter.status.lock().unwrap().clone();
        if !encoder("session created with hardware encoding") {
            return Err(format!(
                "no hardware VideoToolbox session; receiver status {status:?}, {frames} frames"
            ));
        }
        if rate_control.as_deref() != Some("CBR") || !warnings.is_empty() {
            return Err(format!(
                "VideoToolbox rate control {rate_control:?}, warnings {warnings:?}"
            ));
        }
        if keyint.as_deref() != Some("2 (s)") {
            return Err(format!(
                "VideoToolbox keyframe interval {keyint:?}, expected the default 2 s"
            ));
        }
        if frames == 0 {
            return Err(format!(
                "no H.264 frame decoded; receiver status {status:?}"
            ));
        }
        Ok(format!(
            "{NAME}: hardware session, rate control CBR at {}, keyframe every {}, {} encoder, {frames} frames decoded",
            setting("bitrate:").unwrap_or_default(),
            keyint.unwrap_or_default(),
            setting("vt_encoder_id").unwrap_or_default(),
        ))
    }

    /// Sets OBS's canvas to the camera check's 320x180 picture. Reading back
    /// a 1080p canvas can take 100 ms on a software renderer, which is all
    /// CI's macOS runners have, and the check would time that instead.
    ///
    /// # Safety
    /// libobs is running with no output started; the function is libobs's.
    #[cfg(target_os = "macos")]
    unsafe fn shrink_canvas(libobs: &Path, reset_video: ResetVideo) -> Result<(), String> {
        let contents = libobs
            .ancestors()
            .find(|p| p.ends_with("Contents"))
            .ok_or("camera: libobs is not inside OBS.app")?;
        let graphics = contents.join("Frameworks/libobs-opengl.dylib");
        let graphics = CString::new(graphics.to_string_lossy().as_bytes()).expect("no NUL");
        let mut video = VideoInfo {
            graphics_module: graphics.as_ptr(),
            fps_num: 60,
            fps_den: 1,
            base_width: 320,
            base_height: 180,
            output_width: 320,
            output_height: 180,
            output_format: 2, // VIDEO_FORMAT_NV12
            adapter: 0,
            gpu_conversion: true,
            colorspace: 2, // VIDEO_CS_709
            range: 1,      // VIDEO_RANGE_PARTIAL
            scale_type: 2, // OBS_SCALE_BICUBIC
        };
        // OBS ends the encoder of the test before on a thread of its own, and
        // refuses to reset video until it has.
        const ACTIVE: c_int = -4; // OBS_VIDEO_CURRENTLY_ACTIVE
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            // SAFETY: per the function contract; `video` outlives the call.
            match unsafe { reset_video(&mut video) } {
                0 => return Ok(()),
                ACTIVE if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                error => return Err(format!("camera: obs_reset_video returned {error}")),
            }
        }
    }

    /// Measures what OBS adds around Teleport RS, in real libobs. An engine
    /// sender streams 1080p60 frames whose brightness counts them; a
    /// Teleport RS source shows them on OBS's output; a raw video callback,
    /// the path the program sender's output takes, sees each composited
    /// frame; an engine receiver on the same stream gives the engine's own
    /// hand-off time. Each frame also carries 1/60 s of audio at a level that
    /// counts it, and a raw audio callback on track 1 hears it. Reports, per
    /// "Show frames immediately" setting: push → hand-off
    /// (engine), push → the render tick that shows the frame and push → its
    /// sound in OBS's mix (receiving OBS), how far the picture trails its
    /// sound, and tick → raw output (sending OBS).
    /// Separate 180p60 runs check the audio mix after buffering changes
    /// and repeated stalls, keeping the video workload low on software renderers.
    ///
    /// # Safety
    /// libobs is running with the plugin loaded; runs after
    /// `h264_through_videotoolbox`, which starts video.
    #[cfg(target_os = "macos")]
    unsafe fn obs_latency(api: &Api, lib: &libloading::Library) -> Result<String, String> {
        use engine::media::{FrameRef, PixelFormat, Plane};
        use engine::proto::{Codec, ColorInfo, Transfer};
        use engine::{
            AudioFrame, FrameSink, Receiver, ReceiverConfig, Sender, SenderConfig, Status, Target,
        };
        use std::sync::{Arc, Mutex, OnceLock};
        use std::time::{Duration, Instant};

        const NAME: &str = "  OBS around Teleport RS";
        const FRAMES: usize = 300;
        const LEVELS: usize = 40;
        let level = |i: usize| (16 + (i % LEVELS) * 5) as u8;
        let decode = |y: u8| ((i32::from(y) - 14).max(0) / 5).min(LEVELS as i32 - 1) as usize;

        /// `struct video_data`.
        #[repr(C)]
        struct VideoData {
            data: [*mut u8; 8],
            linesize: [u32; 8],
            timestamp: u64,
        }
        type Gettime = unsafe extern "C" fn() -> u64;
        type GetVideoInfo = unsafe extern "C" fn(*mut VideoInfo) -> bool;
        type SetOutputSource = unsafe extern "C" fn(u32, *mut c_void);
        type RawCallback = unsafe extern "C" fn(*mut c_void, *mut VideoData);
        type AddRaw = unsafe extern "C" fn(*const c_void, RawCallback, *mut c_void);
        type RemoveRaw = unsafe extern "C" fn(RawCallback, *mut c_void);
        /// `struct audio_data`.
        #[repr(C)]
        struct AudioData {
            data: [*mut u8; 8],
            frames: u32,
            timestamp: u64,
        }
        type AudioCallback = unsafe extern "C" fn(*mut c_void, usize, *mut AudioData);
        type AddRawAudio = unsafe extern "C" fn(usize, *const c_void, AudioCallback, *mut c_void);
        type RemoveRawAudio = unsafe extern "C" fn(usize, AudioCallback, *mut c_void);

        static GETTIME: OnceLock<Gettime> = OnceLock::new();
        fn obs_now() -> u64 {
            // SAFETY: os_gettime_ns, set before this is first called.
            unsafe { GETTIME.get().expect("set first")() }
        }
        // SAFETY: each alias is the symbol's signature in the OBS 32 headers.
        let (gettime, get_video_info, reset_video, set_output_source, add_raw, remove_raw): (
            Gettime,
            GetVideoInfo,
            ResetVideo,
            SetOutputSource,
            AddRaw,
            RemoveRaw,
        ) = unsafe {
            (
                func(lib, b"os_gettime_ns")?,
                func(lib, b"obs_get_video_info")?,
                func(lib, b"obs_reset_video")?,
                func(lib, b"obs_set_output_source")?,
                func(lib, b"obs_add_raw_video_callback")?,
                func(lib, b"obs_remove_raw_video_callback")?,
            )
        };
        // SAFETY: as above.
        let (add_raw_audio, remove_raw_audio): (AddRawAudio, RemoveRawAudio) = unsafe {
            (
                func(lib, b"obs_add_raw_audio_callback")?,
                func(lib, b"obs_remove_raw_audio_callback")?,
            )
        };
        // SAFETY: a zeroed VideoInfo is valid for OBS to fill in.
        let mut original: VideoInfo = unsafe { std::mem::zeroed() };
        // SAFETY: libobs is running and original is a valid out-pointer.
        if !unsafe { get_video_info(&mut original) } {
            return Ok(format!("{NAME}: skipped, OBS has no video"));
        }
        let _ = GETTIME.set(gettime);
        // Engine timestamps in OBS's clock, as in the plugin, so push times
        // and OBS's render ticks compare directly.
        engine::clock::set(obs_now);

        /// (now, frame timestamp, luma inside both frame sizes) per output frame.
        type Shown = Mutex<Vec<(u64, u64, u8)>>;
        unsafe extern "C" fn on_frame(param: *mut c_void, frame: *mut VideoData) {
            // SAFETY: libobs passes a valid NV12 frame of at least 320×180; `param` is
            // the `Shown` registered below, alive until removed.
            unsafe {
                let frame = &*frame;
                let y = *frame.data[0].add(90 * frame.linesize[0] as usize + 160);
                let shown = &*(param as *const Shown);
                shown.lock().unwrap().push((obs_now(), frame.timestamp, y));
            }
        }
        let shown: Box<Shown> = Box::default();
        let param = std::ptr::from_ref::<Shown>(&shown)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: `shown` outlives the callback, removed before it drops.
        unsafe { add_raw(std::ptr::null(), on_frame, param) };

        // Each pushed frame also carries 1/60 s of audio at a level that
        // counts it, so OBS's mix shows when each frame's sound plays.
        /// (time, level) at each change of level in track 1 of OBS's mix.
        type Heard = Mutex<(f32, Vec<(u64, f32)>)>;
        unsafe extern "C" fn on_audio(param: *mut c_void, _mix: usize, data: *mut AudioData) {
            // SAFETY: libobs passes float planar audio of `frames` samples
            // per channel at tone::RATE; `param` is the `Heard` registered
            // below, alive until removed.
            unsafe {
                let data = &*data;
                if data.data[0].is_null() {
                    return;
                }
                let samples =
                    std::slice::from_raw_parts(data.data[0].cast::<f32>(), data.frames as usize);
                let heard = &*(param as *const Heard);
                let mut heard = heard.lock().unwrap();
                for (j, &v) in samples.iter().enumerate() {
                    if (v - heard.0).abs() > 0.002 {
                        heard.0 = v;
                        let at = data.timestamp + j as u64 * 1_000_000_000 / u64::from(tone::RATE);
                        heard.1.push((at, v));
                    }
                }
            }
        }
        let heard: Box<Heard> = Box::default();
        let audio_param = std::ptr::from_ref::<Heard>(&heard)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: `heard` outlives the callback, removed before it drops.
        unsafe { add_raw_audio(0, std::ptr::null(), on_audio, audio_param) };
        let audio_level = |i: usize| 0.01 * ((i % LEVELS) + 1) as f32;
        let audio_decode = |v: f32| ((v * 100.0).round() as usize).checked_sub(1);
        const AUDIO_FRAMES: usize = (tone::RATE / 60) as usize;
        let audio_planes: Vec<Vec<f32>> = (0..LEVELS)
            .map(|k| vec![audio_level(k); AUDIO_FRAMES])
            .collect();

        #[derive(Default)]
        struct Handoffs(Mutex<Vec<(u64, u8)>>);
        impl FrameSink for Handoffs {
            fn video(&self, frame: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {
                let y = frame.planes()[0].data[frame.planes()[0].linesize * 90 + 160];
                self.0.lock().unwrap().push((engine::clock::now(), y));
            }
            fn audio(&self, _: &AudioFrame<'_>) {}
            fn clear(&self) {}
            fn status(&self, _: &Status) {}
        }

        // BT.709, limited range: what OBS would pass for such a frame.
        let color = ColorInfo {
            matrix: [
                1.164_384, 0.0, 1.792_741, -0.972_945, 1.164_384, -0.213_249, -0.532_909,
                0.301_483, 1.164_384, 2.112_402, 0.0, -1.133_402, 0.0, 0.0, 0.0, 1.0,
            ],
            range_min: [16.0 / 255.0; 3],
            range_max: [235.0 / 255.0, 240.0 / 255.0, 240.0 / 255.0],
            full_range: false,
        };
        let (w, h) = (1920usize, 1080usize);
        let uv = vec![128u8; (w / 2) * (h / 2)];
        let lumas: Vec<Vec<u8>> = (0..LEVELS).map(|i| vec![level(i); w * h]).collect();

        let pct = |mut v: Vec<f64>| -> String {
            if v.is_empty() {
                return "n/a".into();
            }
            v.sort_by(f64::total_cmp);
            format!(
                "{:.1} / {:.1}",
                v[v.len() / 2],
                v[(v.len() * 95 / 100).min(v.len() - 1)]
            )
        };
        let ms = |ns: i64| ns as f64 / 1e6;

        // Readback prototype (docs/PERFORMANCE.md "Reading the frame back
        // sooner"): OBS hands raw outputs a frame one tick after rendering
        // it, mapping its GPU copy only then. Here a rendered callback
        // stages the main texture each tick, and a thread of its own maps
        // it a set time later, copies it and checks it against OBS's raw
        // output of the same tick.
        #[derive(Clone, Copy)]
        struct Gs {
            main_texture: unsafe extern "C" fn() -> *mut c_void,
            width: unsafe extern "C" fn(*const c_void) -> u32,
            height: unsafe extern "C" fn(*const c_void) -> u32,
            format: unsafe extern "C" fn(*const c_void) -> u32,
            create: unsafe extern "C" fn(u32, u32, u32) -> *mut c_void,
            destroy: unsafe extern "C" fn(*mut c_void),
            stage: unsafe extern "C" fn(*mut c_void, *mut c_void),
            map: unsafe extern "C" fn(*mut c_void, *mut *mut u8, *mut u32) -> bool,
            unmap: unsafe extern "C" fn(*mut c_void),
            enter: unsafe extern "C" fn(),
            leave: unsafe extern "C" fn(),
            frame_time: unsafe extern "C" fn() -> u64,
        }
        static GS: OnceLock<Gs> = OnceLock::new();
        // SAFETY: each is the symbol's signature in the OBS 32 headers
        // (enums as u32).
        let gs = unsafe {
            Gs {
                main_texture: func(lib, b"obs_get_main_texture")?,
                width: func(lib, b"gs_texture_get_width")?,
                height: func(lib, b"gs_texture_get_height")?,
                format: func(lib, b"gs_texture_get_color_format")?,
                create: func(lib, b"gs_stagesurface_create")?,
                destroy: func(lib, b"gs_stagesurface_destroy")?,
                stage: func(lib, b"gs_stage_texture")?,
                map: func(lib, b"gs_stagesurface_map")?,
                unmap: func(lib, b"gs_stagesurface_unmap")?,
                enter: func(lib, b"obs_enter_graphics")?,
                leave: func(lib, b"obs_leave_graphics")?,
                frame_time: func(lib, b"obs_get_video_frame_time")?,
            }
        };
        let _ = GS.set(gs);
        type Rendered = unsafe extern "C" fn(*mut c_void);
        type RenderedCallback = unsafe extern "C" fn(Rendered, *mut c_void);
        type Counter = unsafe extern "C" fn() -> u32;
        type AverageFrameTime = unsafe extern "C" fn() -> u64;
        // SAFETY: as above.
        let (add_rendered, remove_rendered, lagged_frames, average_frame_time): (
            RenderedCallback,
            RenderedCallback,
            Counter,
            AverageFrameTime,
        ) = unsafe {
            (
                func(lib, b"obs_add_main_rendered_callback")?,
                func(lib, b"obs_remove_main_rendered_callback")?,
                func(lib, b"obs_get_lagged_frames")?,
                func(lib, b"obs_get_average_frame_time_ns")?,
            )
        };
        const SURFACES: usize = 3;
        /// One frame read back: its tick, when it was staged, how long the
        /// thread waited for the graphics context and for the map, how long
        /// it held the context, when the copy was done, and its centre
        /// pixel's green.
        #[derive(Clone, Copy)]
        struct ReadBack {
            tick: u64,
            staged: u64,
            wait: u64,
            map: u64,
            held: u64,
            done: u64,
            green: u8,
        }
        #[derive(Default)]
        struct RbState {
            surfaces: Vec<usize>,
            size: (u32, u32),
            format: u32,
            next: usize,
            busy: [bool; SURFACES],
            pending: std::collections::VecDeque<(u64, u64, usize)>,
            done: Vec<ReadBack>,
            /// Time the rendered callback took in OBS's render.
            staging: Vec<u64>,
            skipped: u32,
            stop: bool,
        }
        #[derive(Default)]
        struct Rb {
            state: Mutex<RbState>,
            wake: std::sync::Condvar,
        }
        unsafe extern "C" fn on_rendered(param: *mut c_void) {
            // SAFETY: OBS's graphics thread inside its render, graphics
            // context entered; `param` is the `Rb` registered below, alive
            // until removed.
            unsafe {
                let rb = &*(param as *const Rb);
                let gs = GS.get().expect("set first");
                let begin = obs_now();
                let texture = (gs.main_texture)();
                if texture.is_null() {
                    return;
                }
                let mut state = rb.state.lock().unwrap();
                if state.surfaces.is_empty() {
                    let (w, h, f) = (
                        (gs.width)(texture),
                        (gs.height)(texture),
                        (gs.format)(texture),
                    );
                    state.size = (w, h);
                    state.format = f;
                    state.surfaces = (0..SURFACES)
                        .map(|_| (gs.create)(w, h, f) as usize)
                        .collect();
                }
                let i = state.next;
                if state.busy[i] {
                    state.skipped += 1;
                    return;
                }
                (gs.stage)(state.surfaces[i] as *mut c_void, texture);
                state.busy[i] = true;
                state.next = (i + 1) % SURFACES;
                let tick = (gs.frame_time)();
                let now = obs_now();
                state.pending.push_back((tick, now, i));
                state.staging.push(now - begin);
                rb.wake.notify_one();
            }
        }
        let mapper = |rb: Arc<Rb>, map_after: u64| {
            std::thread::spawn(move || {
                let gs = *GS.get().expect("set first");
                let mut copy = Vec::new();
                loop {
                    let mut state = rb.state.lock().unwrap();
                    while state.pending.is_empty() && !state.stop {
                        state = rb.wake.wait(state).unwrap();
                    }
                    if state.stop {
                        return;
                    }
                    let (tick, staged, i) = state.pending.pop_front().expect("pending");
                    let (surface, (w, h), format) =
                        (state.surfaces[i] as *mut c_void, state.size, state.format);
                    drop(state);
                    while obs_now() < staged + map_after {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    let asked = obs_now();
                    // SAFETY: the surface lives until the run's end, and is
                    // only staged again once `busy` is cleared below.
                    let (entered, mapped, green) = unsafe {
                        (gs.enter)();
                        let entered = obs_now();
                        let (mut data, mut linesize) = (std::ptr::null_mut(), 0u32);
                        let ok = (gs.map)(surface, &mut data, &mut linesize);
                        let mapped = obs_now();
                        let mut green = 0;
                        if ok {
                            let row = w as usize * 4;
                            copy.resize(row * h as usize, 0);
                            for y in 0..h as usize {
                                std::ptr::copy_nonoverlapping(
                                    data.add(y * linesize as usize),
                                    copy.as_mut_ptr().add(y * row),
                                    row,
                                );
                            }
                            // RGBA or BGRA: green is byte 1 either way.
                            let _ = format;
                            green = copy[(h as usize / 2) * row + (w as usize / 2) * 4 + 1];
                            (gs.unmap)(surface);
                        }
                        (gs.leave)();
                        (entered, mapped, green)
                    };
                    let done = obs_now();
                    let mut state = rb.state.lock().unwrap();
                    state.busy[i] = false;
                    state.done.push(ReadBack {
                        tick,
                        staged,
                        wait: entered - asked,
                        map: mapped - entered,
                        held: done - entered,
                        done,
                        green,
                    });
                }
            })
        };

        // On a software renderer, reading back a 1080p canvas can take
        // 100 ms even with a small source. Resize the canvas too, only
        // between sources and with the raw output disconnected.
        let resize = |mut video: VideoInfo| -> Result<(), String> {
            // SAFETY: the source and all outputs have stopped. Reattach
            // the same callback only after the new video output is live.
            unsafe {
                remove_raw(on_frame, param);
                let result = reset_video(&mut video);
                if result != 0 {
                    remove_raw_audio(0, on_audio, audio_param);
                    return Err(format!("{NAME}: obs_reset_video returned {result}"));
                }
                add_raw(std::ptr::null(), on_frame, param);
            }
            Ok(())
        };

        let mut lines = Vec::new();
        // Unbuffered first: OBS's audio mix keeps state from one source to
        // the next, and a delayed source before it shifts its sound. Test
        // the sender's 100 ms buffering step before the readback runs,
        // which can select a full second of delay on software renderers.
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Fault {
            None,
            Buffer,
            Stalls,
        }
        let runs = [
            (true, None, Fault::None),
            (true, None, Fault::Buffer),
            (false, None, Fault::Buffer),
            (false, None, Fault::Stalls),
            (false, None, Fault::None),
            (false, Some(0), Fault::None),
            (false, Some(5_000_000), Fault::None),
        ];
        let mut recovery_failures = Vec::new();
        for (unbuffered, map_after, fault) in runs {
            // Keep the 1080p latency runs unchanged. The recovery test
            // needs the picture delay below the 100 ms audio step, even
            // with two decoders and software rendering on a CI runner.
            let (w, h) = if fault != Fault::None {
                resize(VideoInfo {
                    base_width: 320,
                    base_height: 180,
                    output_width: 320,
                    output_height: 180,
                    ..original
                })?;
                (320, 180)
            } else {
                (w, h)
            };
            let log_from = obslog::len();
            let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
            let sender = Sender::start(
                SenderConfig {
                    id: "smoke-latency".into(),
                    name: "smoke latency".into(),
                    port: 0,
                    bind: None,
                    pairing: None,
                    codec: Codec::Jpeg,
                    quality: 90,
                    adaptive_quality: false,
                    has_video: true,
                    audio_tracks: 1,
                    tile_tolerance: Default::default(),
                },
                &discovery,
                |_| {},
            )
            .map_err(|e| format!("latency sender: {e}"))?;
            let address = format!("127.0.0.1:{}", sender.port());
            let handoffs = Arc::new(Handoffs::default());
            let probe = Receiver::start(
                ReceiverConfig {
                    id: "smoke-latency-probe".into(),
                    name: "smoke latency probe".into(),
                    target: Target::Manual(address.clone()),
                    bind: None,
                    pairing: None,
                    video: true,
                    audio: engine::AudioWanted::Track(0),
                    hold: Duration::from_secs(5),
                },
                handoffs.clone(),
                discovery.clone(),
            )
            .map_err(|e| format!("latency probe: {e}"))?;
            let address_c = CString::new(address).expect("no NUL");
            // SAFETY: libobs is running; every pointer passed is one libobs
            // just returned and has not released.
            let source = unsafe {
                let settings = (api.data_create)();
                (api.data_set_string)(settings, c"manual-address".as_ptr(), address_c.as_ptr());
                (api.data_set_bool)(settings, c"unbuffered".as_ptr(), unbuffered);
                let source = (api.create_private)(
                    c"obs-teleport-rs-source".as_ptr(),
                    c"smoke latency receiver".as_ptr(),
                    settings,
                );
                (api.data_release)(settings);
                set_output_source(0, source);
                source
            };

            // Connect, settle the clocks, then measure, on one schedule
            // stamped on its grid as OBS stamps frames, so the audio stays
            // sample-continuous with its timestamps, as a real sender's
            // does: OBS plays audio continuously and ignores timestamp
            // jumps under 70 ms.
            const WARM_UP: usize = 120;
            const BUFFER_AT: usize = 120;
            let interval = Duration::from_nanos(16_666_667);
            let mut next_audio = 0;
            let mut push = |i: usize, at: u64| {
                let planes = [
                    Plane {
                        data: &lumas[i % LEVELS],
                        linesize: w,
                    },
                    Plane {
                        data: &uv,
                        linesize: w / 2,
                    },
                    Plane {
                        data: &uv,
                        linesize: w / 2,
                    },
                ];
                let frame = FrameRef::new(PixelFormat::I420, w as u32, h as u32, &planes)
                    .expect("valid frame");
                sender.push_video(&frame, at, &color);
                // Keep capture timestamps continuous through a 100 ms
                // buffering step, or stall audio for 100 ms every third of
                // a second and flush the backlog. Video never waits.
                let due = match (fault, i.checked_sub(WARM_UP + BUFFER_AT)) {
                    (Fault::Buffer, Some(_)) => i - 6,
                    (Fault::Stalls, Some(n)) if n % 20 < 6 => return,
                    _ => i,
                };
                while next_audio <= due {
                    let sound = &audio_planes[next_audio % LEVELS];
                    let ts = at - (i - next_audio) as u64 * interval.as_nanos() as u64;
                    sender.push_audio(0, &[sound, sound], AUDIO_FRAMES as u32, tone::RATE, ts);
                    next_audio += 1;
                }
            };
            let mut lagged_at_start = 0;
            let rb = Arc::new(Rb::default());
            let rb_param = Arc::as_ptr(&rb).cast_mut().cast::<c_void>();
            let rb_thread = map_after.map(|after| {
                // SAFETY: `rb` outlives the callback, removed below.
                unsafe { add_rendered(on_rendered, rb_param) };
                mapper(rb.clone(), after)
            });
            const _: () = assert!(
                WARM_UP.is_multiple_of(LEVELS),
                "levels count from the first measured push"
            );
            // An odd phase against OBS's ticks, as a real sender has.
            std::thread::sleep(Duration::from_micros(4_321));
            let (start, base) = (Instant::now(), engine::clock::now());
            let mut pushed = Vec::with_capacity(FRAMES);
            for i in 0..WARM_UP + FRAMES {
                if i == WARM_UP {
                    shown.lock().unwrap().clear();
                    heard.lock().unwrap().1.clear();
                    handoffs.0.lock().unwrap().clear();
                    let mut state = rb.state.lock().unwrap();
                    state.done.clear();
                    state.staging.clear();
                    state.skipped = 0;
                    drop(state);
                    // SAFETY: libobs is running.
                    lagged_at_start = unsafe { lagged_frames() };
                }
                // Sleeps, then spins the last 2 ms: macOS oversleeps by a
                // millisecond or two, which a real sender's frames do not.
                let when = start + interval * i as u32;
                std::thread::sleep(
                    when.saturating_duration_since(Instant::now() + Duration::from_millis(2)),
                );
                while Instant::now() < when {
                    std::hint::spin_loop();
                }
                let at = base + interval.as_nanos() as u64 * i as u64;
                push(i, at);
                if i >= WARM_UP {
                    pushed.push(at);
                }
            }
            std::thread::sleep(Duration::from_millis(300));
            // SAFETY: libobs is running.
            let (lagged, frame_time) =
                unsafe { (lagged_frames() - lagged_at_start, average_frame_time()) };
            if let Some(thread) = rb_thread {
                // SAFETY: registered above with the same pair.
                unsafe { remove_rendered(on_rendered, rb_param) };
                rb.state.lock().unwrap().stop = true;
                rb.wake.notify_one();
                let _ = thread.join();
                let state = rb.state.lock().unwrap();
                // SAFETY: the surfaces were created by libobs and nothing
                // uses them any more.
                unsafe {
                    (gs.enter)();
                    for &surface in &state.surfaces {
                        (gs.destroy)(surface as *mut c_void);
                    }
                    (gs.leave)();
                }
            }
            // SAFETY: as above; the output channel lets go of the source.
            unsafe {
                set_output_source(0, std::ptr::null_mut());
                (api.source_release)(source);
            }
            drop(probe);
            drop(sender);
            if fault != Fault::None {
                resize(VideoInfo { ..original })?;
            }

            // Which push each record shows: the latest with its brightness
            // pushed at or before it.
            let which = |y: u8, at: u64| {
                let k = decode(y);
                (0..FRAMES)
                    .rev()
                    .find(|&i| i % LEVELS == k && pushed[i] <= at)
                    .filter(|&i| at - pushed[i] < 600_000_000)
            };
            let mut handoff = vec![None; FRAMES];
            for &(at, y) in handoffs.0.lock().unwrap().iter() {
                if let Some(i) = which(y, at) {
                    handoff[i].get_or_insert(at);
                }
            }
            let mut first = vec![None; FRAMES];
            let records = shown.lock().unwrap().clone();
            for &(now, tick, y) in &records {
                if let Some(i) = which(y, tick.max(now)) {
                    first[i].get_or_insert((tick, now));
                }
            }
            let shown_count = first.iter().filter(|f| f.is_some()).count();
            if shown_count == 0 {
                return Err(format!(
                    "{NAME}: OBS showed none of {FRAMES} frames ({} output frames)",
                    records.len()
                ));
            }
            let engine_ms: Vec<f64> = (0..FRAMES)
                .filter_map(|i| handoff[i].map(|at| ms(at as i64 - pushed[i] as i64)))
                .collect();
            let to_tick: Vec<f64> = (0..FRAMES)
                .filter_map(|i| first[i].map(|(tick, _)| ms(tick as i64 - pushed[i] as i64)))
                .collect();
            let wait: Vec<f64> = (0..FRAMES)
                .filter_map(|i| match (first[i], handoff[i]) {
                    (Some((tick, _)), Some(at)) => Some(ms(tick as i64 - at as i64)),
                    _ => None,
                })
                .collect();
            let readback: Vec<f64> = records
                .iter()
                .map(|&(now, tick, _)| ms(now as i64 - tick as i64))
                .collect();
            let total: Vec<f64> = (0..FRAMES)
                .filter_map(|i| first[i].map(|(_, now)| ms(now as i64 - pushed[i] as i64)))
                .collect();
            // When each frame's sound starts in OBS's mix. OBS rounds a
            // source's place down to a sample of its mix (`mix_audio` in
            // libobs), so sound played at its timestamp starts up to a
            // sample (21 µs) before it; counted from its push only, all of
            // it went unheard. A push counts from a millisecond before.
            const EARLY_NS: u64 = 1_000_000;
            let mut sound = vec![None; FRAMES];
            for &(at, v) in &heard.lock().unwrap().1 {
                if let Some(k) = audio_decode(v)
                    && let Some(i) = (0..FRAMES)
                        .rev()
                        .find(|&i| i % LEVELS == k && pushed[i] <= at + EARLY_NS)
                        .filter(|&i| at + EARLY_NS - pushed[i] < 600_000_000)
                {
                    sound[i].get_or_insert(at);
                }
            }
            if fault != Fault::None {
                // Count distinct tones in the actual OBS mix. Packet counts
                // and latency medians alone both miss a silent tail.
                let count = |slice: &[Option<u64>]| slice.iter().flatten().count();
                let before = count(&sound[BUFFER_AT - 60..BUFFER_AT]);
                // Catch the slower immediate-mode recovery even if the
                // final second has sound again.
                let end = next_audio - WARM_UP;
                let tail = count(&sound[end - 60..end]);
                let after = if unbuffered {
                    tail.min(count(&sound[BUFFER_AT + 36..BUFFER_AT + 96]))
                } else {
                    tail
                };
                let recent_logs = obslog::since(log_from);
                let buffered = recent_logs
                    .iter()
                    .any(|(_, line)| line.contains("milliseconds of audio buffering"));
                let video_resynced = recent_logs
                    .iter()
                    .any(|(_, line)| line.contains("synced to audio delay"));
                let tail_av: Vec<f64> = (end.saturating_sub(30)..end)
                    .filter_map(|i| match (first[i], sound[i]) {
                        (Some((tick, _)), Some(at)) => Some(ms(tick as i64 - at as i64)),
                        _ => None,
                    })
                    .collect();
                let tail_av_median = (!tail_av.is_empty()).then(|| {
                    let mut sorted = tail_av.clone();
                    sorted.sort_by(f64::total_cmp);
                    sorted[sorted.len() / 2]
                });
                let mode = if unbuffered { "immediate" } else { "buffered" };
                let event = match fault {
                    Fault::Buffer => "100 ms of added sender buffering",
                    Fault::Stalls => "100 ms audio stalls every 333 ms",
                    Fault::None => unreachable!(),
                };
                let av_note = tail_av_median
                    .map(|m| format!(", tail picture−sound {m:+.1} ms"))
                    .unwrap_or_default();
                let report = format!(
                    "  {mode} playback, {event}: {before}/60 tones heard before, {after}/60 after, receiver added buffering: {buffered}, video resynced: {video_resynced}{av_note}"
                );
                // In buffered playback, confirmed persistent 100 ms sender
                // buffering must trigger video A/V re-sync (and bring picture
                // within 35 ms of sound when OBS itself is not heavily render-
                // lagging), while recurring stalls without OBS buffering must
                // NOT move the video delay.
                let av_desynced = !unbuffered
                    && fault == Fault::Buffer
                    && (!video_resynced
                        || (lagged < 30 && tail_av_median.is_none_or(|m| m.abs() > 35.0)));
                let spurious_resync = fault == Fault::Stalls && video_resynced;
                if before < 50 || after < 50 || buffered || av_desynced || spurious_resync {
                    recovery_failures.push(format!(
                        "{report}, {shown_count}/{FRAMES} frames shown, {} audio level changes, {lagged} lagged frames, average render {:.1} ms",
                        heard.lock().unwrap().1.len(),
                        frame_time as f64 / 1e6,
                    ));
                }
                lines.push(report);
                continue;
            }
            let to_sound: Vec<f64> = (0..FRAMES)
                .filter_map(|i| sound[i].map(|at| ms(at as i64 - pushed[i] as i64)))
                .collect();
            let picture_after_sound: Vec<f64> = (0..FRAMES)
                .filter_map(|i| match (first[i], sound[i]) {
                    (Some((tick, _)), Some(at)) => Some(ms(tick as i64 - at as i64)),
                    _ => None,
                })
                .collect();
            let max = |v: &[f64]| v.iter().copied().fold(0.0f64, f64::max);
            let state = rb.state.lock().unwrap();
            if let Some(after) = map_after {
                let done = &state.done;
                let raw: std::collections::HashMap<u64, u8> =
                    records.iter().map(|&(_, tick, y)| (tick, y)).collect();
                let compared: Vec<bool> = done
                    .iter()
                    .filter_map(|r| {
                        raw.get(&r.tick).map(|&y| {
                            // OBS's RGB of a grey Y, and the raw output's Y of it.
                            let estimate = 16.0 + f64::from(r.green) * 219.0 / 255.0;
                            (estimate - f64::from(y)).abs() <= 2.5
                        })
                    })
                    .collect();
                let of = |f: &dyn Fn(&ReadBack) -> u64| -> Vec<f64> {
                    done.iter().map(|r| ms(f(r) as i64)).collect()
                };
                let in_memory = of(&|r| r.done - r.tick);
                let waits = of(&|r| r.wait);
                let maps = of(&|r| r.map);
                let held = of(&|r| r.held);
                let staged = of(&|r| r.staged - r.tick);
                let staging: Vec<f64> = state.staging.iter().map(|&n| ms(n as i64)).collect();
                lines.push(format!(
                    "  readback prototype, mapped {} ms after staging: {} frames read, {} skipped, {}/{} the same as OBS's raw output of that tick; p50 / p95 (max) ms: tick → staged {}, tick → frame in memory {} vs tick → raw output {}, waiting for the graphics context {} ({:.1}), map {} ({:.1}), context held {} ({:.1}), staging in OBS's render {} ({:.2}); OBS average render {:.2} ms, {lagged} lagged frames",
                    ms(after as i64),
                    done.len(),
                    state.skipped,
                    compared.iter().filter(|&&same| same).count(),
                    compared.len(),
                    pct(staged),
                    pct(in_memory),
                    pct(readback.clone()),
                    pct(waits.clone()),
                    max(&waits),
                    pct(maps.clone()),
                    max(&maps),
                    pct(held.clone()),
                    max(&held),
                    pct(staging.clone()),
                    max(&staging),
                    frame_time as f64 / 1e6,
                ));
            } else {
                lines.push(format!(
                    "  OBS alone: average render {:.2} ms, {lagged} lagged frames",
                    frame_time as f64 / 1e6
                ));
            }
            drop(state);
            lines.push(format!(
                "{NAME}, {}: {shown_count}/{FRAMES} frames shown, {} heard; p50 / p95 ms: engine push → hand-off {}, hand-off → OBS render tick {}, push → tick {}, push → sound in OBS's mix {}, picture after its sound {}, tick → raw output {}, push → raw output {}",
                if unbuffered { "unbuffered" } else { "buffered (default)" },
                to_sound.len(),
                pct(engine_ms),
                pct(wait),
                pct(to_tick),
                pct(to_sound),
                pct(picture_after_sound),
                pct(readback),
                pct(total),
            ));
        }

        // The sender goes away for a while and comes back on the same port,
        // as one restarting its output does. With the hold, OBS keeps the
        // last frame on screen; what matters is that it never goes black
        // and that OBS's pacing after the reconnect is no worse than before
        // the cut (OBS anchors a buffered source on its first frame).
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map_err(|e| e.to_string())?
            .port();
        // Brightness 31–126 before the cut and 131–226 after, so the held
        // frame is never taken for a new one, and neither is OBS's black.
        const GAP_LEVELS: usize = 20;
        let gap_level = |phase: usize, k: usize| (31 + phase * 100 + k * 5) as u8;
        let gap_decode = |y: u8| {
            let phase = usize::from(y >= 129);
            let k = ((i32::from(y) - 29 - phase as i32 * 100).max(0) / 5) as usize;
            (phase, k.min(GAP_LEVELS - 1))
        };
        let gap_lumas: Vec<Vec<u8>> = (0..2 * GAP_LEVELS)
            .map(|j| vec![gap_level(j / GAP_LEVELS, j % GAP_LEVELS); w * h])
            .collect();
        for (gap_ms, hold) in [(300u64, "5"), (1_500, "5"), (3_000, "5"), (1_500, "0")] {
            let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
            let start_sender = || {
                Sender::start(
                    SenderConfig {
                        id: "smoke-gap".into(),
                        name: "smoke gap".into(),
                        port,
                        bind: None,
                        pairing: None,
                        codec: Codec::Jpeg,
                        quality: 90,
                        adaptive_quality: false,
                        has_video: true,
                        audio_tracks: 0,
                        tile_tolerance: Default::default(),
                    },
                    &discovery,
                    |_| {},
                )
                .map_err(|e| format!("gap sender: {e}"))
            };
            let mut sender = Some(start_sender()?);
            let address_c = CString::new(format!("127.0.0.1:{port}")).expect("no NUL");
            let hold_c = CString::new(hold).expect("no NUL");
            // SAFETY: as for the latency source above.
            let source = unsafe {
                let settings = (api.data_create)();
                (api.data_set_string)(settings, c"manual-address".as_ptr(), address_c.as_ptr());
                (api.data_set_string)(settings, c"hold".as_ptr(), hold_c.as_ptr());
                let source = (api.create_private)(
                    c"obs-teleport-rs-source".as_ptr(),
                    c"smoke gap receiver".as_ptr(),
                    settings,
                );
                (api.data_release)(settings);
                set_output_source(0, source);
                source
            };
            let interval = Duration::from_nanos(16_666_667);
            let mut pushed: Vec<u64> = Vec::new();
            let run = |sender: &Sender, frames: usize, phase: usize, pushed: &mut Vec<u64>| {
                let start = Instant::now();
                for k in 0..frames {
                    std::thread::sleep(
                        (start + interval * k as u32).saturating_duration_since(Instant::now()),
                    );
                    let i = pushed.len();
                    let planes = [
                        Plane {
                            data: &gap_lumas[phase * GAP_LEVELS + i % GAP_LEVELS],
                            linesize: w,
                        },
                        Plane {
                            data: &uv,
                            linesize: w / 2,
                        },
                        Plane {
                            data: &uv,
                            linesize: w / 2,
                        },
                    ];
                    let frame = FrameRef::new(PixelFormat::I420, w as u32, h as u32, &planes)
                        .expect("valid frame");
                    let at = engine::clock::now();
                    sender.push_video(&frame, at, &color);
                    pushed.push(at);
                }
            };
            // Connect, settle, then a baseline before the cut.
            run(sender.as_ref().expect("started"), 180, 0, &mut pushed);
            shown.lock().unwrap().clear();
            let baseline = pushed.len()..pushed.len() + 120;
            run(sender.as_ref().expect("started"), 120, 0, &mut pushed);
            let cut = obs_now();
            drop(sender.take());
            std::thread::sleep(Duration::from_millis(gap_ms));
            let back = obs_now();
            sender = Some(start_sender()?);
            let first_new = pushed.len();
            run(sender.as_ref().expect("started"), 300, 1, &mut pushed);
            let end = obs_now();
            let after = pushed.len() - 120..pushed.len();
            std::thread::sleep(Duration::from_millis(300));
            // SAFETY: as above.
            unsafe {
                set_output_source(0, std::ptr::null_mut());
                (api.source_release)(source);
            }
            drop(sender.take());

            let which = |y: u8, at: u64| {
                let (phase, k) = gap_decode(y);
                let range = if phase == 0 {
                    0..first_new
                } else {
                    first_new..pushed.len()
                };
                range
                    .rev()
                    .find(|&i| i % GAP_LEVELS == k && pushed[i] <= at)
                    .filter(|&i| at - pushed[i] < 300_000_000)
            };
            let records = shown.lock().unwrap().clone();
            let black: Vec<f64> = records
                .iter()
                .filter(|&&(_, tick, y)| (cut..end).contains(&tick) && y <= 20)
                .map(|&(_, tick, _)| ms(tick as i64 - back as i64))
                .collect();
            let mut first = vec![None; pushed.len()];
            for &(_, tick, y) in &records {
                if y > 20
                    && let Some(i) = which(y, tick)
                {
                    first[i].get_or_insert(tick);
                }
            }
            let returned = (first_new..pushed.len())
                .find_map(|i| first[i])
                .map(|tick| ms(tick as i64 - back as i64));
            let to_tick = |range: std::ops::Range<usize>| -> Vec<f64> {
                range
                    .filter_map(|i| first[i].map(|tick| ms(tick as i64 - pushed[i] as i64)))
                    .collect()
            };
            lines.push(format!(
                "  sender gone {:.1} s, hold {hold} s: {} black ticks{}; new picture {} after the sender returned; push → tick p50 / p95 ms {} before, {} after",
                gap_ms as f64 / 1e3,
                black.len(),
                match (black.first(), black.last()) {
                    (Some(a), Some(b)) => format!(" ({a:.0} to {b:.0} ms after it returned)"),
                    _ => String::new(),
                },
                returned.map_or("never".into(), |ms| format!("{ms:.0} ms")),
                pct(to_tick(baseline)),
                pct(to_tick(after)),
            ));
        }

        // SAFETY: registered above with the same pairs; `shown` and `heard`
        // drop after.
        unsafe {
            remove_raw(on_frame, param);
            remove_raw_audio(0, on_audio, audio_param);
        }
        drop(shown);
        drop(heard);
        if !recovery_failures.is_empty() {
            return Err(format!(
                "audio recovery failed: {}",
                recovery_failures.join("\n")
            ));
        }
        Ok(lines.join("\n"))
    }

    /// Sound against picture when the two PCs' clocks differ, in real
    /// libobs: `smoke --drift`, about seven minutes, so a plain smoke skips
    /// it. Once the receiver maps the sender's clock onto its own, a sender
    /// whose clock runs `ppm` fast is one whose 48 kHz audio carries
    /// 48 000 × (1 + `ppm`) samples per local second, every packet stamped
    /// right. The sender here is exactly that: a frame and 800 samples
    /// every 1/60 s less `ppm`, stamped when due. (Rewriting a sender's
    /// timestamps, as the harness's link does, would not show it: the
    /// receiver maps them back and samples and stamps agree again.) OBS
    /// plays a source's audio sample after sample while its timestamps stay
    /// within 70 ms of that, so the sound slid against the picture until
    /// the plugin kept the samples in step with their timestamps
    /// (`engine::audio_timeline`). Reports push → picture and push → sound
    /// per 10 s, and the largest jump in push → sound from one frame to the
    /// next. A third run keeps the clock but stalls the stream twice, 60 ms
    /// and 150 ms, every frame held up pushed at once after, as a network
    /// or scheduling hiccup past the delay's headroom: OBS mixed past the
    /// missing audio and played the source a window (21.3 ms) late for good
    /// per window missed, until the plugin counted those windows too. Fails
    /// if a 10 s median of push → sound moves more than 3 ms from the first,
    /// push → sound jumps or the mix goes silent for 5 ms or more (both
    /// judged without stalls), under 99 % of the frames are heard (97 % with
    /// stalls), or OBS adds audio buffering, which would delay every source.
    ///
    /// # Safety
    /// As `obs_latency`, which runs before it and leaves OBS's video at
    /// 1920×1080 NV12.
    #[cfg(target_os = "macos")]
    unsafe fn audio_drift(api: &Api, lib: &libloading::Library) -> Result<String, String> {
        use engine::media::{FrameRef, PixelFormat, Plane};
        use engine::proto::{Codec, ColorInfo};
        use engine::{Sender, SenderConfig};
        use std::sync::{Arc, Mutex, OnceLock};
        use std::time::{Duration, Instant};

        const NAME: &str = "  sound against picture, sender clock off";
        /// Stalls as (start s, length s).
        type Stalls = &'static [(f64, f64)];
        /// (Sender clock error in ppm, seconds, stalls).
        const RUNS: [(f64, u64, Stalls); 3] = [
            (500.0, 180, &[]),
            (-500.0, 180, &[]),
            (0.0, 60, &[(20.0, 0.06), (40.0, 0.15)]),
        ];
        /// Left out of the windows: the source picks its delay 1 s in.
        const SETTLE_S: u64 = 2;
        const WINDOW_S: u64 = 10;
        const LEVELS: usize = 40;
        const AUDIO_FRAMES: usize = (tone::RATE / 60) as usize;
        const DRIFT_LIMIT_MS: f64 = 3.0;
        const JUMP_LIMIT_MS: f64 = 5.0;
        const HEARD_SHARE: f64 = 0.99;
        const HEARD_SHARE_STALLS: f64 = 0.97;
        let level = |i: usize| (16 + (i % LEVELS) * 5) as u8;
        let decode = |y: u8| ((i32::from(y) - 14).max(0) / 5).min(LEVELS as i32 - 1) as usize;
        let audio_level = |i: usize| 0.01 * ((i % LEVELS) + 1) as f32;
        let audio_decode = |v: f32| ((v * 100.0).round() as usize).checked_sub(1);

        /// `struct video_data`.
        #[repr(C)]
        struct VideoData {
            data: [*mut u8; 8],
            linesize: [u32; 8],
            timestamp: u64,
        }
        /// `struct audio_data`.
        #[repr(C)]
        struct AudioData {
            data: [*mut u8; 8],
            frames: u32,
            timestamp: u64,
        }
        type Gettime = unsafe extern "C" fn() -> u64;
        type GetVideo = unsafe extern "C" fn() -> *mut c_void;
        type SetOutputSource = unsafe extern "C" fn(u32, *mut c_void);
        type RawCallback = unsafe extern "C" fn(*mut c_void, *mut VideoData);
        type AddRaw = unsafe extern "C" fn(*const c_void, RawCallback, *mut c_void);
        type RemoveRaw = unsafe extern "C" fn(RawCallback, *mut c_void);
        type AudioCallback = unsafe extern "C" fn(*mut c_void, usize, *mut AudioData);
        type AddRawAudio = unsafe extern "C" fn(usize, *const c_void, AudioCallback, *mut c_void);
        type RemoveRawAudio = unsafe extern "C" fn(usize, AudioCallback, *mut c_void);

        static GETTIME: OnceLock<Gettime> = OnceLock::new();
        fn obs_now() -> u64 {
            // SAFETY: os_gettime_ns, set before this is first called.
            unsafe { GETTIME.get().expect("set first")() }
        }
        // SAFETY: each alias is the symbol's signature in the OBS 32 headers.
        let (
            gettime,
            get_video,
            set_output_source,
            add_raw,
            remove_raw,
            add_raw_audio,
            remove_raw_audio,
        ): (
            Gettime,
            GetVideo,
            SetOutputSource,
            AddRaw,
            RemoveRaw,
            AddRawAudio,
            RemoveRawAudio,
        ) = unsafe {
            (
                func(lib, b"os_gettime_ns")?,
                func(lib, b"obs_get_video")?,
                func(lib, b"obs_set_output_source")?,
                func(lib, b"obs_add_raw_video_callback")?,
                func(lib, b"obs_remove_raw_video_callback")?,
                func(lib, b"obs_add_raw_audio_callback")?,
                func(lib, b"obs_remove_raw_audio_callback")?,
            )
        };
        // SAFETY: libobs is running.
        if unsafe { get_video() }.is_null() {
            return Ok(format!("{NAME}: skipped, OBS has no video"));
        }
        let _ = GETTIME.set(gettime);

        /// (OBS render tick, centre luma) per output frame.
        type Shown = Mutex<Vec<(u64, u8)>>;
        unsafe extern "C" fn on_frame(param: *mut c_void, frame: *mut VideoData) {
            // SAFETY: libobs passes a valid NV12 1920×1080 frame; `param` is
            // the `Shown` registered below, alive until removed.
            unsafe {
                let frame = &*frame;
                let y = *frame.data[0].add(540 * frame.linesize[0] as usize + 960);
                let shown = &*(param as *const Shown);
                shown.lock().unwrap().push((frame.timestamp, y));
            }
        }
        /// (time, level) at each change of level in track 1 of OBS's mix.
        type Heard = Mutex<(f32, Vec<(u64, f32)>)>;
        unsafe extern "C" fn on_audio(param: *mut c_void, _mix: usize, data: *mut AudioData) {
            // SAFETY: libobs passes float planar audio of `frames` samples
            // per channel at tone::RATE; `param` is the `Heard` registered
            // below, alive until removed.
            unsafe {
                let data = &*data;
                if data.data[0].is_null() {
                    return;
                }
                let samples =
                    std::slice::from_raw_parts(data.data[0].cast::<f32>(), data.frames as usize);
                let heard = &*(param as *const Heard);
                let mut heard = heard.lock().unwrap();
                for (j, &v) in samples.iter().enumerate() {
                    if (v - heard.0).abs() > 0.002 {
                        heard.0 = v;
                        let at = data.timestamp + j as u64 * 1_000_000_000 / u64::from(tone::RATE);
                        heard.1.push((at, v));
                    }
                }
            }
        }
        let shown: Box<Shown> = Box::default();
        let heard: Box<Heard> = Box::default();
        let param = std::ptr::from_ref::<Shown>(&shown)
            .cast_mut()
            .cast::<c_void>();
        let audio_param = std::ptr::from_ref::<Heard>(&heard)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: `shown` and `heard` outlive the callbacks, removed below.
        unsafe {
            add_raw(std::ptr::null(), on_frame, param);
            add_raw_audio(0, std::ptr::null(), on_audio, audio_param);
        }

        let color = ColorInfo {
            matrix: [
                1.164_384, 0.0, 1.792_741, -0.972_945, 1.164_384, -0.213_249, -0.532_909,
                0.301_483, 1.164_384, 2.112_402, 0.0, -1.133_402, 0.0, 0.0, 0.0, 1.0,
            ],
            range_min: [16.0 / 255.0; 3],
            range_max: [235.0 / 255.0, 240.0 / 255.0, 240.0 / 255.0],
            full_range: false,
        };
        let (w, h) = (1920usize, 1080usize);
        let uv = vec![128u8; (w / 2) * (h / 2)];
        let lumas: Vec<Vec<u8>> = (0..LEVELS).map(|i| vec![level(i); w * h]).collect();
        let audio_planes: Vec<Vec<f32>> = (0..LEVELS)
            .map(|k| vec![audio_level(k); AUDIO_FRAMES])
            .collect();
        let ms = |ns: i64| ns as f64 / 1e6;
        let median = |mut v: Vec<f64>| -> Option<f64> {
            v.sort_by(f64::total_cmp);
            v.get(v.len() / 2).copied()
        };

        let mut lines = Vec::new();
        let mut failures = Vec::new();
        for (ppm, seconds, stalls) in RUNS {
            let log_from = obslog::len();
            let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
            let sender = Sender::start(
                SenderConfig {
                    id: "smoke-drift".into(),
                    name: "smoke drift".into(),
                    port: 0,
                    bind: None,
                    pairing: None,
                    codec: Codec::Jpeg,
                    quality: 90,
                    adaptive_quality: false,
                    has_video: true,
                    audio_tracks: 1,
                    tile_tolerance: Default::default(),
                },
                &discovery,
                |_| {},
            )
            .map_err(|e| format!("drift sender: {e}"))?;
            let address_c = CString::new(format!("127.0.0.1:{}", sender.port())).expect("no NUL");
            // SAFETY: libobs is running; every pointer passed is one libobs
            // just returned and has not released.
            let source = unsafe {
                let settings = (api.data_create)();
                (api.data_set_string)(settings, c"manual-address".as_ptr(), address_c.as_ptr());
                let source = (api.create_private)(
                    c"obs-teleport-rs-source".as_ptr(),
                    c"smoke drift receiver".as_ptr(),
                    settings,
                );
                (api.data_release)(settings);
                set_output_source(0, source);
                source
            };
            shown.lock().unwrap().clear();
            heard.lock().unwrap().1.clear();

            // A frame and its 800 samples every 1/60 s less `ppm`.
            let step_ns = 1e9 / 60.0 / (1.0 + ppm * 1e-6);
            let frames = (seconds as f64 * 1e9 / step_ns) as usize;
            // An odd phase against OBS's ticks, as a real sender has.
            std::thread::sleep(Duration::from_micros(4_321));
            let (start, base) = (Instant::now(), obs_now());
            let mut pushed = Vec::with_capacity(frames);
            let mut max_push_lag_ns = 0;
            for i in 0..frames {
                let offset = (step_ns * i as f64) as u64;
                // A frame due in a stall goes when the stall ends.
                let due = stalls
                    .iter()
                    .map(|&(at, length)| ((at * 1e9) as u64, ((at + length) * 1e9) as u64))
                    .find(|(at, end)| (*at..*end).contains(&offset))
                    .map_or(offset, |(_, end)| end);
                let when = start + Duration::from_nanos(due);
                std::thread::sleep(
                    when.saturating_duration_since(Instant::now() + Duration::from_millis(2)),
                );
                while Instant::now() < when {
                    std::hint::spin_loop();
                }
                let at = base + offset;
                let planes = [
                    Plane {
                        data: &lumas[i % LEVELS],
                        linesize: w,
                    },
                    Plane {
                        data: &uv,
                        linesize: w / 2,
                    },
                    Plane {
                        data: &uv,
                        linesize: w / 2,
                    },
                ];
                let frame = FrameRef::new(PixelFormat::I420, w as u32, h as u32, &planes)
                    .expect("valid frame");
                sender.push_video(&frame, at, &color);
                let sound = &audio_planes[i % LEVELS];
                sender.push_audio(0, &[sound, sound], AUDIO_FRAMES as u32, tone::RATE, at);
                // Keep the nominal timestamps. Measure scheduler stalls separately.
                max_push_lag_ns = max_push_lag_ns.max(obs_now().saturating_sub(at));
                pushed.push(at);
            }
            std::thread::sleep(Duration::from_millis(300));
            // SAFETY: as above; the output channel lets go of the source.
            unsafe {
                set_output_source(0, std::ptr::null_mut());
                (api.source_release)(source);
            }
            drop(sender);

            // The push a record shows: the latest with its level pushed at
            // or before it, within 600 ms.
            let which = |k: usize, at: u64| {
                let end = pushed.partition_point(|&p| p <= at);
                (end.saturating_sub(LEVELS)..end)
                    .rev()
                    .find(|&i| i % LEVELS == k)
                    .filter(|&i| at - pushed[i] < 600_000_000)
            };
            let mut picture = vec![None; frames];
            for &(tick, y) in shown.lock().unwrap().iter() {
                if let Some(i) = which(decode(y), tick) {
                    picture[i].get_or_insert(tick);
                }
            }
            let mut sound = vec![None; frames];
            for &(at, v) in &heard.lock().unwrap().1 {
                if let Some(i) = audio_decode(v).and_then(|k| which(k, at)) {
                    sound[i].get_or_insert(at);
                }
            }
            let after =
                |of: &[Option<u64>], i: usize| of[i].map(|at| ms(at as i64 - pushed[i] as i64));
            let window = |of: &[Option<u64>], from_s: u64| {
                let (from, to) = (
                    base + from_s * 1_000_000_000,
                    base + (from_s + WINDOW_S) * 1_000_000_000,
                );
                median(
                    (0..frames)
                        .filter(|&i| (from..to).contains(&pushed[i]))
                        .filter_map(|i| after(of, i))
                        .collect(),
                )
            };
            let windows: Vec<u64> = (SETTLE_S..seconds).step_by(WINDOW_S as usize).collect();
            let row = |of: &[Option<u64>]| {
                windows
                    .iter()
                    .map(|&s| window(of, s).map_or("–".into(), |v| format!("{v:.0}")))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            // The largest change of push → sound between consecutive heard
            // frames after settling, and when.
            let settled = base + SETTLE_S * 1_000_000_000;
            let silent_ms = ms(tone::longest_silence_ns(&heard.lock().unwrap().1, settled) as i64);
            let push_lag_ms = ms(max_push_lag_ns as i64);
            let heard_after: Vec<(usize, f64)> = (0..frames)
                .filter(|&i| pushed[i] >= settled)
                .filter_map(|i| after(&sound, i).map(|v| (i, v)))
                .collect();
            let jump = heard_after
                .windows(2)
                .map(|p| (p[1].0, p[1].1 - p[0].1))
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()));
            let shown_count = picture.iter().filter(|p| p.is_some()).count();
            let heard_count = sound.iter().filter(|s| s.is_some()).count();
            let sound_windows: Vec<f64> =
                windows.iter().filter_map(|&s| window(&sound, s)).collect();
            let drift = sound_windows.first().map_or(f64::INFINITY, |first| {
                sound_windows
                    .iter()
                    .map(|v| (v - first).abs())
                    .fold(0.0, f64::max)
            });
            let largest_jump = jump.map_or(f64::INFINITY, |(_, d)| d.abs());
            let heard_share = if stalls.is_empty() {
                HEARD_SHARE
            } else {
                HEARD_SHARE_STALLS
            };
            let buffering: Vec<String> = obslog::since(log_from)
                .into_iter()
                .map(|(_, l)| l)
                .filter(|l| l.contains("audio buffering"))
                .collect();
            if drift > DRIFT_LIMIT_MS
                || (stalls.is_empty() && largest_jump.max(silent_ms) >= JUMP_LIMIT_MS)
                || (heard_count as f64) < heard_share * frames as f64
                || !buffering.is_empty()
            {
                failures.push(format!(
                    "{ppm:+} ppm, stalls {stalls:?}: push → sound moved {drift:.1} ms (limit {DRIFT_LIMIT_MS}), jumped {largest_jump:.1} ms, longest silence {silent_ms:.1} ms (limit {JUMP_LIMIT_MS} without stalls), {heard_count}/{frames} heard; OBS: {buffering:?}"
                ));
            }
            let stalled = if stalls.is_empty() {
                String::new()
            } else {
                format!(
                    ", stalled {}",
                    stalls
                        .iter()
                        .map(|(at, length)| format!("{:.0} ms at {at:.0} s", length * 1e3))
                        .collect::<Vec<_>>()
                        .join(" and ")
                )
            };
            lines.push(format!(
                "{NAME} {ppm:+} ppm{stalled}, {seconds} s: {shown_count}/{frames} frames shown, {heard_count} heard; median ms per {WINDOW_S} s from {SETTLE_S} s: push → picture {}; push → sound {}; largest jump in push → sound {}, longest silence {silent_ms:.1} ms, latest push {push_lag_ms:.1} ms behind schedule",
                row(&picture),
                row(&sound),
                jump.map_or("–".into(), |(i, d)| format!(
                    "{d:+.1} ms at {:.0} s",
                    ms(pushed[i] as i64 - base as i64) / 1e3
                )),
            ));
        }
        // SAFETY: registered above with the same pairs; `shown` and `heard`
        // drop after.
        unsafe {
            remove_raw(on_frame, param);
            remove_raw_audio(0, on_audio, audio_param);
        }
        drop(shown);
        drop(heard);
        if failures.is_empty() {
            Ok(lines.join("\n"))
        } else {
            Err(format!(
                "{}\n{NAME}: {}",
                lines.join("\n"),
                failures.join("; ")
            ))
        }
    }

    /// A sender reachable over two paths:
    /// a picture source streams over one, the path goes silent both
    /// ways, closing nothing, as a pulled cable does, and OBS's raw output
    /// shows how long the picture had no new frame, everything included:
    /// noticing, the other path's handshake, and the delay the new
    /// connection picks. The second path is announced over mDNS and the
    /// first is the source's remembered address, so the plugin knows both
    /// as it would a sender's cable and Wi-Fi. Fails if no new picture
    /// shows before the lost path comes back, and, where OBS kept up, if
    /// the picture is frozen for 2 s or more, the plan's bar.
    ///
    /// # Safety
    /// libobs is running with the plugin loaded and video set up (by
    /// `h264_through_videotoolbox`); the functions are libobs's.
    #[cfg(target_os = "macos")]
    unsafe fn failover(api: &Api, lib: &libloading::Library) -> Result<String, String> {
        use engine::media::{FrameRef, PixelFormat, Plane};
        use engine::proto::{Codec, ColorInfo};
        use engine::{Sender, SenderConfig};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Mutex, OnceLock};
        use std::time::{Duration, Instant};

        const NAME: &str = "  failover in OBS";
        /// The frame index is written as three digits of this base, one
        /// per third of the picture, as flat grey a JPEG keeps.
        const LEVELS: usize = 40;
        const LONGEST: Duration = Duration::from_secs(2);
        let level = |k: usize| (16 + k * 5) as u8;
        let digit = |y: u8| -> Option<usize> {
            let k = (i32::from(y) - 14) / 5;
            (y >= 14 && (k as usize) < LEVELS).then_some(k as usize)
        };

        /// `struct video_data`.
        #[repr(C)]
        struct VideoData {
            data: [*mut u8; 8],
            linesize: [u32; 8],
            timestamp: u64,
        }
        type Gettime = unsafe extern "C" fn() -> u64;
        type GetVideo = unsafe extern "C" fn() -> *mut c_void;
        type SetOutputSource = unsafe extern "C" fn(u32, *mut c_void);
        type RawCallback = unsafe extern "C" fn(*mut c_void, *mut VideoData);
        type AddRaw = unsafe extern "C" fn(*const c_void, RawCallback, *mut c_void);
        type RemoveRaw = unsafe extern "C" fn(RawCallback, *mut c_void);
        type Count = unsafe extern "C" fn() -> u32;
        static GETTIME: OnceLock<Gettime> = OnceLock::new();
        fn obs_now() -> u64 {
            // SAFETY: os_gettime_ns, set before this is first called.
            unsafe { GETTIME.get().expect("set first")() }
        }
        // SAFETY: each alias is the symbol's signature in the OBS 32 headers.
        let (gettime, get_video, set_output_source, add_raw, remove_raw): (
            Gettime,
            GetVideo,
            SetOutputSource,
            AddRaw,
            RemoveRaw,
        ) = unsafe {
            (
                func(lib, b"os_gettime_ns")?,
                func(lib, b"obs_get_video")?,
                func(lib, b"obs_set_output_source")?,
                func(lib, b"obs_add_raw_video_callback")?,
                func(lib, b"obs_remove_raw_video_callback")?,
            )
        };
        // SAFETY: as above.
        let (lagged_frames, total_frames): (Count, Count) = unsafe {
            (
                func(lib, b"obs_get_lagged_frames")?,
                func(lib, b"obs_get_total_frames")?,
            )
        };
        // SAFETY: libobs is running.
        let frame_counts = || unsafe { (lagged_frames(), total_frames()) };
        // SAFETY: libobs is running.
        if unsafe { get_video() }.is_null() {
            return Ok(format!("{NAME}: skipped, OBS has no video"));
        }
        let _ = GETTIME.set(gettime);
        engine::clock::set(obs_now);

        /// (render tick, the three luma digits) per output frame.
        type Shown = Mutex<Vec<(u64, [u8; 3])>>;
        unsafe extern "C" fn on_frame(param: *mut c_void, frame: *mut VideoData) {
            // SAFETY: libobs passes a valid NV12 1920×1080 frame; `param` is
            // the `Shown` registered below, alive until removed.
            unsafe {
                let frame = &*frame;
                let row = frame.data[0].add(540 * frame.linesize[0] as usize);
                let y = [*row.add(320), *row.add(960), *row.add(1600)];
                let shown = &*(param as *const Shown);
                shown.lock().unwrap().push((frame.timestamp, y));
            }
        }

        // Status text of a source, from its properties.
        let status = |source: *mut c_void| -> String {
            // SAFETY: `source` is alive; the properties are destroyed here.
            unsafe {
                let props = (api.source_properties)(source);
                let property = (api.properties_get)(props, c"status".as_ptr());
                let text = if property.is_null() {
                    String::new()
                } else {
                    let raw = (api.property_description)(property);
                    if raw.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(raw).to_string_lossy().into_owned()
                    }
                };
                (api.properties_destroy)(props);
                // The first line; the rest is rates.
                text.lines().next().unwrap_or_default().to_owned()
            }
        };

        let log_from = obslog::len();
        let discovery = engine::Discovery::new().map_err(|e| e.to_string())?;
        // Only advertise the relay. The sender must identify itself with
        // the relay's announced id, and a direct path would bypass the cut.
        let paths_id = "smoke-failover-paths";
        let sender = Sender::listen(
            SenderConfig {
                id: paths_id.into(),
                name: "smoke failover".into(),
                port: 0,
                bind: None,
                pairing: None,
                codec: Codec::Jpeg,
                quality: 90,
                adaptive_quality: false,
                has_video: true,
                audio_tracks: 0,
                tile_tolerance: Default::default(),
            },
            |_| {},
        )
        .map_err(|e| format!("failover sender: {e}"))?;
        let upstream: std::net::SocketAddr = ([127, 0, 0, 1], sender.port()).into();
        // The remembered path, on loopback, and one on every address.
        let remembered =
            relay::Relay::start("127.0.0.1:0", upstream).map_err(|e| format!("relay: {e}"))?;
        let announced =
            relay::Relay::start("[::]:0", upstream).map_err(|e| format!("relay: {e}"))?;
        let _announcer = discovery
            .announce(
                &engine::proto::announce::Announce {
                    id: paths_id.into(),
                    name: "smoke failover".into(),
                    protocol: engine::proto::PROTOCOL_VERSION,
                    auth: engine::proto::announce::Auth::Open,
                    codecs: vec![Codec::Jpeg],
                    has_audio: false,
                    has_video: true,
                    version: env!("CARGO_PKG_VERSION").into(),
                },
                announced.port(),
                None,
            )
            .map_err(|e| format!("announce: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while discovery
            .find(paths_id)
            .is_none_or(|p| p.addresses.is_empty())
        {
            if Instant::now() > deadline {
                return Ok(format!(
                    "{NAME}: skipped, discovery did not find the second path"
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let shown: Box<Shown> = Box::default();
        let param = std::ptr::from_ref::<Shown>(&shown)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: `shown` outlives the callback, removed before it drops.
        unsafe { add_raw(std::ptr::null(), on_frame, param) };
        let id_c = CString::new(paths_id).expect("no NUL");
        let remembered_c =
            CString::new(format!("127.0.0.1:{}", remembered.port())).expect("no NUL");
        // SAFETY: libobs is running; every pointer passed is one libobs
        // just returned and has not released.
        let source = unsafe {
            let settings = (api.data_create)();
            (api.data_set_string)(settings, c"stream".as_ptr(), id_c.as_ptr());
            (api.data_set_string)(settings, c"remembered-id".as_ptr(), id_c.as_ptr());
            (api.data_set_string)(
                settings,
                c"remembered-address".as_ptr(),
                remembered_c.as_ptr(),
            );
            let source = (api.create_private)(
                c"obs-teleport-rs-source".as_ptr(),
                c"smoke failover receiver".as_ptr(),
                settings,
            );
            (api.data_release)(settings);
            set_output_source(0, source);
            source
        };

        let color = ColorInfo {
            matrix: [
                1.164_384, 0.0, 1.792_741, -0.972_945, 1.164_384, -0.213_249, -0.532_909,
                0.301_483, 1.164_384, 2.112_402, 0.0, -1.133_402, 0.0, 0.0, 0.0, 1.0,
            ],
            range_min: [16.0 / 255.0; 3],
            range_max: [235.0 / 255.0, 240.0 / 255.0, 240.0 / 255.0],
            full_range: false,
        };
        let (w, h) = (1920usize, 1080usize);
        let uv = vec![128u8; (w / 2) * (h / 2)];
        let mut luma = vec![0u8; w * h];
        let pushed: Mutex<Vec<u64>> = Mutex::new(Vec::new());
        let stop = AtomicBool::new(false);
        let mut events: Vec<String> = Vec::new();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let interval = Duration::from_nanos(16_666_667);
                let start = Instant::now();
                let mut i = 0usize;
                while !stop.load(Ordering::Acquire) && i < LEVELS * LEVELS * LEVELS {
                    std::thread::sleep(
                        (start + interval * i as u32).saturating_duration_since(Instant::now()),
                    );
                    let digits = [i % LEVELS, i / LEVELS % LEVELS, i / (LEVELS * LEVELS)];
                    for row in luma.chunks_exact_mut(w) {
                        for (third, d) in row.chunks_exact_mut(w / 3).zip(digits) {
                            third.fill(level(d));
                        }
                    }
                    let planes = [
                        Plane {
                            data: &luma,
                            linesize: w,
                        },
                        Plane {
                            data: &uv,
                            linesize: w / 2,
                        },
                        Plane {
                            data: &uv,
                            linesize: w / 2,
                        },
                    ];
                    let frame = FrameRef::new(PixelFormat::I420, w as u32, h as u32, &planes)
                        .expect("valid frame");
                    let at = engine::clock::now();
                    sender.push_video(&frame, at, &color);
                    pushed.lock().unwrap().push(at);
                    i += 1;
                }
            });
            let wait_for = |what: &dyn Fn(&str) -> bool, within: Duration| -> Option<String> {
                let deadline = Instant::now() + within;
                loop {
                    let text = status(source);
                    if what(&text) {
                        return Some(text);
                    }
                    if Instant::now() > deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            };
            let result = (|| {
                let text = wait_for(&|t| t.contains("<b>Receiving</b>"), Duration::from_secs(10))
                    .ok_or("the source never connected")?;
                events.push(format!("connected: {text}"));
                // The delay is picked 1 s in; then a stretch to compare.
                std::thread::sleep(Duration::from_secs(4));
                // The path in use is the one carrying the video.
                let before = (remembered.carried(), announced.carried());
                std::thread::sleep(Duration::from_millis(300));
                let busy_remembered = remembered.carried() - before.0;
                let busy_announced = announced.carried() - before.1;
                let (in_use, name) = if busy_remembered > busy_announced {
                    (&remembered, "remembered loopback path")
                } else {
                    (&announced, "announced path")
                };
                let at_cut = frame_counts();
                let cut = obs_now();
                in_use.set_silent(true);
                events.push(format!("silenced the {name} (port {})", in_use.port()));
                let moved = wait_for(&|t| t.contains("Lost the"), Duration::from_secs(4));
                std::thread::sleep(Duration::from_secs(3));
                // The receiver comes back only to a better kind of path:
                // where discovery found the second path on loopback too (a
                // CI runner), the move is from virtual to virtual and there
                // is nothing to come back to.
                let same_kind = moved.as_deref().is_some_and(|text| {
                    ["wired", "Wi-Fi", "virtual"]
                        .iter()
                        .any(|kind| text.contains(&format!("Lost the {kind} path; now on {kind}")))
                });
                events.push(match moved {
                    Some(text) => format!("moved: {text}"),
                    None => format!("did not move: {}", status(source)),
                });
                in_use.set_silent(false);
                let revived = obs_now();
                let at_revival = frame_counts();
                // Coming back: the better path is tried 10 s into the
                // connection that took over and streams beside it for 1 s.
                let back = wait_for(&|t| t.contains("Moved from"), Duration::from_secs(14));
                let back_at = obs_now();
                events.push(match back {
                    Some(ref text) => format!("moved back: {text}"),
                    None if same_kind => format!(
                        "did not move back, as expected: both paths are the same kind; {}",
                        status(source)
                    ),
                    None => format!("did not move back: {}", status(source)),
                });
                std::thread::sleep(Duration::from_secs(2));
                let before = (remembered.carried(), announced.carried());
                std::thread::sleep(Duration::from_millis(300));
                events.push(format!(
                    "carried over 300 ms at the end: {} kB on the remembered path, {} kB on the announced one",
                    (remembered.carried() - before.0) / 1000,
                    (announced.carried() - before.1) / 1000
                ));
                let counts = [at_cut, at_revival, frame_counts()];
                Ok::<_, String>((cut, revived, back.map(|_| back_at), same_kind, counts))
            })();
            stop.store(true, Ordering::Release);
            result
        });
        if result.is_ok() {
            std::thread::sleep(Duration::from_millis(300));
        }
        // Unregister before returning an error, too: the callback borrows `shown`.
        // SAFETY: as above; the output channel lets go of the source.
        unsafe {
            set_output_source(0, std::ptr::null_mut());
            (api.source_release)(source);
            remove_raw(on_frame, param);
        }
        drop(sender);
        let (cut, revived, back_at, same_kind, counts) = result?;

        // Each output frame's push, from its digits; black and mixed
        // frames read as none.
        let pushed = pushed.into_inner().unwrap();
        let records = shown.lock().unwrap().clone();
        let mut newest: Option<usize> = None;
        // Render ticks that showed a frame newer than any before.
        let mut fresh: Vec<(u64, usize)> = Vec::new();
        // Ticks that showed a frame older than one shown before them.
        let mut backward: Vec<u64> = Vec::new();
        for &(tick, y) in &records {
            let (Some(a), Some(b), Some(c)) = (digit(y[0]), digit(y[1]), digit(y[2])) else {
                continue;
            };
            let i = a + b * LEVELS + c * LEVELS * LEVELS;
            if i >= pushed.len() || pushed[i] > tick {
                continue;
            }
            if newest.is_none_or(|n| i > n) {
                newest = Some(i);
                fresh.push((tick, i));
            } else if newest.is_some_and(|n| i < n) {
                backward.push(tick);
            }
        }
        let ms = |ns: u64| ns as f64 / 1e6;
        // The longest stretch with no new frame within `range` of ticks.
        let longest = |range: std::ops::Range<u64>| -> u64 {
            fresh
                .windows(2)
                .filter(|p| range.contains(&p[1].0))
                .map(|p| p[1].0 - p[0].0)
                .max()
                .unwrap_or(0)
        };
        // Over a stretch of ticks: how many there were, how many showed a
        // new frame, and push → tick p50 / p95 of those.
        let stretch = |range: std::ops::Range<u64>| -> String {
            let ticks = records.iter().filter(|(t, _)| range.contains(t)).count();
            let mut late: Vec<f64> = fresh
                .iter()
                .filter(|(t, _)| range.contains(t))
                .map(|&(t, i)| ms(t - pushed[i]))
                .collect();
            late.sort_by(f64::total_cmp);
            let at = |q: usize| late.get(late.len() * q / 100).copied().unwrap_or(0.0);
            format!(
                "{} of {ticks} ticks showed a new frame, push → tick p50 / p95 {:.0} / {:.0} ms",
                late.len(),
                at(50),
                at(95)
            )
        };
        const TWO_S: u64 = 2_000_000_000;
        let before = longest(cut.saturating_sub(TWO_S)..cut);
        let frozen = longest(cut..revived);
        let back = fresh
            .iter()
            .find(|&&(_, i)| pushed[i] >= cut)
            .map(|&(tick, _)| tick);
        // The delay each connection picked, as the source logged it.
        let delays: Vec<String> = obslog::since(log_from)
            .into_iter()
            .filter_map(|(_, l)| {
                l.split_once("'smoke failover receiver' plays ")
                    .map(|(_, d)| d.trim_end_matches(" after capture").to_owned())
            })
            .collect();
        let mut line = format!(
            "{NAME}: picture frozen {:.0} ms at the cut (longest stretch without a new frame; {:.0} ms in the 2 s before); first frame pushed after the cut shown {} after it; delays picked {}",
            ms(frozen),
            ms(before),
            back.map_or("never".into(), |tick| format!("{:.0} ms", ms(tick - cut))),
            delays.join(", "),
        );
        line += &format!(
            "\n    2 s before the cut: {}",
            stretch(cut.saturating_sub(TWO_S)..cut)
        );
        if let Some(tick) = back {
            line += &format!(
                "\n    2 s from the first new frame: {}",
                stretch(tick..tick + TWO_S)
            );
        }
        // The move back happens between the revival and the status saying
        // so, which is read every 50 ms.
        let end = records.last().map_or(revived, |&(tick, _)| tick);
        let back_frozen = longest(revived + 500_000_000..end);
        if let Some(at) = back_at {
            line += &format!(
                "\n    coming back: longest stretch without a new frame {:.0} ms from 0.5 s after the revival on; {} tick(s) showed an older frame than one before; the 2 s after the move: {}",
                ms(back_frozen),
                backward.len(),
                stretch(at..at + TWO_S)
            );
        }
        // More than one tick in twenty lagged, as in the steps before: OBS
        // fell behind, and the picture it shows with it, so how long it
        // froze says more about the machine than about the move.
        let lag = |[from, to]: [(u32, u32); 2], what: &str| -> Option<String> {
            let lagged = to.0.wrapping_sub(from.0);
            let rendered = to.1.wrapping_sub(from.1);
            (lagged * 20 > rendered + lagged)
                .then(|| format!("OBS lagged {lagged} of {} frames {what}", rendered + lagged))
        };
        let cut_lag = lag(
            [counts[0], counts[1]],
            "from the cut to the revival, so the 2 s bar is not checked",
        );
        let back_lag = lag(
            [counts[1], counts[2]],
            "from the revival on, so the 200 ms bar for moving back is not checked",
        );
        for note in cut_lag.iter().chain(&back_lag) {
            line += &format!("\n    {note}");
        }
        for event in &events {
            line += &format!("\n    {event}");
        }
        if back.is_none_or(|tick| tick >= revived) {
            return Err(format!(
                "{line}\n  no new picture until the lost path came back"
            ));
        }
        if cut_lag.is_none() && Duration::from_nanos(frozen) >= LONGEST {
            return Err(format!("{line}\n  frozen for {LONGEST:?} or more"));
        }
        if back_at.is_none() && !same_kind {
            return Err(format!("{line}\n  did not move back to the better path"));
        }
        if back_at.is_some() && !backward.is_empty() {
            return Err(format!("{line}\n  moving back showed an older frame"));
        }
        if back_at.is_some() && back_lag.is_none() && back_frozen >= 200_000_000 {
            return Err(format!("{line}\n  moving back froze 200 ms or more"));
        }
        Ok(line)
    }

    /// A picture source set to delay a microphone and a camera: once its
    /// connection picks a delay, the microphone's Sync Offset gains it on
    /// top of the user's own and the camera gets the nearest render delay.
    /// Deleting the source takes both back, keeping what the user
    /// changed meanwhile. Stand-ins: an audio-track source as the
    /// microphone, a picture source as the camera. Needs OBS's obs-filters
    /// module and video.
    ///
    /// # Safety
    /// libobs is started with the plugin loaded and video set up; the
    /// functions are libobs's.
    #[cfg(target_os = "macos")]
    unsafe fn lineup(
        api: &Api,
        lib: &libloading::Library,
        libobs: &Path,
        open_module: OpenModule,
        init_module: InitModule,
        camera_chaos: bool,
    ) -> Result<String, String> {
        use engine::media::{FrameRef, PixelFormat, Plane};
        use engine::proto::{Codec, ColorInfo};
        use engine::{Sender, SenderConfig};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        const NAME: &str = "  microphone and camera delayed to match";
        let skip = |why: &str| {
            if camera_chaos {
                Err(format!("{NAME}: {why}"))
            } else {
                Ok(format!("{NAME}: skipped, {why}"))
            }
        };
        let Some(contents) = libobs.ancestors().find(|p| p.ends_with("Contents")) else {
            return skip("libobs is not inside OBS.app");
        };
        let bundle = contents.join("PlugIns/obs-filters.plugin/Contents");
        let binary = bundle.join("MacOS/obs-filters");
        if !binary.exists() {
            return skip("OBS has no obs-filters plugin");
        }
        type Task = unsafe extern "C" fn(*mut c_void);
        type TaskHandler = unsafe extern "C" fn(Task, *mut c_void, bool);
        type SetUiTaskHandler = unsafe extern "C" fn(TaskHandler);
        type GetString = unsafe extern "C" fn(*mut c_void) -> *const c_char;
        type GetOffset = unsafe extern "C" fn(*mut c_void) -> i64;
        type SetOffset = unsafe extern "C" fn(*mut c_void, i64);
        type FilterByName = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
        // SAFETY: each alias is the symbol's signature in the OBS 32 headers.
        let (set_ui_handler, get_uuid, get_offset, set_offset, filter_by_name, remove): (
            SetUiTaskHandler,
            GetString,
            GetOffset,
            SetOffset,
            FilterByName,
            Release,
        ) = unsafe {
            (
                func(lib, b"obs_set_ui_task_handler")?,
                func(lib, b"obs_source_get_uuid")?,
                func(lib, b"obs_source_get_sync_offset")?,
                func(lib, b"obs_source_set_sync_offset")?,
                func(lib, b"obs_source_get_filter_by_name")?,
                func(lib, b"obs_source_remove")?,
            )
        };
        // SAFETY: signatures from obs.h.
        let get_id: GetString = unsafe { func(lib, b"obs_source_get_id")? };
        let frame_interval: unsafe extern "C" fn() -> u64 =
            unsafe { func(lib, b"obs_get_frame_interval_ns")? };
        let cstr = |p: &Path| CString::new(p.to_string_lossy().as_bytes()).expect("no NUL");
        let (binary_c, data_c) = (cstr(&binary), cstr(&bundle.join("Resources")));
        let mut module = std::ptr::null_mut();
        // SAFETY: OBS's own plugin, loaded as OBS loads it.
        let opened = unsafe { open_module(&mut module, binary_c.as_ptr(), data_c.as_ptr()) };
        if opened != 0 || !unsafe { init_module(module) } {
            return Err(format!("could not load {} ({opened})", binary.display()));
        }
        // No frontend here: run UI tasks where they are queued.
        unsafe extern "C" fn inline(task: Task, param: *mut c_void, _wait: bool) {
            // SAFETY: libobs hands over a task and its parameter.
            unsafe { task(param) };
        }
        // SAFETY: as above.
        unsafe { set_ui_handler(inline) };

        let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
        // Let asynchronous teardowns from the preceding smoke step settle so
        // they do not starve the initial handshake clock ping on small CI VMs.
        std::thread::sleep(Duration::from_millis(250));
        let sender = Sender::start(
            SenderConfig {
                id: "smoke-lineup".into(),
                name: "smoke lineup".into(),
                port: 0,
                bind: None,
                pairing: None,
                codec: Codec::Jpeg,
                quality: 90,
                adaptive_quality: false,
                has_video: true,
                audio_tracks: 1,
                tile_tolerance: Default::default(),
            },
            &discovery,
            |_| {},
        )
        .map_err(|e| format!("lineup sender: {e}"))?;
        let address = CString::new(format!("127.0.0.1:{}", sender.port())).expect("no NUL");
        const USER_OFFSET: i64 = 40_000_000;
        let filter_name = c"Teleport RS Delay";
        // SAFETY: libobs is running; every pointer passed is one libobs just
        // returned and has not released.
        let (mic, camera, picture) = unsafe {
            let mic = (api.create_private)(
                c"obs-teleport-rs-audio-source".as_ptr(),
                c"smoke microphone".as_ptr(),
                std::ptr::null_mut(),
            );
            let camera = (api.create_private)(
                c"obs-teleport-rs-source".as_ptr(),
                c"smoke camera".as_ptr(),
                std::ptr::null_mut(),
            );
            set_offset(mic, USER_OFFSET);
            let settings = (api.data_create)();
            (api.data_set_string)(settings, c"manual-address".as_ptr(), address.as_ptr());
            (api.data_set_string)(settings, c"sync-mic".as_ptr(), get_uuid(mic));
            (api.data_set_string)(settings, c"sync-camera".as_ptr(), get_uuid(camera));
            let picture = (api.create_private)(
                c"obs-teleport-rs-source".as_ptr(),
                c"smoke lineup receiver".as_ptr(),
                settings,
            );
            (api.data_release)(settings);
            (mic, camera, picture)
        };

        let (w, h) = (640usize, 360usize);
        let (luma, uv) = (vec![120u8; w * h], vec![128u8; w * h / 4]);
        let planes = [
            Plane {
                data: &luma,
                linesize: w,
            },
            Plane {
                data: &uv,
                linesize: w / 2,
            },
            Plane {
                data: &uv,
                linesize: w / 2,
            },
        ];
        let frame =
            FrameRef::new(PixelFormat::I420, w as u32, h as u32, &planes).expect("valid frame");
        let color = ColorInfo {
            matrix: [
                1.164_384, 0.0, 1.792_741, -0.972_945, 1.164_384, -0.213_249, -0.532_909,
                0.301_483, 1.164_384, 2.112_402, 0.0, -1.133_402, 0.0, 0.0, 0.0, 1.0,
            ],
            range_min: [16.0 / 255.0; 3],
            range_max: [235.0 / 255.0, 240.0 / 255.0, 240.0 / 255.0],
            full_range: false,
        };
        // SAFETY (all reads below): the sources live until released at the
        // end; a filter reference is released right after use.
        let camera_delay = |name: &CStr| unsafe {
            let filter = filter_by_name(camera, name.as_ptr());
            if filter.is_null() {
                return None;
            }
            let settings = (api.source_settings)(filter);
            let ms = (api.data_get_int)(settings, c"delay_ms".as_ptr());
            let kind = CStr::from_ptr(get_id(filter)).to_owned();
            (api.data_release)(settings);
            (api.source_release)(filter);
            Some((kind, ms))
        };
        let added = || unsafe { get_offset(mic) } - USER_OFFSET;
        let start = Instant::now();
        let interval = Duration::from_nanos(16_666_667);
        let mut i = 0u32;
        while start.elapsed() < Duration::from_secs(8)
            && (added() == 0 || camera_delay(filter_name).is_none())
        {
            std::thread::sleep((start + interval * i).saturating_duration_since(Instant::now()));
            sender.push_video(&frame, engine::clock::now(), &color);
            i += 1;
        }
        let picked = added();
        let filter = camera_delay(filter_name);
        let camera_result = if camera_chaos {
            // SAFETY: both sources live through the synchronous probe.
            unsafe {
                chaos::camera(lib, camera, || {
                    sender.push_video(&frame, engine::clock::now(), &color)
                })
            }
        } else {
            Ok(String::new())
        };
        // The user nudges the microphone, then deletes the picture source.
        // SAFETY: as above.
        unsafe {
            set_offset(mic, get_offset(mic) + 10_000_000);
            remove(picture);
        }
        let after = unsafe { get_offset(mic) };
        let filter_after = camera_delay(filter_name);
        drop(sender);
        // A 1.4 scene opens before a sender connects. The user had added
        // 15 ms to our 45 ms filter and turned it off. Migrate it, rename
        // it, save and reopen. A second edit crosses a frame boundary
        // before switching to the camera as the mic. A same-name
        // filter added by the user must survive the swap and removal.
        // SAFETY: the functions match obs.h. The camera, mic and each
        // returned reference stay live until the corresponding release.
        let migration = unsafe {
            let save: Release = func(lib, b"obs_source_save")?;
            let rename: unsafe extern "C" fn(*mut c_void, *const c_char) =
                func(lib, b"obs_source_set_name")?;
            let enabled: unsafe extern "C" fn(*mut c_void) -> bool =
                func(lib, b"obs_source_enabled")?;
            let count: unsafe extern "C" fn(*mut c_void) -> usize =
                func(lib, b"obs_source_filter_count")?;
            let add = |kind: &CStr, ms| {
                let settings = (api.data_create)();
                (api.data_set_int)(settings, c"delay_ms".as_ptr(), ms);
                let filter = (api.create_private)(kind.as_ptr(), filter_name.as_ptr(), settings);
                (api.data_release)(settings);
                (api.filter_add)(camera, filter);
                filter
            };
            let load = |settings| {
                (api.create_private)(
                    c"obs-teleport-rs-source".as_ptr(),
                    c"saved lineup".as_ptr(),
                    settings,
                )
            };
            let reopen = |source, microphone| {
                save(source);
                let settings = (api.source_settings)(source);
                (api.source_release)(source);
                (api.data_set_string)(settings, c"sync-mic".as_ptr(), get_uuid(microphone));
                let next = load(settings);
                (api.data_release)(settings);
                next
            };

            let legacy = add(c"async_delay_filter", 60);
            (api.set_enabled)(legacy, false);
            let settings = (api.data_create)();
            (api.data_set_string)(settings, c"sync-mic".as_ptr(), get_uuid(mic));
            (api.data_set_string)(settings, c"sync-camera".as_ptr(), get_uuid(camera));
            (api.data_set_string)(settings, c"sync-camera-added-to".as_ptr(), get_uuid(camera));
            (api.data_set_int)(settings, c"sync-camera-added-ms".as_ptr(), 45);
            let saved = load(settings);
            (api.data_release)(settings);
            let migrated = filter_by_name(camera, filter_name.as_ptr());
            let migrated_ok = !migrated.is_null()
                && !enabled(migrated)
                && (api.filter_parent)(legacy).is_null()
                && count(camera) == 1
                && camera_delay(filter_name) == Some((c"gpu_delay".to_owned(), 84));
            (api.source_release)(legacy);
            let renamed = c"Face timing";
            if !migrated.is_null() {
                rename(migrated, renamed.as_ptr());
                (api.source_release)(migrated);
            }
            let personal = add(c"gpu_delay", 125);
            let adjust = |ms| {
                let filter = filter_by_name(camera, renamed.as_ptr());
                if !filter.is_null() {
                    let settings = (api.data_create)();
                    (api.data_set_int)(settings, c"delay_ms".as_ptr(), ms);
                    (api.source_update)(filter, settings);
                    (api.data_release)(settings);
                    (api.source_release)(filter);
                }
            };
            let saved = reopen(saved, mic);
            let stable =
                count(camera) == 2 && camera_delay(renamed) == Some((c"gpu_delay".to_owned(), 84));
            adjust(83); // Three frames at 60 fps.
            let saved = reopen(saved, mic);
            let adjusted = camera_delay(renamed) == Some((c"gpu_delay".to_owned(), 83));
            let saved = reopen(saved, camera);
            let camera_audio_ok = get_offset(camera) == 0
                && count(camera) == 2
                && camera_delay(renamed) == Some((c"async_delay_filter".to_owned(), 50));
            // A long user adjustment must stay representable with a separate mic.
            adjust(700);
            let saved = reopen(saved, mic);
            let long_ok = camera_delay(renamed) == Some((c"async_delay_filter".to_owned(), 700));
            remove(saved);
            (api.source_release)(saved);
            let cleanup = count(camera) == 1
                && (api.filter_parent)(personal) == camera
                && camera_delay(filter_name) == Some((c"gpu_delay".to_owned(), 125));
            (api.source_release)(personal);
            [
                migrated_ok,
                stable,
                adjusted,
                camera_audio_ok,
                long_ok,
                cleanup,
            ]
        };
        // SAFETY: as above; nothing uses them after.
        unsafe {
            (api.source_release)(picture);
            (api.source_release)(camera);
            (api.source_release)(mic);
        }
        let ms = |ns: i64| ns as f64 / 1e6;
        if picked <= 0 || picked % 1_000_000 != 0 {
            return Err(format!(
                "{NAME}: the microphone's offset gained {} ms, not a delay",
                ms(picked)
            ));
        }
        // OBS's Render Delay shows the oldest texture after writing the new
        // one. At 60 fps a 45 ms target needs four textures (three ticks).
        let tick = unsafe { frame_interval() } as i64;
        let Some((kind, setting)) = filter else {
            return Err(format!("{NAME}: no filter on the camera"));
        };
        let actual = (setting * 1_000_000 / tick - 1).max(0) * tick;
        if kind.as_c_str() != c"gpu_delay" || (actual - picked).abs() * 2 > tick {
            return Err(format!(
                "{NAME}: expected Render Delay within half a frame of {} ms, got {kind:?} set to {setting} ms",
                ms(picked)
            ));
        }
        if after != USER_OFFSET + 10_000_000 || filter_after.is_some() {
            return Err(format!(
                "{NAME}: after deleting the source the microphone's offset is {} ms (expected {}) and the camera filter is {}",
                ms(after),
                ms(USER_OFFSET + 10_000_000),
                if filter_after.is_some() {
                    "still there"
                } else {
                    "gone"
                }
            ));
        }
        let camera_report = camera_result?;
        if migration != [true; 6] {
            return Err(format!(
                "{NAME}: legacy migration, reload, slider edit, camera audio, long delay, cleanup: {migration:?}"
            ));
        }
        Ok(format!(
            "{NAME}: {} ms added to a 40 ms Sync Offset, Render Delay {:.1} ms (setting {setting} ms), legacy migration, reload, slider edit, camera audio, long delay and cleanup passed{camera_report}",
            ms(picked),
            ms(actual)
        ))
    }

    let options = chaos::Options::parse(&env::args().skip(1).collect::<Vec<_>>())?;
    // SAFETY: the calls follow libobs's required order; strings are valid.
    unsafe {
        if !startup(c"en-US".as_ptr(), config_c.as_ptr(), std::ptr::null_mut()) {
            return Err("obs_startup failed".into());
        }
        // OBS's mixer format; audio filters see OBS's audio info.
        let audio = AudioInfo {
            samples_per_sec: tone::RATE,
            speakers: SPEAKERS_STEREO,
        };
        if !reset_audio(&audio) {
            shutdown();
            return Err("obs_reset_audio failed".into());
        }
        let mut module = std::ptr::null_mut();
        let opened = open_module(&mut module, binary_c.as_ptr(), data_c.as_ptr());
        let result = if opened != 0 {
            Err(format!(
                "obs_open_module returned {opened} for {}",
                binary.display()
            ))
        } else if !init_module(module) {
            Err("obs_init_module failed (obs_module_load returned false)".into())
        } else if options.enabled() {
            (|| -> Result<String, String> {
                let mut lines = vec![];
                #[cfg(target_os = "macos")]
                if options.any_source {
                    shrink_canvas(libobs, reset_video)?;
                    return any_source::exercise(&api, &lib);
                }
                #[cfg(target_os = "macos")]
                if options.camera || options.multitrack {
                    lines.push(h264_through_videotoolbox(
                        &api,
                        libobs,
                        reset_video,
                        open_module,
                        init_module,
                    )?);
                    if options.camera {
                        shrink_canvas(libobs, reset_video)?;
                        lines.push(lineup(&api, &lib, libobs, open_module, init_module, true)?);
                    }
                }
                lines.extend(chaos::exercise(&api, &lib, options)?);
                Ok(lines.join("\n"))
            })()
        } else {
            let sources = SOURCE_TYPES
                .iter()
                .map(|(id, expected)| check_name("source", source_name(id.as_ptr()), id, expected));
            let outputs = OUTPUT_TYPES
                .iter()
                .map(|(id, expected)| check_name("output", output_name(id.as_ptr()), id, expected));
            let filter_lists = FILTER_LISTS
                .iter()
                .map(|row| check_filter_list(type_flags(row.2.as_ptr()), row));
            let manifest = std::iter::once_with(|| {
                check_manifest(module_name(module), module_version(module))
            });
            let steps = manifest
                .chain(sources)
                .chain(outputs)
                .chain(filter_lists)
                .chain(
                    LIFECYCLE
                        .iter()
                        .map(|(id, hidden)| lifecycle(&api, id, hidden)),
                )
                .chain(std::iter::once_with(|| tools::dialogs(&api, &lib)))
                .chain(std::iter::once_with(|| any_source_on_scene(&api)))
                .chain(std::iter::once_with(|| connect(&api)))
                .chain(std::iter::once_with(|| {
                    audio_round_trip(&api, c"obs-teleport-rs-source", 1)
                }))
                .chain(std::iter::once_with(|| {
                    audio_round_trip(&api, c"obs-teleport-rs-audio-source", 2)
                }))
                .chain(std::iter::once_with(|| filter_follows_edits(&api)))
                .chain(std::iter::once_with(|| {
                    #[cfg(target_os = "macos")]
                    {
                        h264_through_videotoolbox(
                            &api,
                            libobs,
                            reset_video,
                            open_module,
                            init_module,
                        )
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = reset_video;
                        Ok(String::from("  H.264 through OBS's encoder: macOS only"))
                    }
                }))
                // After the step that sets up OBS's video.
                .chain(std::iter::once_with(|| {
                    #[cfg(target_os = "macos")]
                    {
                        tools::tracks(&api, &lib)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        Ok(String::from("  audio tracks the program sends: macOS only"))
                    }
                }))
                .chain(std::iter::once_with(|| {
                    #[cfg(target_os = "macos")]
                    {
                        tools::receive(&api, &lib, &frontend)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = &frontend;
                        Ok(String::from("  adding a stream to a scene: macOS only"))
                    }
                }))
                .chain(std::iter::once_with(|| {
                    #[cfg(target_os = "macos")]
                    {
                        obs_latency(&api, &lib)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        Ok(String::from("  OBS around Teleport RS: macOS only"))
                    }
                }));
            // `--drift` measures one thing for minutes, so the steps after
            // it would only wait for it.
            let rest: Box<dyn Iterator<Item = Result<String, String>> + '_> = if drift {
                Box::new(std::iter::once_with(|| {
                    #[cfg(target_os = "macos")]
                    {
                        audio_drift(&api, &lib)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        Ok(String::from(
                            "  sound against picture, sender clock off: macOS only",
                        ))
                    }
                }))
            } else {
                Box::new(
                    std::iter::empty()
                        .chain(std::iter::once_with(|| {
                            #[cfg(target_os = "macos")]
                            {
                                failover(&api, &lib)
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                Ok(String::from("  failover in OBS: macOS only"))
                            }
                        }))
                        .chain(std::iter::once_with(|| {
                            #[cfg(target_os = "macos")]
                            {
                                lineup(&api, &lib, libobs, open_module, init_module, false)
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                Ok(String::from(
                                    "  microphone and camera delayed to match: macOS only",
                                ))
                            }
                        }))
                        // Needs OBS's video set up, as the steps above do on macOS:
                        // the program route reads it.
                        .chain(std::iter::once_with(|| {
                            #[cfg(target_os = "macos")]
                            {
                                program_audio_only(&api)
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                Ok(String::from(
                                    "  program audio to an audio-only receiver: macOS only",
                                ))
                            }
                        }))
                        .chain(std::iter::once_with(|| {
                            #[cfg(target_os = "macos")]
                            {
                                program_fast_capture(&api, &lib, 150)
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                Ok(String::from("  faster frame capture: macOS only"))
                            }
                        }))
                        .chain(std::iter::once_with(|| {
                            #[cfg(target_os = "macos")]
                            {
                                fast_capture_matches(&api, &lib)
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                Ok(String::from(
                                    "  faster frame capture matches OBS's NV12: macOS only",
                                ))
                            }
                        }))
                        .chain(std::iter::once_with(|| {
                            #[cfg(target_os = "macos")]
                            {
                                echo_warning(&api)
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                Ok(String::from("  echo: macOS only"))
                            }
                        }))
                        .chain(std::iter::once_with(|| {
                            #[cfg(target_os = "macos")]
                            {
                                shrink_canvas(libobs, reset_video)?;
                                any_source::exercise(&api, &lib)
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                Ok(String::from(
                                    "  Teleport RS (Any Source) on a scene: macOS only",
                                ))
                            }
                        }))
                        .chain(std::iter::once_with(|| {
                            #[cfg(target_os = "macos")]
                            {
                                shrink_canvas(libobs, reset_video)?;
                                split::exercise(&api, &lib)
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                Ok(String::from("  split into separate faders: macOS only"))
                            }
                        })),
                )
            };
            let steps = steps.chain(rest);
            // Up to the first failure, which follows what passed before
            // it: on a slow machine the measurements around it say why.
            let mut passed = Vec::new();
            let mut failure = None;
            for step in steps {
                match step {
                    Ok(line) => passed.push(line),
                    Err(e) => {
                        failure = Some(e);
                        break;
                    }
                }
            }
            match failure {
                None => Ok(passed.join("\n")),
                Some(e) if passed.is_empty() => Err(e),
                Some(e) => Err(format!("passed:\n{}\nthen failed: {e}", passed.join("\n"))),
            }
        };
        shutdown();
        result
    }
}

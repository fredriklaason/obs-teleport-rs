//! Repository tasks: `cargo xtask <command>`.
//!
//! - `bundle [--release]`: build the plugin and lay it out the way OBS loads it.
//! - `smoke [--release] [--bundle <path>] [--libobs <path>]`: load the
//!   bundled plugin (or the bundle or plugin folder at `--bundle`) into a
//!   headless libobs from an installed OBS, check it registers every type,
//!   and stream video and audio through it (see `tone.rs`).
//! - `package [--target <triple>]`: build a release package for users in
//!   `dist/` (see `package.rs`).
//!
//! Builds go to `CARGO_TARGET_DIR` when it is set, else `<workspace>/target`.

use std::env;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

mod package;
mod tone;

const PLUGIN: &str = "obs-teleport-rs";

/// Source and filter types the plugin must register: (id, display name).
const SOURCE_TYPES: &[(&CStr, &str)] = &[
    (c"obs-teleport-rs-source", "Teleport RS"),
    (c"obs-teleport-rs-filter", "Teleport RS"),
    (c"obs-teleport-rs-video-filter", "Teleport RS (Video)"),
    (c"obs-teleport-rs-audio-filter", "Teleport RS (Audio)"),
    (c"obs-teleport-rs-view-filter", "Teleport RS (Any Source)"),
    (c"obs-teleport-rs-settings", "Teleport RS"),
];

/// Output types the plugin must register: (id, display name).
const OUTPUT_TYPES: &[(&CStr, &str)] = &[
    (c"obs-teleport-rs-output", "Teleport RS"),
    (c"obs-teleport-rs-encoded-output", "Teleport RS (encoded)"),
];

/// Instances created once each to exercise create → properties → destroy:
/// (type id, a property a modified callback hides at default settings).
const LIFECYCLE: &[(&CStr, &CStr)] = &[
    (c"obs-teleport-rs-settings", c"quality-warning"),
    // JPEG is the default codec, so the encoder choice is hidden.
    (c"obs-teleport-rs-settings", c"encoder"),
    (c"obs-teleport-rs-source", c"manual-address"),
    (c"obs-teleport-rs-filter", c"port"),
    (c"obs-teleport-rs-video-filter", c"port"),
    (c"obs-teleport-rs-audio-filter", c"port"),
    (c"obs-teleport-rs-view-filter", c"port"),
];

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let release = args.iter().any(|a| a == "--release");
    let result = match args.first().map(String::as_str) {
        Some("bundle") => bundle(release).map(|path| println!("{}", path.display())),
        Some("smoke") => match flag_value(&args, "--bundle") {
            // An installed or packaged bundle, as users get it.
            Some(bundle) => smoke(&bundle, flag_value(&args, "--libobs")),
            None => bundle(release).and_then(|bundle| smoke(&bundle, flag_value(&args, "--libobs"))),
        },
        Some("package") => {
            let target = flag_value(&args, "--target").map(|t| t.display().to_string());
            package::package(target.as_deref()).map(|path| println!("{}", path.display()))
        }
        Some(SMOKE_CHILD) => match (args.get(1), args.get(2)) {
            (Some(binary), Some(libobs)) => smoke_in_process(Path::new(binary), Path::new(libobs)),
            _ => Err("internal: smoke child needs <plugin binary> <libobs>".into()),
        },
        _ => Err(
            "usage: cargo xtask bundle [--release] | smoke [--release] [--bundle <path>] [--libobs <path>] | package [--target <triple>]"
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
    lay_out(&profile_dir, &profile_dir.join(library_file(None)))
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
fn lay_out(dir: &Path, library: &Path) -> Result<PathBuf, String> {
    if cfg!(target_os = "macos") {
        let bundle = dir.join(format!("{PLUGIN}.plugin"));
        let macos = bundle.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).map_err(|e| e.to_string())?;
        copy(library, &macos.join(PLUGIN))?;
        std::fs::write(bundle.join("Contents/Info.plist"), info_plist())
            .map_err(|e| e.to_string())?;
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
        let folder = dir.join(PLUGIN);
        let bin = folder.join("bin/64bit");
        std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
        copy(library, &bin.join(format!("{PLUGIN}.{extension}")))?;
        Ok(folder)
    }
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
	<string>com.obs-teleport-rs.plugin</string>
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
fn smoke(bundle: &Path, libobs: Option<PathBuf>) -> Result<(), String> {
    let libobs = libobs
        .or_else(default_libobs)
        .ok_or("no libobs found; pass --libobs <path>")?;
    let binary = if cfg!(target_os = "macos") {
        bundle.join("Contents/MacOS").join(PLUGIN)
    } else if cfg!(target_os = "windows") {
        bundle.join(format!("bin/64bit/{PLUGIN}.dll"))
    } else {
        bundle.join(format!("bin/64bit/{PLUGIN}.so"))
    };

    let mut child = Command::new(env::current_exe().map_err(|e| e.to_string())?);
    child.arg(SMOKE_CHILD).arg(&binary).arg(&libobs);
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
    let status = child
        .status()
        .map_err(|e| format!("running smoke child: {e}"))?;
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
fn smoke_in_process(binary: &Path, libobs: &Path) -> Result<(), String> {
    let config = env::temp_dir().join(format!("{PLUGIN}-smoke-{}", std::process::id()));
    std::fs::create_dir_all(&config).map_err(|e| e.to_string())?;
    // SAFETY: see `run_smoke`.
    let outcome = unsafe { run_smoke(binary, libobs, &config) };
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

/// # Safety
/// `libobs` must be an OBS 32 libobs: its symbols are called with the
/// signatures from the vendored headers, in the order libobs requires
/// (startup → modules → shutdown).
unsafe fn run_smoke(binary: &Path, libobs: &Path, config: &Path) -> Result<String, String> {
    type Startup = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void) -> bool;
    type OpenModule = unsafe extern "C" fn(*mut *mut c_void, *const c_char, *const c_char) -> c_int;
    type InitModule = unsafe extern "C" fn(*mut c_void) -> bool;
    type DisplayName = unsafe extern "C" fn(*const c_char) -> *const c_char;
    type CreatePrivate =
        unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void) -> *mut c_void;
    type Unary = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type Release = unsafe extern "C" fn(*mut c_void);
    type PropertiesGet = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
    type PropertyVisible = unsafe extern "C" fn(*mut c_void) -> bool;
    type DataGetInt = unsafe extern "C" fn(*mut c_void, *const c_char) -> i64;
    type DataCreate = unsafe extern "C" fn() -> *mut c_void;
    type DataSetInt = unsafe extern "C" fn(*mut c_void, *const c_char, i64);
    type DataSetString = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char);
    type PropertyDescription = unsafe extern "C" fn(*mut c_void) -> *const c_char;
    type DataGetString = unsafe extern "C" fn(*mut c_void, *const c_char) -> *const c_char;
    type Shutdown = unsafe extern "C" fn();
    type ResetAudio = unsafe extern "C" fn(*const AudioInfo) -> bool;
    type FilterAdd = unsafe extern "C" fn(*mut c_void, *mut c_void);

    /// `struct obs_audio_info`.
    #[repr(C)]
    struct AudioInfo {
        samples_per_sec: u32,
        speakers: c_int,
    }
    /// `SPEAKERS_STEREO` in `enum speaker_layout`.
    const SPEAKERS_STEREO: c_int = 2;

    let cstr = |p: &Path| CString::new(p.to_string_lossy().as_bytes()).expect("path without NUL");
    let (config_c, binary_c) = (cstr(config), cstr(binary));

    // SAFETY: libobs is an OBS 32 libobs (function contract).
    let lib = unsafe { open_global(libobs) }?;
    // The plugin binds `obs_frontend_*` when it loads (macOS uses
    // `-undefined dynamic_lookup`), so the frontend library must already be
    // global, as it is inside the OBS app. It stays loaded past shutdown,
    // where the plugin removes its frontend callback.
    let frontend_path = frontend_library(libobs).ok_or("no obs-frontend-api next to libobs")?;
    // SAFETY: the frontend library of the same OBS install.
    let _frontend = unsafe { open_global(&frontend_path) }?;

    /// # Safety
    /// `F` must be the symbol's signature in the OBS 32 headers.
    unsafe fn func<F: Copy>(lib: &libloading::Library, name: &[u8]) -> Result<F, String> {
        // SAFETY: per the function contract.
        unsafe { lib.get::<F>(name) }
            .map(|s| *s)
            .map_err(|e| format!("libobs symbol {}: {e}", String::from_utf8_lossy(name)))
    }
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
    let (source_name, output_name): (DisplayName, DisplayName) = unsafe {
        (
            func(&lib, b"obs_source_get_display_name")?,
            func(&lib, b"obs_output_get_display_name")?,
        )
    };
    // SAFETY: as above.
    let api = unsafe {
        Api {
            create_private: func(&lib, b"obs_source_create_private")?,
            source_properties: func(&lib, b"obs_source_properties")?,
            properties_get: func(&lib, b"obs_properties_get")?,
            property_visible: func(&lib, b"obs_property_visible")?,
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
        }
    };

    struct Api {
        create_private: CreatePrivate,
        source_properties: Unary,
        properties_get: PropertiesGet,
        property_visible: PropertyVisible,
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
    }

    /// Checks one registered type's display name.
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
                } else if id != c"obs-teleport-rs-source" && quality != 90 {
                    Err(format!("{id:?}: default quality is {quality}, expected 90"))
                } else {
                    Ok(format!(
                        "  {id:?}: created, defaults applied, callback hid {hidden:?}, released"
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
                if text.starts_with("Receiving") || std::time::Instant::now() > deadline {
                    break text;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            };

            // libobs destroys released sources on its own thread; the engine's
            // Drop joins every thread there, and shutdown waits for it.
            (api.source_release)(receiver);
            (api.source_release)(sender);

            if status.starts_with("Receiving") {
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

    /// Streams [`tone::PACKETS`] audio packets from an engine sender to a
    /// Teleport RS source, through OBS to a Teleport RS (Audio) filter on
    /// it, and to an engine receiver, and checks every sample came back.
    ///
    /// # Safety
    /// libobs is started with audio and the plugin loaded.
    unsafe fn audio_round_trip(api: &Api) -> Result<String, String> {
        use engine::proto::Codec;
        use engine::{Receiver, ReceiverConfig, Sender, SenderConfig, Target};
        use std::sync::Arc;
        use std::time::Duration;

        let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
        let sender = Sender::start(
            SenderConfig {
                id: "smoke-tone".into(),
                name: "smoke tone".into(),
                port: 0,
                bind: None,
                pairing: None,
                codec: Codec::Jpeg,
                quality: 90,
                has_video: false,
                audio_tracks: 1,
            },
            &discovery,
            |_| {},
        )
        .map_err(|e| format!("tone sender: {e}"))?;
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
            let source = (api.create_private)(
                c"obs-teleport-rs-source".as_ptr(),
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
                audio_track: 0,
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
            // The source maps timestamps only after its first clock ping
            // answer, a moment after it counts as connected.
            std::thread::sleep(Duration::from_millis(300));
            tone::send(&sender);
            std::thread::sleep(Duration::from_millis(500));
            drop(receiver);
            listener.verdict()
        });

        // SAFETY: both were created above and not released; the source
        // holds its own reference to the filter.
        unsafe {
            (api.source_release)(filter);
            (api.source_release)(source);
        }
        result.map(|line| format!("  audio through OBS and back: {line}"))
    }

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
        let opened = open_module(&mut module, binary_c.as_ptr(), config_c.as_ptr());
        let result = if opened != 0 {
            Err(format!(
                "obs_open_module returned {opened} for {}",
                binary.display()
            ))
        } else if !init_module(module) {
            Err("obs_init_module failed (obs_module_load returned false)".into())
        } else {
            let sources = SOURCE_TYPES
                .iter()
                .map(|(id, expected)| check_name("source", source_name(id.as_ptr()), id, expected));
            let outputs = OUTPUT_TYPES
                .iter()
                .map(|(id, expected)| check_name("output", output_name(id.as_ptr()), id, expected));
            sources
                .chain(outputs)
                .chain(
                    LIFECYCLE
                        .iter()
                        .map(|(id, hidden)| lifecycle(&api, id, hidden)),
                )
                .chain(std::iter::once_with(|| connect(&api)))
                .chain(std::iter::once_with(|| audio_round_trip(&api)))
                .collect::<Result<Vec<_>, _>>()
                .map(|lines| lines.join("\n"))
        };
        shutdown();
        result
    }
}

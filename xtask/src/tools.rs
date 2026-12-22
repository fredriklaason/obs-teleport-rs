//! Smoke steps for Tools → Teleport RS and the filters' settings: which
//! controls show when, which audio tracks saved settings send, and adding a
//! stream from another PC to a scene.

use std::ffi::{CStr, c_char, c_void};

use libloading::Library;

use super::{Api, func};

type Next = unsafe extern "C" fn(*mut *mut c_void) -> bool;
type Text = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type Group = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

const SETTINGS: &CStr = c"obs-teleport-rs-settings";

/// # Safety
/// `raw` is NULL or a NUL-terminated string.
unsafe fn text(raw: *const c_char) -> String {
    if raw.is_null() {
        return String::new();
    }
    // SAFETY: per the function contract.
    unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned()
}

/// A source with its properties open, edited through its own settings as
/// OBS's dialog does. Both are released on drop.
struct Dialog<'a> {
    api: &'a Api,
    source: *mut c_void,
    settings: *mut c_void,
    props: *mut c_void,
}

impl Drop for Dialog<'_> {
    fn drop(&mut self) {
        // SAFETY: created in `open` and released only here.
        unsafe {
            (self.api.properties_destroy)(self.props);
            (self.api.data_release)(self.settings);
            (self.api.source_release)(self.source);
        }
    }
}

impl<'a> Dialog<'a> {
    /// `saved` is what the settings hold already.
    ///
    /// # Safety
    /// libobs is started and the plugin loaded, for as long as this lives.
    unsafe fn open(
        api: &'a Api,
        id: &CStr,
        saved: impl FnOnce(*mut c_void),
    ) -> Result<Self, String> {
        // SAFETY: per the function contract; every pointer is one libobs
        // just returned.
        unsafe {
            let settings = (api.data_create)();
            saved(settings);
            let source = (api.create_private)(id.as_ptr(), c"smoke dialog".as_ptr(), settings);
            (api.data_release)(settings);
            if source.is_null() {
                return Err(format!("could not create a {id:?} source"));
            }
            Ok(Dialog {
                api,
                source,
                settings: (api.source_settings)(source),
                props: (api.source_properties)(source),
            })
        }
    }

    fn get(&self, key: &CStr) -> *mut c_void {
        // SAFETY: the properties live as long as `self`.
        unsafe { (self.api.properties_get)(self.props, key.as_ptr()) }
    }

    fn tick(&self, key: &CStr, on: bool) {
        // SAFETY: settings and properties live as long as `self`.
        unsafe {
            (self.api.data_set_bool)(self.settings, key.as_ptr(), on);
            (self.api.property_modified)(self.get(key), self.settings);
        }
    }

    fn enter(&self, key: &CStr, value: &CStr) {
        // SAFETY: as in `tick`.
        unsafe {
            (self.api.data_set_string)(self.settings, key.as_ptr(), value.as_ptr());
            (self.api.property_modified)(self.get(key), self.settings);
        }
    }

    fn saved(&self, key: &CStr) -> String {
        // SAFETY: as in `tick`; libobs returns a string or NULL.
        unsafe { text((self.api.data_get_string)(self.settings, key.as_ptr())) }
    }

    #[cfg(target_os = "macos")]
    fn ticked(&self, key: &CStr) -> bool {
        // SAFETY: as in `tick`.
        unsafe { (self.api.data_get_bool)(self.settings, key.as_ptr()) }
    }

    fn click(&self, key: &CStr) {
        // SAFETY: as in `tick`; the source is what the dialog passes.
        unsafe { (self.api.button_clicked)(self.get(key), self.source) };
    }

    /// An info line's text, "" while it is hidden.
    fn line(&self, key: &CStr) -> String {
        let property = self.get(key);
        // SAFETY: as in `tick`; libobs returns a string or NULL.
        unsafe {
            if property.is_null() || !(self.api.property_visible)(property) {
                return String::new();
            }
            text((self.api.property_description)(property))
        }
    }

    /// Clicks OK.
    #[cfg(target_os = "macos")]
    fn ok(&self) {
        // SAFETY: as in `tick`.
        unsafe { (self.api.source_update)(self.source, self.settings) };
    }
}

/// Reads what a dialog shows, in order.
struct Layout {
    next: Next,
    name: Text,
    content: Group,
}

impl Layout {
    /// # Safety
    /// `lib` is an OBS 32 or newer libobs that stays loaded.
    unsafe fn new(lib: &Library) -> Result<Layout, String> {
        // SAFETY: the symbols' signatures in the OBS 32 headers.
        unsafe {
            Ok(Layout {
                next: func(lib, b"obs_property_next")?,
                name: func(lib, b"obs_property_name")?,
                content: func(lib, b"obs_property_group_content")?,
            })
        }
    }

    /// The names of the properties the user sees: visible, and in a visible
    /// group. The groups themselves are left out.
    fn shown(&self, dialog: &Dialog<'_>) -> Vec<String> {
        let mut names = Vec::new();
        self.collect(dialog.api, dialog.props, &mut names);
        names
    }

    fn collect(&self, api: &Api, props: *mut c_void, names: &mut Vec<String>) {
        // SAFETY: `props` is alive, and so is each property it returns.
        unsafe {
            let mut property = (api.properties_first)(props);
            while !property.is_null() {
                if (api.property_visible)(property) {
                    let content = (self.content)(property);
                    if content.is_null() {
                        names.push(text((self.name)(property)));
                    } else {
                        self.collect(api, content, names);
                    }
                }
                if !(self.next)(&mut property) {
                    break;
                }
            }
        }
    }

    fn check(&self, dialog: &Dialog<'_>, when: &str, expected: &[&[&str]]) -> Result<(), String> {
        let (shown, expected) = (self.shown(dialog), expected.concat());
        if shown == expected {
            Ok(())
        } else {
            Err(format!(
                "settings, {when}: shows {shown:?}, expected {expected:?}"
            ))
        }
    }
}

const TOP: &[&str] = &["plugin-version", "enabled"];
const RECEIVE: &[&str] = &["receive-stream", "receive-refresh", "receive-add"];
const HELP: &[&str] = &["help"];
const STATUS: &[&str] = &["receivers", "refresh", "advanced"];
const NETWORK: &[&str] = &["security", "port", "interface"];

/// What the Tools dialog and the filters show for each choice, whatever
/// order the choices are made in, and what older settings turn into.
///
/// # Safety
/// libobs is started and the plugin loaded; `lib` is that libobs.
pub(super) unsafe fn dialogs(api: &Api, lib: &Library) -> Result<String, String> {
    // SAFETY: per the function contract.
    let layout = unsafe { Layout::new(lib) }?;
    // SAFETY: as above.
    let tools = unsafe { Dialog::open(api, SETTINGS, |_| {}) }?;

    layout.check(&tools, "not sending", &[TOP, RECEIVE, HELP])?;
    tools.click(c"receive-add");
    let nothing = tools.line(c"receive-result");
    if !nothing.contains("No stream selected.") {
        return Err(format!("adding no stream says {nothing:?}"));
    }
    // Choosing again takes the message away.
    tools.enter(c"receive-stream", c"");

    tools.tick(c"enabled", true);
    let jpeg = &["identifier", "codec", "quality", "separate-tracks"][..];
    layout.check(&tools, "sending", &[TOP, jpeg, STATUS, RECEIVE, HELP])?;
    let status = tools.line(c"receivers");
    if !status.contains("Not sending") || !status.contains("Click OK to start sending.") {
        return Err(format!("before OK the status says {status:?}"));
    }

    tools.tick(c"separate-tracks", true);
    let tracks = &[
        "track-1", "track-2", "track-3", "track-4", "track-5", "track-6",
    ][..];
    layout.check(
        &tools,
        "separate tracks",
        &[TOP, jpeg, tracks, STATUS, RECEIVE, HELP],
    )?;
    tools.tick(c"separate-tracks", false);

    tools.tick(c"advanced", true);
    let jpeg_advanced = &[
        "adaptive-quality",
        "skip-noise",
        "fast-capture",
        "fast-capture-after-ms",
        "fast-capture-444",
    ][..];
    layout.check(
        &tools,
        "advanced JPEG",
        &[TOP, jpeg, STATUS, NETWORK, jpeg_advanced, RECEIVE, HELP],
    )?;
    tools.enter(c"security", c"paired");
    tools.enter(c"codec", c"hevc");
    let hevc = &[
        "identifier",
        "pairing-code",
        "codec",
        "bitrate",
        "separate-tracks",
    ][..];
    let hevc_advanced = &["encoder", "adaptive-bitrate", "keyframe-interval"][..];
    layout.check(
        &tools,
        "advanced HEVC, paired",
        &[TOP, hevc, STATUS, NETWORK, hevc_advanced, RECEIVE, HELP],
    )?;
    if tools.saved(c"pairing-code").is_empty() {
        return Err("choosing Paired made no code".into());
    }

    tools.tick(c"enabled", false);
    for (key, value) in [(c"codec", c"jpeg"), (c"security", c"paired")] {
        tools.enter(key, value);
    }
    for key in [c"advanced", c"separate-tracks", c"fast-capture"] {
        tools.tick(key, true);
    }
    layout.check(
        &tools,
        "every choice made while not sending",
        &[TOP, RECEIVE, HELP],
    )?;
    drop(tools);

    // Opened with saved settings.
    // SAFETY: as above.
    let saved = unsafe {
        Dialog::open(api, SETTINGS, |s| {
            (api.data_set_bool)(s, c"enabled".as_ptr(), true);
            (api.data_set_string)(s, c"security".as_ptr(), c"paired".as_ptr());
            (api.data_set_bool)(s, c"track-2".as_ptr(), true);
        })
    }?;
    let paired = &[
        "identifier",
        "pairing-code",
        "codec",
        "quality",
        "separate-tracks",
    ][..];
    layout.check(
        &saved,
        "opened paired with track 2 saved",
        &[TOP, paired, tracks, STATUS, RECEIVE, HELP],
    )?;
    drop(saved);

    for (id, quality, advanced) in [
        (
            c"obs-teleport-rs-video-filter",
            &["quality"][..],
            &["adaptive-quality", "skip-noise"][..],
        ),
        (c"obs-teleport-rs-audio-filter", &[], &[]),
    ] {
        // SAFETY: as above.
        let filter = unsafe { Dialog::open(api, id, |_| {}) }?;
        let version = &["plugin-version", "identifier"][..];
        let status = &["receivers", "refresh"][..];
        layout.check(
            &filter,
            "a filter",
            &[version, status, quality, &["advanced"], HELP],
        )?;
        filter.tick(c"advanced", true);
        filter.enter(c"security", c"paired");
        layout.check(
            &filter,
            "a paired filter, advanced",
            &[
                version,
                &["pairing-code"],
                status,
                quality,
                &["advanced"],
                NETWORK,
                advanced,
                HELP,
            ],
        )?;
    }
    Ok(String::from(
        "  Tools and filter settings show only what applies: not sending, sending, tracks, advanced, codecs, paired",
    ))
}

/// Which tracks the program sends for settings saved before Separate audio
/// tracks existed, for new ones, and after turning it off.
///
/// # Safety
/// libobs is started with audio and video and the plugin loaded, with no
/// program sender running; `lib` is that libobs.
#[cfg(target_os = "macos")]
pub(super) unsafe fn tracks(api: &Api, lib: &Library) -> Result<String, String> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use engine::{Receiver, ReceiverConfig, Target};

    type IsSet = unsafe extern "C" fn(*mut c_void, *const c_char) -> bool;
    // SAFETY: the symbol's signature in the OBS 32 headers.
    let is_set: IsSet = unsafe { func(lib, b"obs_data_has_user_value")? };
    let discovery = Arc::new(engine::Discovery::new().map_err(|e| e.to_string())?);
    let sent = |port: u16| -> Result<u8, String> {
        let receiver = Receiver::start(
            ReceiverConfig {
                id: "smoke-tracks".into(),
                name: "smoke tracks".into(),
                target: Target::Manual(format!("127.0.0.1:{port}")),
                bind: None,
                pairing: None,
                video: false,
                audio: engine::AudioWanted::Only(0),
                hold: Duration::ZERO,
            },
            Arc::new(super::tone::Listener::default()),
            discovery.clone(),
        )
        .map_err(|e| format!("tracks receiver: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while receiver.sender_tracks() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(receiver.sender_tracks())
    };
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map_err(|e| format!("no free port: {e}"))?
        .port();

    // (what, ticks saved, separate tracks saved, sent, then on or off)
    for (what, ticks, separate, expected, on) in [
        ("new settings", &[][..], None, 0b1, false),
        ("track 1 saved", &[(c"track-1", true)], None, 0b1, false),
        ("track 2 saved", &[(c"track-2", true)], None, 0b11, true),
        (
            "track 2 alone saved",
            &[(c"track-1", false), (c"track-2", true)],
            None,
            0b10,
            true,
        ),
        (
            "track 2 ticked but separate tracks off",
            &[(c"track-1", false), (c"track-2", true)],
            Some(false),
            0b1,
            false,
        ),
    ] {
        // SAFETY: per the function contract.
        let tools = unsafe {
            Dialog::open(api, SETTINGS, |s| {
                (api.data_set_bool)(s, c"enabled".as_ptr(), true);
                (api.data_set_int)(s, c"port".as_ptr(), i64::from(port));
                for (key, on) in ticks {
                    (api.data_set_bool)(s, key.as_ptr(), *on);
                }
                if let Some(on) = separate {
                    (api.data_set_bool)(s, c"separate-tracks".as_ptr(), on);
                }
            })
        }?;
        tools.ok();
        tools.click(c"refresh");
        let status = tools.line(c"receivers");
        let sent = sent(port);
        let ticked = [c"track-1", c"track-2"].map(|key| tools.ticked(key));
        let separate = tools.ticked(c"separate-tracks");
        // Off is not saved, so tracks ticked in an older version count.
        // SAFETY: the dialog's settings.
        let choice = unsafe { is_set(tools.settings, c"separate-tracks".as_ptr()) };
        tools.tick(c"enabled", false);
        tools.ok();
        let sent = sent?;
        // An older version reads only the ticks.
        let older = u8::from(ticked[0]) | u8::from(ticked[1]) << 1;
        if (sent, older, separate, choice) != (expected, expected, on, on) {
            return Err(format!(
                "{what}: sends tracks {sent:#b}, an older version would send {older:#b}, separate tracks {separate} (saved: {choice}); expected {expected:#b} and {on}"
            ));
        }
        if !status.contains("Waiting for a receiver")
            || !status.contains("On the other PC, open Tools → Teleport RS and add this stream.")
        {
            return Err(format!("with no receiver the status says {status:?}"));
        }
    }

    // An address no PC has, as an interface that is gone leaves behind.
    // SAFETY: per the function contract.
    let tools = unsafe {
        Dialog::open(api, SETTINGS, |s| {
            (api.data_set_bool)(s, c"enabled".as_ptr(), true);
            (api.data_set_string)(s, c"interface".as_ptr(), c"192.0.2.1".as_ptr());
        })
    }?;
    tools.ok();
    tools.click(c"refresh");
    let status = tools.line(c"receivers");
    tools.tick(c"enabled", false);
    tools.ok();
    if !status.contains("Could not start sending")
        || !status.contains("The chosen Network Interface is not connected.")
        || status.contains("Next")
    {
        return Err(format!(
            "with its interface gone the status says {status:?}"
        ));
    }
    Ok(String::from(
        "  audio tracks: new settings send track 1, older ones what they sent, and older versions the same; a sender that cannot start says why",
    ))
}

/// Stands in for the OBS app, which tells plugins the scene being edited.
/// Its class has only virtual functions; every one here returns NULL but the
/// two that give the current and the preview scene.
#[cfg(target_os = "macos")]
mod app {
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicPtr, Ordering};

    use libloading::Library;

    use crate::func;

    type Function = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type GetScene = unsafe extern "C" fn() -> *mut c_void;
    type SetCallbacks = unsafe extern "C" fn(*mut c_void);

    static CURRENT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static PREVIEW: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static GET_REF: OnceLock<Function> = OnceLock::new();

    unsafe extern "C" fn nothing(_: *mut c_void) -> *mut c_void {
        std::ptr::null_mut()
    }
    fn reference(scene: &AtomicPtr<c_void>) -> *mut c_void {
        let scene = scene.load(Ordering::Acquire);
        match GET_REF.get() {
            // SAFETY: obs_source_get_ref on a scene `show` was given.
            Some(get_ref) if !scene.is_null() => unsafe { get_ref(scene) },
            _ => std::ptr::null_mut(),
        }
    }
    unsafe extern "C" fn current(_: *mut c_void) -> *mut c_void {
        reference(&CURRENT)
    }
    unsafe extern "C" fn preview(_: *mut c_void) -> *mut c_void {
        reference(&PREVIEW)
    }

    pub struct App {
        set: SetCallbacks,
        /// What the frontend library holds a pointer to, and what that
        /// points to.
        object: Box<*const Function>,
        functions: Box<[Function; 256]>,
    }

    impl App {
        /// # Safety
        /// `lib` and `frontend` are the libobs and frontend library in use.
        /// `scene` is a live scene's source; `release` is obs_source_release.
        pub unsafe fn start(
            lib: &Library,
            frontend: &Library,
            scene: *mut c_void,
            release: unsafe extern "C" fn(*mut c_void),
        ) -> Result<App, String> {
            // SAFETY: the symbols' signatures; the first is a C++ function
            // that takes the object.
            let (set, get_current, get_preview): (SetCallbacks, GetScene, GetScene) = unsafe {
                let _ = GET_REF.set(func(lib, b"obs_source_get_ref")?);
                (
                    func(
                        frontend,
                        b"_Z35obs_frontend_set_callbacks_internalP22obs_frontend_callbacks",
                    )?,
                    func(frontend, b"obs_frontend_get_current_scene")?,
                    func(frontend, b"obs_frontend_get_current_preview_scene")?,
                )
            };
            let functions = Box::new([nothing as Function; 256]);
            let mut app = App {
                set,
                object: Box::new(functions.as_ptr()),
                functions,
            };
            // SAFETY: the object outlives its use: `drop` takes it back.
            unsafe { set((&raw mut *app.object).cast()) };
            // Where the two are in the class differs between OBS versions:
            // try each place. The first two are its destructors.
            for (get, function, given) in [
                (get_current, current as Function, &CURRENT),
                (get_preview, preview as Function, &PREVIEW),
            ] {
                given.store(scene, Ordering::Release);
                let place = (2..app.functions.len()).find(|&place| {
                    let before = std::mem::replace(&mut app.functions[place], function);
                    // SAFETY: calls one of the functions above.
                    let found = unsafe { get() };
                    if found.is_null() {
                        app.functions[place] = before;
                        return false;
                    }
                    // SAFETY: `reference` returned a new reference.
                    unsafe { release(found) };
                    true
                });
                given.store(std::ptr::null_mut(), Ordering::Release);
                place.ok_or("the frontend library never asked for the scene")?;
            }
            Ok(app)
        }

        /// The scene in Program, and in Studio Mode the one in Preview.
        pub fn show(&self, program: *mut c_void, studio: Option<*mut c_void>) {
            CURRENT.store(program, Ordering::Release);
            PREVIEW.store(studio.unwrap_or(std::ptr::null_mut()), Ordering::Release);
        }
    }

    impl Drop for App {
        fn drop(&mut self) {
            self.show(std::ptr::null_mut(), None);
            // SAFETY: calls the destructor in `functions`, which does nothing.
            unsafe { (self.set)(std::ptr::null_mut()) };
        }
    }
}

/// Adds streams from another PC (engine senders of this test) to scenes as
/// the Receive a stream button does.
///
/// # Safety
/// libobs is started with audio and the plugin loaded; `lib` and `frontend`
/// are that libobs and its frontend library.
#[cfg(target_os = "macos")]
pub(super) unsafe fn receive(
    api: &Api,
    lib: &Library,
    frontend: &Library,
) -> Result<String, String> {
    use std::ffi::{CString, c_int};
    use std::time::{Duration, Instant};

    use engine::{PairingCode, Sender, SenderConfig, proto::Codec};

    type FindItem = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
    type Create =
        unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void, *mut c_void) -> *mut c_void;
    type Bounds = unsafe extern "C" fn(*mut c_void) -> c_int;
    type Count = unsafe extern "C" fn(*mut c_void) -> usize;
    type Entry = unsafe extern "C" fn(*mut c_void, usize) -> *const c_char;
    type HasVideo = unsafe extern "C" fn(*mut c_void) -> bool;
    const OBS_BOUNDS_NONE: c_int = 0;
    const OBS_BOUNDS_SCALE_INNER: c_int = 2;

    let wait = |what: &str, done: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done() {
            if Instant::now() > deadline {
                return Err(format!("{what} within 15 s"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    };

    // SAFETY: the symbols' signatures in the OBS 32 headers.
    let (scene_create, find_item, item_source, bounds_type, source_create): (
        super::SceneCreate,
        FindItem,
        super::Unary,
        Bounds,
        Create,
    ) = unsafe {
        (
            func(lib, b"obs_scene_create")?,
            func(lib, b"obs_scene_find_source")?,
            func(lib, b"obs_sceneitem_get_source")?,
            func(lib, b"obs_sceneitem_get_bounds_type")?,
            func(lib, b"obs_source_create")?,
        )
    };
    // SAFETY: as above.
    let (list_count, list_name, list_value, video_info): (Count, Entry, Entry, HasVideo) = unsafe {
        (
            func(lib, b"obs_property_list_item_count")?,
            func(lib, b"obs_property_list_item_name")?,
            func(lib, b"obs_property_list_item_string")?,
            func(lib, b"obs_get_video_info")?,
        )
    };

    let discovery = engine::Discovery::new().map_err(|e| e.to_string())?;
    let code = PairingCode::generate().map_err(|e| e.to_string())?;
    let send = |id: &str, name: &str, has_video, pairing| {
        Sender::start(
            SenderConfig {
                id: format!("{id}-{}", std::process::id()),
                name: name.into(),
                port: 0,
                bind: None,
                pairing,
                codec: Codec::Jpeg,
                quality: 90,
                adaptive_quality: false,
                has_video,
                audio_tracks: 1,
                tile_tolerance: Default::default(),
            },
            &discovery,
            |_| {},
        )
        .map_err(|e| format!("{name}: {e}"))
    };
    let gaming = send("smoke-gaming", "Smoke PC", true, None)?;
    let paired = send("smoke-paired", "Smoke R&D", false, Some(code))?;
    let id = |id: &str| CString::new(format!("{id}-{}", std::process::id())).expect("no NUL");
    let (gaming_id, paired_id) = (id("smoke-gaming"), id("smoke-paired"));

    /// Gone whatever the outcome.
    struct Scenes<'a> {
        api: &'a Api,
        /// OBS's canvas holds each scene until it is removed.
        remove: super::Release,
        others: Vec<*mut c_void>,
        scenes: Vec<*mut c_void>,
    }
    impl Drop for Scenes<'_> {
        fn drop(&mut self) {
            // SAFETY: each was created below and is released only here.
            unsafe {
                for scene in &self.scenes {
                    (self.remove)((self.api.scene_source)(*scene));
                    (self.api.scene_release)(*scene);
                }
                for source in &self.others {
                    (self.api.source_release)(*source);
                }
            }
        }
    }
    let mut made = Scenes {
        api,
        // SAFETY: the symbol's signature in the OBS 32 headers.
        remove: unsafe { func(lib, b"obs_source_remove")? },
        others: Vec::new(),
        scenes: Vec::new(),
    };
    // SAFETY (this block and those below): libobs is running, and every
    // pointer is one it returned that `made` or a dialog still holds.
    unsafe {
        for name in [c"Smoke scene", c"Smoke second", c"Smoke preview"] {
            made.scenes.push(scene_create(name.as_ptr()));
        }
        // Shows whatever answers at its address, so it must not count as
        // receiving the stream it also names.
        let settings = (api.data_create)();
        (api.data_set_string)(settings, c"stream".as_ptr(), gaming_id.as_ptr());
        (api.data_set_string)(
            settings,
            c"manual-address".as_ptr(),
            c"127.0.0.1:9".as_ptr(),
        );
        made.others.push(source_create(
            c"obs-teleport-rs-source".as_ptr(),
            c"Smoke PC".as_ptr(),
            settings,
            std::ptr::null_mut(),
        ));
        (api.data_release)(settings);
        // This OBS's own stream.
        let settings = (api.data_create)();
        (api.data_set_string)(settings, c"identifier".as_ptr(), c"Smoke own".as_ptr());
        made.others.push((api.create_private)(
            c"obs-teleport-rs-audio-filter".as_ptr(),
            c"smoke own".as_ptr(),
            settings,
        ));
        (api.data_release)(settings);
    }
    let (one, two, three) = (made.scenes[0], made.scenes[1], made.scenes[2]);
    let source_of = |scene: *mut c_void| unsafe { (api.scene_source)(scene) };
    // The item of this name in a scene: its source and bounds.
    let item = |scene: *mut c_void, name: &CStr| unsafe {
        let item = find_item(scene, name.as_ptr());
        (!item.is_null()).then(|| (item_source(item), bounds_type(item)))
    };

    // SAFETY: as above.
    let tools = unsafe { Dialog::open(api, SETTINGS, |_| {}) }?;
    let listed = || {
        tools.click(c"receive-refresh");
        let list = tools.get(c"receive-stream");
        // SAFETY: a list property of the open dialog.
        unsafe {
            (0..list_count(list))
                .map(|i| (text(list_name(list, i)), text(list_value(list, i))))
                .collect::<Vec<_>>()
        }
    };
    let has = |list: &[(String, String)], id: &CStr| {
        list.iter()
            .any(|(_, value)| value.as_bytes() == id.to_bytes())
    };
    wait("the Stream list never had both streams", &mut || {
        let list = listed();
        has(&list, &gaming_id) && has(&list, &paired_id)
    })?;
    wait("this OBS never announced its own stream", &mut || {
        discovery
            .peers()
            .iter()
            .any(|p| p.announce.name == "Smoke own")
    })?;
    std::thread::sleep(Duration::from_millis(500));
    let list = listed();
    if list.iter().any(|(label, _)| label.contains("Smoke own")) || !has(&list, &gaming_id) {
        return Err(format!("the Stream list offers this OBS's own: {list:?}"));
    }

    let add = |stream: &CStr, code: &CStr| {
        tools.enter(c"receive-stream", stream);
        // SAFETY: as above.
        let asks = unsafe { (api.property_visible)(tools.get(c"receive-code")) };
        tools.enter(c"receive-code", code);
        tools.click(c"receive-add");
        (tools.line(c"receive-result"), asks)
    };
    let expect = |what: &str, got: (String, bool), message: &str, asks: bool| {
        if got.0.contains(message) && got.1 == asks {
            Ok(())
        } else {
            Err(format!(
                "{what}: says {:?}, asks for a code: {}; expected {message:?} and {asks}",
                got.0, got.1
            ))
        }
    };

    expect(
        "without the app",
        add(&gaming_id, c""),
        "No scene is open.",
        false,
    )?;
    // SAFETY: as above.
    let app = unsafe { app::App::start(lib, frontend, source_of(one), api.source_release) }?;
    app.show(source_of(one), None);
    expect(
        "the first time",
        add(&gaming_id, c""),
        "Added 'Smoke PC 2' to 'Smoke scene'.",
        false,
    )?;
    let first = item(one, c"Smoke PC 2");
    let mut video = [0u64; 16];
    // SAFETY: `video` is larger than `obs_video_info`.
    let bounds = if unsafe { video_info(video.as_mut_ptr().cast()) } {
        OBS_BOUNDS_SCALE_INNER
    } else {
        OBS_BOUNDS_NONE
    };
    if first.is_none_or(|(_, set)| set != bounds) {
        return Err(format!(
            "the added source is in the scene as {first:?}, expected bounds {bounds}"
        ));
    }
    wait("the added source never connected", &mut || {
        gaming.receiver_count() == 1
    })?;
    if !tools.saved(c"receive-stream").is_empty() {
        return Err("the choice stayed in the settings".into());
    }
    expect(
        "the second time",
        add(&gaming_id, c""),
        "'Smoke PC 2' is already in 'Smoke scene'.",
        false,
    )?;
    app.show(source_of(two), None);
    expect(
        "in another scene",
        add(&gaming_id, c""),
        "Added 'Smoke PC 2' to 'Smoke second'.",
        false,
    )?;
    app.show(source_of(one), Some(source_of(three)));
    expect(
        "in Studio Mode",
        add(&gaming_id, c""),
        "Added 'Smoke PC 2' to 'Smoke preview'.",
        false,
    )?;
    if item(two, c"Smoke PC 2") != first || item(three, c"Smoke PC 2") != first {
        return Err("another scene got another source".into());
    }

    let from = super::obslog::len();
    let typed = code.to_string().replace('-', "").to_lowercase();
    let typed = CString::new(typed).expect("no NUL");
    app.show(source_of(one), None);
    for (what, code, message) in [
        (
            "no code",
            c"",
            "'Smoke R&amp;D' needs its pairing code. Copy it from the Teleport RS settings on the other PC.",
        ),
        ("half a code", c"ABCDE", "That is not a whole pairing code."),
    ] {
        expect(what, add(&paired_id, code), message, true)?;
        if item(one, c"Smoke R&D").is_some() {
            return Err(format!("{what} still added the stream"));
        }
    }
    expect(
        "with its code",
        add(&paired_id, &typed),
        "Added 'Smoke R&amp;D' to 'Smoke scene'.",
        true,
    )?;
    if item(one, c"Smoke R&D").is_none_or(|(_, set)| set != OBS_BOUNDS_NONE) {
        return Err("a stream without video is not at its own size".into());
    }
    wait("the paired source never connected", &mut || {
        paired.receiver_count() == 1
    })?;
    app.show(source_of(two), None);
    expect(
        "a paired one again, without its code",
        add(&paired_id, c""),
        "Added 'Smoke R&amp;D' to 'Smoke second'.",
        true,
    )?;
    // A source from when the stream asked for no code gets the one typed.
    let kept = item(one, c"Smoke R&D").map_or(std::ptr::null_mut(), |(source, _)| source);
    // SAFETY: as above; the scene holds the source.
    let kept = unsafe { (api.source_settings)(kept) };
    // SAFETY: as above.
    unsafe { (api.data_set_string)(kept, c"pairing-code".as_ptr(), c"".as_ptr()) };
    app.show(source_of(one), None);
    let without = add(&paired_id, c"");
    let with = add(&paired_id, &typed);
    // SAFETY: as above; released once.
    let given = unsafe {
        let given = text((api.data_get_string)(kept, c"pairing-code".as_ptr()));
        (api.data_release)(kept);
        given
    };
    expect(
        "a source without the code",
        without,
        "needs its pairing code.",
        true,
    )?;
    expect(
        "a source without the code, and a code typed",
        with,
        "'Smoke R&amp;D' is already in 'Smoke scene'.",
        true,
    )?;
    if given != code.to_string() {
        return Err("the source did not get the code that was typed".into());
    }
    if !tools.saved(c"receive-code").is_empty() || !tools.saved(c"receive-stream").is_empty() {
        return Err("the choice or its code stayed in the settings".into());
    }
    tools.enter(c"receive-code", &typed);
    tools.ok();
    if !tools.saved(c"receive-code").is_empty() {
        return Err("OK saved a code that was typed but not used".into());
    }
    let (typed, shown) = (typed.to_string_lossy().to_uppercase(), code.to_string());
    if super::obslog::since(from)
        .iter()
        .any(|(_, l)| l.contains(&shown) || l.to_uppercase().contains(&typed))
    {
        return Err("the log has the pairing code".into());
    }
    let connections = (gaming.receiver_count(), paired.receiver_count());
    if connections != (1, 1) {
        return Err(format!(
            "expected one connection per stream, got {connections:?}"
        ));
    }
    // The scenes alone keep the added sources.
    drop(made);
    wait("the added sources outlived their scenes", &mut || {
        gaming.receiver_count() == 0 && paired.receiver_count() == 0
    })?;
    Ok(String::from(
        "  Receive a stream: lists other PCs only, adds to the edited scene (preview in Studio Mode), reuses the source in others, asks for a code and forgets it",
    ))
}

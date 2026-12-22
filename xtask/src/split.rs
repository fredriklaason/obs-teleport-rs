//! Smoke test of the receiving sources' dialog: "Split into separate faders",
//! when Pairing Code shows, and what is under Show Advanced. Drives the
//! properties as OBS's own dialog does (`OBSBasicProperties.cpp`).

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use engine::proto::Codec;
use engine::{PairingCode, Sender, SenderConfig};
use libloading::Library;

use super::{Api, func, obslog};

const PICTURE: &CStr = c"obs-teleport-rs-source";
const TRACK: &CStr = c"obs-teleport-rs-audio-source";
/// Tracks 1, 2 and 4.
const TRACKS: u8 = 0b1011;

type Task = unsafe extern "C" fn(*mut c_void);

/// What waits for OBS's UI thread, which this thread plays: (task, its
/// parameter as an address).
static TASKS: Mutex<Vec<(Task, usize)>> = Mutex::new(Vec::new());

unsafe extern "C" fn queue(task: Task, param: *mut c_void, _wait: bool) {
    if let Ok(mut tasks) = TASKS.lock() {
        tasks.push((task, param as usize));
    }
}

/// For the steps after this one, which do not play the UI thread.
unsafe extern "C" fn inline(task: Task, param: *mut c_void, _wait: bool) {
    // SAFETY: libobs hands over a task and its parameter.
    unsafe { task(param) };
}

/// Runs what is queued, until `done` or for `time`.
fn run_until(time: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + time;
    loop {
        let tasks = TASKS
            .lock()
            .map(|mut t| std::mem::take(&mut *t))
            .unwrap_or_default();
        for (task, param) in tasks {
            // SAFETY: each came from libobs once and runs once.
            unsafe { task(param as *mut c_void) };
        }
        if done() {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Long enough for an `update` on the graphics thread, a receiver to stop
/// and the task after it, where nothing should come of them.
fn settle() {
    run_until(Duration::from_millis(1500), || false);
}

/// The libobs functions only this step needs.
struct Obs<'a> {
    api: &'a Api,
    source_create:
        unsafe extern "C" fn(*const c_char, *const c_char, *mut c_void, *mut c_void) -> *mut c_void,
    scene_create: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    scene_add: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void,
    scene_find: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    enum_sources:
        unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void, *mut c_void) -> bool, *mut c_void),
    source_id: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    source_name: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    reset_settings: unsafe extern "C" fn(*mut c_void, *mut c_void),
    data_apply: unsafe extern "C" fn(*mut c_void, *mut c_void),
    data_clear: unsafe extern "C" fn(*mut c_void),
    group_content: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    enabled: unsafe extern "C" fn(*mut c_void) -> bool,
    item_count: unsafe extern "C" fn(*mut c_void) -> usize,
    item_string: unsafe extern "C" fn(*mut c_void, usize) -> *const c_char,
}

/// # Safety
/// `text` is NULL or a NUL-terminated string.
unsafe fn string(text: *const c_char) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: per the function contract.
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

impl Obs<'_> {
    /// A source as OBS's Add Source makes it: public, with these settings.
    fn source(
        &self,
        id: &CStr,
        name: &CStr,
        strings: &[(&CStr, &str)],
    ) -> Result<*mut c_void, String> {
        // SAFETY: libobs runs; the strings and settings outlive the calls.
        let source = unsafe {
            let settings = (self.api.data_create)();
            for (key, value) in strings {
                let value = CString::new(*value).expect("no NUL");
                (self.api.data_set_string)(settings, key.as_ptr(), value.as_ptr());
            }
            let source =
                (self.source_create)(id.as_ptr(), name.as_ptr(), settings, std::ptr::null_mut());
            (self.api.data_release)(settings);
            source
        };
        if source.is_null() {
            return Err(format!("could not create {name:?}"));
        }
        Ok(source)
    }

    fn int(&self, source: *mut c_void, key: &CStr) -> i64 {
        // SAFETY: the source is alive.
        unsafe {
            let settings = (self.api.source_settings)(source);
            let value = (self.api.data_get_int)(settings, key.as_ptr());
            (self.api.data_release)(settings);
            value
        }
    }

    /// Every Audio Track source: its name and Audio Track setting, sorted.
    fn tracks(&self) -> Vec<(String, i64)> {
        let mut tracks: Vec<_> = self
            .track_sources()
            .into_iter()
            .map(|source| {
                // SAFETY: as in `track_sources`.
                let name = unsafe { string((self.source_name)(source)) };
                (name, self.int(source, c"audio-track"))
            })
            .collect();
        tracks.sort();
        tracks
    }

    fn track_sources(&self) -> Vec<*mut c_void> {
        unsafe extern "C" fn collect(found: *mut c_void, source: *mut c_void) -> bool {
            // SAFETY: `found` is the Vec below. The source stays alive:
            // nothing here releases one meanwhile.
            unsafe { (*found.cast::<Vec<usize>>()).push(source as usize) };
            true
        }
        let mut found: Vec<usize> = Vec::new();
        // SAFETY: `collect` matches the callback type, and `found` outlives
        // the call.
        unsafe { (self.enum_sources)(collect, (&raw mut found).cast()) };
        found
            .into_iter()
            .map(|source| source as *mut c_void)
            // SAFETY: as above.
            .filter(|source| {
                unsafe { string((self.source_id)(*source)) }.as_bytes() == TRACK.to_bytes()
            })
            .collect()
    }

    /// Whether `scene` holds a source of this name.
    fn holds(&self, scene: *mut c_void, name: &str) -> bool {
        let name = CString::new(name).expect("no NUL");
        // SAFETY: the scene is alive.
        !unsafe { (self.scene_find)(scene, name.as_ptr()) }.is_null()
    }

    /// Opens the source's properties.
    fn dialog(&self, source: *mut c_void) -> Dialog<'_> {
        // SAFETY: the source is alive as long as its dialog.
        unsafe {
            let settings = (self.api.source_settings)(source);
            let before = (self.api.data_create)();
            (self.data_apply)(before, settings);
            Dialog {
                obs: self,
                source,
                settings,
                before,
                props: (self.api.source_properties)(source),
            }
        }
    }
}

/// An open properties dialog. It edits the source's own settings, and keeps
/// a copy of what was stored in them.
struct Dialog<'a> {
    obs: &'a Obs<'a>,
    source: *mut c_void,
    settings: *mut c_void,
    before: *mut c_void,
    props: *mut c_void,
}

impl Dialog<'_> {
    fn get(&self, name: &CStr) -> *mut c_void {
        // SAFETY: the properties live as long as the dialog.
        unsafe { (self.obs.api.properties_get)(self.props, name.as_ptr()) }
    }

    fn shows(&self, name: &CStr) -> bool {
        let property = self.get(name);
        // SAFETY: as above.
        !property.is_null() && unsafe { (self.obs.api.property_visible)(property) }
    }

    /// The text of a line that shows, else nothing.
    fn text(&self, name: &CStr) -> String {
        if !self.shows(name) {
            return String::new();
        }
        // SAFETY: as above.
        unsafe { string((self.obs.api.property_description)(self.get(name))) }
    }

    fn press(&self, button: &CStr) {
        // SAFETY: as above.
        unsafe { (self.obs.api.button_clicked)(self.get(button), self.source) };
    }

    /// Picks an Audio Track.
    fn choose_track(&self, track: i64) {
        let key = c"audio-track";
        // SAFETY: as above.
        unsafe {
            (self.obs.api.data_set_int)(self.settings, key.as_ptr(), track);
            (self.obs.api.property_modified)(self.get(key), self.settings);
        }
    }

    /// Types or picks `value`, and tells whether Pairing Code shows then.
    fn code_shows_with(&self, key: &CStr, value: &str) -> bool {
        let value = CString::new(value).expect("no NUL");
        // SAFETY: as above.
        unsafe {
            (self.obs.api.data_set_string)(self.settings, key.as_ptr(), value.as_ptr());
            // The code itself shows or hides only with the rest.
            (self.obs.api.property_modified)(self.get(c"stream"), self.settings);
            if key != c"pairing-code" {
                (self.obs.api.property_modified)(self.get(key), self.settings);
            }
            let shows = self.shows(c"pairing-code");
            (self.obs.api.data_set_string)(self.settings, key.as_ptr(), c"".as_ptr());
            shows
        }
    }

    fn ok(&self) {
        // SAFETY: as above.
        unsafe { (self.obs.api.source_update)(self.source, self.settings) };
    }

    fn cancel(&self) {
        // SAFETY: as above.
        unsafe {
            (self.obs.data_clear)(self.settings);
            (self.obs.data_apply)(self.settings, self.before);
        }
    }

    /// Closed with changes, and Discard chosen.
    fn discard(&self) {
        // SAFETY: as above.
        unsafe { (self.obs.api.source_update)(self.source, self.before) };
    }

    /// A copy of the settings as they are, as OBS keeps one for redo.
    fn copy(&self) -> *mut c_void {
        // SAFETY: as above.
        unsafe {
            let copy = (self.obs.api.data_create)();
            (self.obs.data_apply)(copy, self.settings);
            copy
        }
    }
}

impl Drop for Dialog<'_> {
    fn drop(&mut self) {
        // SAFETY: the dialog owns all three.
        unsafe {
            (self.obs.api.properties_destroy)(self.props);
            (self.obs.api.data_release)(self.before);
            (self.obs.api.data_release)(self.settings);
        }
    }
}

fn check(ok: bool, what: impl FnOnce() -> String) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(format!("split into separate faders: {}", what()))
    }
}

/// # Safety
/// libobs is started with the plugin loaded, audio, and video running: OBS
/// updates a source with video on its graphics thread.
pub(super) unsafe fn exercise(api: &Api, lib: &Library) -> Result<String, String> {
    // SAFETY: each field's type is the symbol's signature in obs.h.
    let obs = unsafe {
        Obs {
            api,
            source_create: func(lib, b"obs_source_create")?,
            scene_create: func(lib, b"obs_scene_create")?,
            scene_add: func(lib, b"obs_scene_add")?,
            scene_find: func(lib, b"obs_scene_find_source")?,
            enum_sources: func(lib, b"obs_enum_sources")?,
            source_id: func(lib, b"obs_source_get_id")?,
            source_name: func(lib, b"obs_source_get_name")?,
            reset_settings: func(lib, b"obs_source_reset_settings")?,
            data_apply: func(lib, b"obs_data_apply")?,
            data_clear: func(lib, b"obs_data_clear")?,
            group_content: func(lib, b"obs_property_group_content")?,
            enabled: func(lib, b"obs_property_enabled")?,
            item_count: func(lib, b"obs_property_list_item_count")?,
            item_string: func(lib, b"obs_property_list_item_string")?,
        }
    };
    let set_handler: unsafe extern "C" fn(unsafe extern "C" fn(Task, *mut c_void, bool)) =
        // SAFETY: as above.
        unsafe { func(lib, b"obs_set_ui_task_handler")? };
    // SAFETY: the handlers are functions of this program.
    unsafe { set_handler(queue) };

    let from = obslog::len();
    let discovery = engine::Discovery::new().map_err(|e| e.to_string())?;
    let code = PairingCode::generate().map_err(|e| e.to_string())?;
    let start = |id: &str, name: &str, pairing, audio_tracks| {
        Sender::start(
            SenderConfig {
                id: id.into(),
                name: name.into(),
                port: 0,
                bind: None,
                pairing,
                codec: Codec::Jpeg,
                quality: 90,
                adaptive_quality: false,
                has_video: true,
                audio_tracks,
                tile_tolerance: Default::default(),
            },
            &discovery,
            |_| {},
        )
        .map_err(|e| format!("{name}: {e}"))
    };
    let code = code.to_string();
    let paired = start(
        "smoke-split",
        "smoke split",
        PairingCode::parse(&code),
        TRACKS,
    )?;
    let open = start("smoke-one-track", "smoke one track", None, 0b1)?;

    let mut held = Held::default();
    let result = split(&obs, &paired, &code, &mut held)
        .and_then(|split| Ok((split, controls(&obs, &open, &mut held)?)));
    // SAFETY: `held` has the references this step owns; signatures from obs.h.
    unsafe {
        let remove: super::Release = func(lib, b"obs_source_remove")?;
        let destroyed: unsafe extern "C" fn() -> bool = func(lib, b"obs_wait_for_destroy_queue")?;
        for scene in held.scenes {
            // OBS's canvas holds a scene too, until it is removed.
            remove((api.scene_source)(scene));
            (api.scene_release)(scene);
        }
        for source in held.sources {
            (api.source_release)(source);
        }
        for copy in held.copies {
            (api.data_release)(copy);
        }
        // A scene destroyed there lets go of its sources.
        while destroyed() {}
    }
    let left = obs.tracks();
    // SAFETY: as above.
    unsafe { set_handler(inline) };
    let logged = obslog::since(from).iter().any(|(_, l)| l.contains(&code));
    check(!logged, || "the pairing code is in the log".into())?;
    let (split, controls) = result?;
    check(left.is_empty(), || format!("left behind: {left:?}"))?;
    Ok(format!("{split}\n{controls}"))
}

/// References to release at the end.
#[derive(Default)]
struct Held {
    scenes: Vec<*mut c_void>,
    sources: Vec<*mut c_void>,
    /// Copies of settings.
    copies: Vec<*mut c_void>,
}

fn split(obs: &Obs<'_>, sender: &Sender, code: &str, held: &mut Held) -> Result<String, String> {
    let address = format!("127.0.0.1:{}", sender.port());
    let strings = [
        (c"manual-address", address.as_str()),
        (c"pairing-code", code),
    ];
    let picture = obs.source(PICTURE, c"smoke split picture", &strings)?;
    held.sources.push(picture);
    let track = || obs.int(picture, c"audio-track");
    let button_of = |source| {
        let shows = run_until(Duration::from_secs(10), || {
            obs.dialog(source).shows(c"split-faders")
        });
        check(shows, || {
            format!("no button; status {:?}", obs.dialog(source).text(c"status"))
        })
    };
    let wait_for_button = || button_of(picture);
    // Every track has a source after the first split, so only the log tells
    // whether another one ran.
    let from = obslog::len();
    let splits = || {
        let ran = |line: &str| line.contains("split into separate faders:");
        obslog::since(from).iter().filter(|(_, l)| ran(l)).count()
    };

    // Two scenes with the picture and one without.
    let scenes: Vec<*mut c_void> = [c"smoke split 1", c"smoke split 2", c"smoke split 3"]
        .iter()
        // SAFETY: valid strings.
        .map(|name| unsafe { (obs.scene_create)(name.as_ptr()) })
        .collect();
    held.scenes.clone_from(&scenes);
    // SAFETY (this and every later call): what `held` holds is alive.
    unsafe {
        (obs.scene_add)(scenes[0], picture);
        (obs.scene_add)(scenes[1], picture);
    }

    // Discard, Cancel, and another track picked after all: nothing is made.
    // Discard first, with Audio Track at its default: OBS then puts back
    // only what the source stored itself.
    wait_for_button()?;
    let dialog = obs.dialog(picture);
    check(dialog.text(c"split-info").is_empty(), || {
        format!("before the button: {:?}", dialog.text(c"split-info"))
    })?;
    dialog.press(c"split-faders");
    check(
        track() == 0 && dialog.text(c"split-info").contains("each of the 3 tracks"),
        || {
            format!(
                "the button set track {} and said {:?}",
                track(),
                dialog.text(c"split-info")
            )
        },
    )?;
    dialog.discard();
    drop(dialog);
    settle();
    check(track() == 1 && obs.tracks().is_empty(), || {
        format!("Discard: track {}, sources {:?}", track(), obs.tracks())
    })?;
    wait_for_button()?;
    let dialog = obs.dialog(picture);
    dialog.press(c"split-faders");
    dialog.cancel();
    drop(dialog);
    settle();
    check(track() == 1 && obs.tracks().is_empty(), || {
        format!("Cancel: track {}, sources {:?}", track(), obs.tracks())
    })?;
    wait_for_button()?;
    let dialog = obs.dialog(picture);
    dialog.press(c"split-faders");
    dialog.choose_track(2);
    let info = dialog.text(c"split-info");
    dialog.ok();
    drop(dialog);
    settle();
    check(
        info.is_empty() && track() == 2 && obs.tracks().is_empty(),
        || {
            format!(
                "Track 2 after the button: {info:?}, track {}, sources {:?}",
                track(),
                obs.tracks()
            )
        },
    )?;

    // No scene to put a source in: the picture gets its sound back.
    let lonely = obs.source(PICTURE, c"smoke split lonely", &strings)?;
    let outcome = button_of(lonely).and_then(|()| {
        let dialog = obs.dialog(lonely);
        dialog.press(c"split-faders");
        dialog.ok();
        drop(dialog);
        let mut status = String::new();
        let told = run_until(Duration::from_secs(5), || {
            status = obs.dialog(lonely).text(c"status");
            status.contains("No source for Tracks 1, 2 and 4")
        });
        let back = run_until(Duration::from_secs(5), || {
            obs.int(lonely, c"audio-track") == 1
        });
        check(told && back && obs.tracks().is_empty(), || {
            format!(
                "without a scene: track back {back}, sources {:?}, status {status:?}",
                obs.tracks()
            )
        })
    });
    // SAFETY: created above.
    unsafe { (obs.api.source_release)(lonely) };
    outcome?;

    // OK. The picture goes to one track of the stream here.
    // SAFETY: as above.
    unsafe { (obs.api.set_mixers)(picture, 0b100) };
    wait_for_button()?;
    let dialog = obs.dialog(picture);
    dialog.press(c"split-faders");
    let redo = dialog.copy();
    held.copies.push(redo);
    let undo = dialog.before;
    dialog.ok();
    let expected: Vec<(String, i64)> = [1, 2, 4]
        .map(|n| (format!("smoke split – Track {n}"), n))
        .into();
    let connected = || {
        let mut found: Vec<(bool, u8)> = sender
            .receivers()
            .iter()
            .map(|r| (r.video, r.tracks))
            .collect();
        found.sort();
        found
    };
    let wanted = [(false, 0b1), (false, 0b10), (false, 0b1000), (true, 0)];
    let done = run_until(Duration::from_secs(15), || {
        obs.tracks() == expected && connected() == wanted
    });
    check(done && track() == 0, || {
        format!(
            "OK: sources {:?}, connected (video, tracks) {:?}, track {}",
            obs.tracks(),
            connected(),
            track()
        )
    })?;
    let mixers: Vec<u32> = obs
        .track_sources()
        .into_iter()
        // SAFETY: as above.
        .map(|source| unsafe { (obs.api.get_mixers)(source) })
        .collect();
    check(mixers == [0b100; 3], || {
        format!("the sources go to tracks {mixers:?} of the stream, the picture to 4")
    })?;
    let holds = |scene: usize| {
        expected
            .iter()
            .filter(|(name, _)| obs.holds(scenes[scene], name))
            .count()
    };
    check((holds(0), holds(1), holds(2)) == (3, 3, 0), || {
        format!(
            "scenes hold {}, {} and {} of the sources",
            holds(0),
            holds(1),
            holds(2)
        )
    })?;
    check(
        obs.dialog(picture).text(c"doubled-audio").is_empty(),
        || "warned of doubled sound after the split".into(),
    )?;

    // Undo makes the picture play its track again, which the dialog warns
    // of. Redo silences it and does not split again.
    // SAFETY: as above.
    unsafe { (obs.reset_settings)(picture, undo) };
    settle();
    let warning = obs.dialog(picture).text(c"doubled-audio");
    check(
        track() == 2 && warning.contains("Track 2 plays twice"),
        || format!("undo: track {}, warning {warning:?}", track()),
    )?;
    // SAFETY: as above.
    unsafe { (obs.reset_settings)(picture, redo) };
    drop(dialog);
    settle();
    check(
        track() == 0 && obs.tracks() == expected && splits() == 1,
        || {
            format!(
                "redo: track {}, sources {:?}, split {} times",
                track(),
                obs.tracks(),
                splits()
            )
        },
    )?;

    // A source loaded from settings saved with the dialog open.
    // SAFETY: as above.
    let loaded = unsafe {
        (obs.api.data_set_string)(redo, c"receiver-id".as_ptr(), c"".as_ptr());
        (obs.source_create)(
            PICTURE.as_ptr(),
            c"smoke split loaded".as_ptr(),
            redo,
            std::ptr::null_mut(),
        )
    };
    settle();
    let kept = obs.int(loaded, c"audio-track");
    // SAFETY: created above.
    unsafe { (obs.api.source_release)(loaded) };
    check(
        kept == 2 && obs.tracks() == expected && splits() == 1,
        || {
            format!(
                "loaded: track {kept}, sources {:?}, split {} times",
                obs.tracks(),
                splits()
            )
        },
    )?;

    // Again, with the picture in the third scene too: it gets the same
    // sources, and nothing new is made.
    // SAFETY: as above.
    unsafe { (obs.scene_add)(scenes[2], picture) };
    wait_for_button()?;
    let dialog = obs.dialog(picture);
    dialog.press(c"split-faders");
    dialog.ok();
    drop(dialog);
    run_until(Duration::from_secs(5), || holds(2) == 3);
    settle();
    check(
        holds(2) == 3 && obs.tracks() == expected && track() == 0 && splits() == 2,
        || {
            format!(
                "again: the third scene holds {}, sources {:?}, track {}",
                holds(2),
                obs.tracks(),
                track()
            )
        },
    )?;
    // Picking a track warns at once, before OK.
    let dialog = obs.dialog(picture);
    dialog.choose_track(4);
    let warning = dialog.text(c"doubled-audio");
    dialog.choose_track(0);
    check(
        warning.contains("Track 4 plays twice") && !dialog.shows(c"doubled-audio"),
        || format!("picking Track 4: {warning:?}"),
    )?;
    Ok(String::from(
        "  split into separate faders: 3 sources in both scenes with the picture, connected to tracks 1, 2 and 4, the picture to none; nothing from Cancel, Discard, redo, a loaded copy or a second time; undo warns; without a scene the picture keeps its sound",
    ))
}

/// What the dialog shows for a stream with one track, for paired and open
/// streams, and under Show Advanced.
fn controls(obs: &Obs<'_>, open: &Sender, held: &mut Held) -> Result<String, String> {
    let address = format!("127.0.0.1:{}", open.port());
    let one = obs.source(
        PICTURE,
        c"smoke one track",
        &[(c"manual-address", &address)],
    )?;
    held.sources.push(one);
    let mut hint = String::new();
    let shown = run_until(Duration::from_secs(10), || {
        let dialog = obs.dialog(one);
        hint = dialog.text(c"split-info");
        !hint.is_empty() && !dialog.shows(c"split-faders")
    });
    check(shown && hint.contains("Separate audio tracks"), || {
        format!("one track: {hint:?}")
    })?;

    let mut discovered = true;
    for (id, name) in [(PICTURE, c"smoke picture"), (TRACK, c"smoke track")] {
        let source = obs.source(id, name, &[])?;
        held.sources.push(source);
        let dialog = obs.dialog(source);
        check(!dialog.shows(c"pairing-code"), || {
            format!("{name:?}: Pairing Code shows with no stream")
        })?;
        for (key, value) in [
            (c"manual-address", "192.0.2.1:7000"),
            (c"pairing-code", "A"),
        ] {
            check(dialog.code_shows_with(key, value), || {
                format!("{name:?}: no Pairing Code with {key:?} set")
            })?;
            check(!dialog.code_shows_with(c"stream", ""), || {
                format!("{name:?}: Pairing Code stays after {key:?} is cleared")
            })?;
        }
        // Refresh fills the list with what discovery has found.
        let listed = |stream: &str| {
            let list = dialog.get(c"stream");
            // SAFETY: the list belongs to the open dialog.
            (0..unsafe { (obs.item_count)(list) })
                .any(|n| unsafe { string((obs.item_string)(list, n)) } == stream)
        };
        discovered &= run_until(Duration::from_secs(10), || {
            dialog.press(c"refresh");
            listed("smoke-split") && listed("smoke-one-track")
        });
        if discovered {
            let (paired, open) = (
                dialog.code_shows_with(c"stream", "smoke-split"),
                dialog.code_shows_with(c"stream", "smoke-one-track"),
            );
            check(paired && !open, || {
                format!("{name:?}: Pairing Code for a paired stream {paired}, an open one {open}")
            })?;
        }
        if id != PICTURE {
            continue;
        }
        // SAFETY: the properties belong to the open dialog.
        let (advanced, off, on) = unsafe {
            let group = (obs.group_content)(dialog.get(c"advanced-settings"));
            let advanced = [c"hold", c"unbuffered"]
                .iter()
                .all(|key| !(obs.api.properties_get)(group, key.as_ptr()).is_null());
            let sync = |immediate| {
                let key = c"unbuffered";
                (obs.api.data_set_bool)(dialog.settings, key.as_ptr(), immediate);
                (obs.api.property_modified)(dialog.get(key), dialog.settings);
                let enabled = (obs.enabled)(dialog.get(c"sync-settings"));
                (enabled, dialog.shows(c"sync-off"))
            };
            (advanced, sync(true), sync(false))
        };
        check(
            advanced && off == (false, true) && on == (true, false),
            || {
                format!(
                    "On disconnect and Show frames immediately under Show Advanced: {advanced}; sync group (enabled, says why not) with it on {off:?}, off {on:?}"
                )
            },
        )?;
    }
    Ok(format!(
        "  dialog: one track gets the hint; Pairing Code shows for a manual address, a code{}",
        if discovered {
            " and a paired stream, not for an open one"
        } else {
            "; not checked for streams in the list, as discovery found none here"
        }
    ))
}

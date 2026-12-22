//! "Receive a stream" in Tools → Teleport RS: adds a stream from another PC
//! to the scene being edited, so the receiving PC is set up from the same
//! dialog as the sending one.

use std::ffi::CStr;

use engine::PairingCode;
use obs::{
    Data, DataRef, InfoKind, Placement, Properties, PropertiesView, Scene, SourceHandle, TextKind,
};

use crate::program::SettingsDialog;
use crate::receiver::{self, Av, Kind};
use crate::sender;
use crate::streams::{self, Stream};

/// The chosen stream and its code. Only the button reads them: see [`forget`].
const STREAM: &CStr = c"receive-stream";
const CODE: &CStr = c"receive-code";
const RESULT: &CStr = c"receive-result";

pub fn properties(props: &mut Properties<SettingsDialog>) {
    props.add_group(c"receive-settings", "Receive a stream", |props| {
        let mut list = props.add_list(STREAM, "Stream").long_description(
            "Streams that other PCs on your network send. If one is missing, check that its PC is sending and that its firewall allows OBS, then click Refresh.",
        );
        for (label, id) in choices() {
            list = list.item(&label, &id);
        }
        list.on_modified(|_, props, settings| {
            if let Some(result) = props.get(RESULT) {
                result.set_visible(false);
            }
            show_code(props, settings);
            true
        });
        props.add_button(c"receive-refresh", "Refresh", |dialog, props| {
            if let Some(list) = props.get(STREAM) {
                list.clear_items();
                for (label, id) in choices() {
                    list.add_item(&label, &id);
                }
            }
            show_code(props, dialog.settings().view());
            true
        });
        props
            .add_text(CODE, "Pairing Code", TextKind::Password)
            .long_description(
                "Paste the code from the Teleport RS settings on the PC that sends this stream.",
            );
        props
            .add_button(c"receive-add", "Add to current scene", |dialog, props| {
                let settings = dialog.settings();
                let text = match add(settings.view()) {
                    Ok(added) => {
                        forget(settings.view());
                        added
                    }
                    Err(problem) => problem,
                };
                if let Some(result) = props.get(RESULT) {
                    result.set_description(&obs::rich_text(&text));
                    result.set_visible(true);
                }
                show_code(props, settings.view());
                true
            })
            .long_description(
                "Adds the stream as a Teleport RS source that fills the scene you are editing. Works at once, without OK.",
            );
        props.add_info(RESULT, "", InfoKind::Normal).visible(false);
    });
}

/// Drops the choice and its code, so OBS never saves them with the Tools
/// settings.
pub fn forget(settings: DataRef<'_>) {
    settings.unset(STREAM);
    settings.unset(CODE);
}

/// The streams of other PCs. This OBS's own are left out, so nobody adds
/// their own picture back.
fn others() -> Vec<Stream> {
    let mut streams = streams::found();
    streams.retain(|stream| !sender::runs_here(&stream.id));
    streams
}

/// (label, id) of the Stream list's entries.
fn choices() -> Vec<(String, String)> {
    let streams = others();
    let first = if streams.is_empty() {
        "No streams found"
    } else {
        "Select a stream"
    };
    std::iter::once((first.to_owned(), String::new()))
        .chain(streams.into_iter().map(|s| (s.label, s.id)))
        .collect()
}

/// Shows the code field while the chosen stream asks for one.
fn show_code(props: &PropertiesView<'_>, settings: DataRef<'_>) {
    let chosen = settings.string(STREAM);
    let paired = others().iter().any(|s| s.id == chosen && s.paired);
    if let Some(code) = props.get(CODE) {
        code.set_visible(paired);
    }
}

/// Adds the chosen stream to the scene being edited and says so, or why not.
/// Call on the UI thread.
fn add(settings: DataRef<'_>) -> Result<String, String> {
    let id = settings.string(STREAM);
    if id.is_empty() {
        return Err("No stream selected.".into());
    }
    let Some(stream) = others().into_iter().find(|s| s.id == id) else {
        return Err("That stream is gone. Click Refresh and choose again.".into());
    };
    let Some(scene) = Scene::edited() else {
        return Err("No scene is open.".into());
    };

    // A second source would open a second connection to the same stream.
    let mut receiving = receiving(&stream.id);
    let here = receiving.iter().position(|s| scene.contains(s.source()));
    let existing = (!receiving.is_empty()).then(|| receiving.swap_remove(here.unwrap_or(0)));

    let typed = settings.string(CODE);
    let code = PairingCode::parse(&typed).filter(|_| stream.paired);
    if stream.paired && code.is_none() {
        if !typed.trim().is_empty() {
            return Err("That is not a whole pairing code. Copy it again from the Teleport RS settings on the other PC.".into());
        }
        if existing.as_ref().and_then(saved_code).is_none() {
            return Err(format!(
                "'{}' needs its pairing code. Copy it from the Teleport RS settings on the other PC.",
                stream.name
            ));
        }
    }

    let source = match existing {
        Some(source) => {
            // The stream may have asked for no code, or another, when the
            // source was added.
            if code.is_some() && saved_code(&source) != code {
                source.source().update(&receiver_settings(&stream, code));
            }
            Some(source)
        }
        None => SourceHandle::create(
            Av::ID,
            &obs::free_source_name(&stream.name),
            Some(&receiver_settings(&stream, code)),
        ),
    };
    let Some(source) = source else {
        return Err(format!("OBS could not add '{}'.", stream.name));
    };
    let (name, scene_name) = (source.source().name(), scene.name());
    if here.is_some() {
        return Ok(format!("'{name}' is already in '{scene_name}'."));
    }
    let placement = if stream.has_video {
        Placement::FitCanvas
    } else {
        Placement::Natural
    };
    if !scene.add(source.source(), placement) {
        return Err(format!("OBS could not add '{name}' to '{scene_name}'."));
    }
    Ok(format!("Added '{name}' to '{scene_name}'."))
}

/// The Teleport RS sources of this scene collection that show this stream.
/// One with a manual address shows whatever answers there instead.
fn receiving(stream: &str) -> Vec<SourceHandle> {
    obs::input_sources()
        .iter()
        .filter(|s| s.kind.as_bytes() == Av::ID.to_bytes())
        .filter_map(|s| SourceHandle::by_uuid(&s.uuid))
        .filter(|s| {
            let settings = s.source().settings();
            let settings = settings.view();
            settings.string(receiver::STREAM) == stream
                && settings.string(receiver::MANUAL_ADDRESS).trim().is_empty()
        })
        .collect()
}

fn saved_code(source: &SourceHandle) -> Option<PairingCode> {
    let settings = source.source().settings();
    PairingCode::parse(&settings.view().string(receiver::PAIRING_CODE))
}

fn receiver_settings(stream: &Stream, code: Option<PairingCode>) -> Data {
    let settings = Data::new();
    settings.view().set_string(receiver::STREAM, &stream.id);
    if let Some(code) = code {
        settings
            .view()
            .set_string(receiver::PAIRING_CODE, &code.to_string());
    }
    settings
}

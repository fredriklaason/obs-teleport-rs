//! "Split into separate faders": one Teleport RS Audio Track source for each
//! track the sender sends, beside the picture source, which then plays video
//! only.
//!
//! OBS's dialog edits the source's own settings and calls `update` once the
//! user clicks OK. The button therefore only prepares: it sets Audio Track to
//! None there and writes a wish beside it. OK carries the wish out, and
//! Cancel puts back the old settings, which hold none.

use std::ffi::CStr;
use std::net::SocketAddr;
use std::sync::Mutex;

use engine::AudioWanted;
use obs::{Data, DataRef, Level, Monitoring, Placement, Scene, SourceHandle, SourceRef};

use super::{
    AUDIO_TRACK, AudioTrack, INTERFACE, Kind, MANUAL_ADDRESS, PAIRING_CODE, REMEMBERED_ADDRESS,
    REMEMBERED_ID, RESTORE_TRACKS, STREAM, lock, target, tracks_text,
};

/// The prepared split, as `<Audio Track before it>:<random id>`, or empty.
///
/// OBS keeps copies of the settings: for undo and redo, and in a scene
/// collection it saves while the dialog is open. The id makes a wish count
/// once, in the source whose button wrote it.
const WISH: &CStr = c"split-wish";

/// The sender the picture source is connected to.
#[derive(Clone)]
pub(super) struct Sender {
    /// What the settings call it, see [`target`].
    pub target: String,
    pub name: String,
    pub addr: SocketAddr,
    /// The tracks it sends: bit n is track n + 1.
    pub tracks: u8,
}

#[derive(Clone)]
pub(super) struct Wish {
    id: String,
    pub sender: Sender,
}

/// One picture source's split.
#[derive(Default)]
pub(super) struct Split(Mutex<State>);

#[derive(Default)]
struct State {
    /// The wish the button wrote last. Counts while the settings hold its id.
    wish: Option<Wish>,
    /// What went wrong, and for which [`target`].
    problem: (String, String),
}

/// Drops a wish that came with the settings of a new source. They were copied
/// with the dialog open and the split not applied, so Audio Track goes back.
pub(super) fn load(settings: DataRef<'_>) {
    if let Some(before) = track_before(&settings.string(WISH)) {
        settings.set_int(AUDIO_TRACK, before);
        settings.set_string(WISH, "");
    }
    keep_values(settings);
}

/// Stores what the button changes also while it is at its default. OBS puts
/// back only stored values when the user closes the dialog and discards the
/// changes, and then calls `update` as OK does.
pub(super) fn keep_values(settings: DataRef<'_>) {
    if !settings.is_set(WISH) {
        settings.set_string(WISH, "");
    }
    if !settings.is_set(AUDIO_TRACK) {
        settings.set_int(AUDIO_TRACK, settings.int(AUDIO_TRACK));
    }
}

impl Split {
    /// The button: prepares a split of `sender`'s sound in the dialog.
    pub fn prepare(&self, settings: DataRef<'_>, sender: Sender) {
        if self.prepared(settings).is_some() {
            return;
        }
        let id = format!("{}:{}", settings.int(AUDIO_TRACK), uuid::Uuid::new_v4());
        settings.set_int(AUDIO_TRACK, 0);
        settings.set_string(WISH, &id);
        *lock(&self.0) = State {
            wish: Some(Wish { id, sender }),
            problem: Default::default(),
        };
    }

    /// The split these settings hold, if this source's button wrote it.
    pub fn prepared(&self, settings: DataRef<'_>) -> Option<Wish> {
        let id = settings.string(WISH);
        lock(&self.0).wish.clone().filter(|wish| wish.id == id)
    }

    /// Withdraws a prepared split once the user picks an audio track after
    /// all, or another stream, whose tracks are not known yet.
    pub fn review(&self, settings: DataRef<'_>) {
        let Some(wish) = self.prepared(settings) else {
            return;
        };
        if settings.int(AUDIO_TRACK) != 0 {
            settings.set_string(WISH, "");
        } else if target(settings) != wish.sender.target {
            settings.set_int(AUDIO_TRACK, wish.before());
            settings.set_string(WISH, "");
        }
    }

    /// The split to carry out, now that `settings` apply. Clears it.
    pub fn take(&self, settings: DataRef<'_>) -> Option<Wish> {
        self.review(settings);
        let wish = self.prepared(settings);
        // Also one that redo brought back.
        if !settings.string(WISH).is_empty() {
            settings.set_string(WISH, "");
        }
        lock(&self.0).wish = None;
        wish
    }

    /// What went wrong with the last split of the stream in `settings`.
    pub fn problem(&self, settings: DataRef<'_>) -> String {
        let state = lock(&self.0);
        let (of, problem) = &state.problem;
        if *of == target(settings) {
            problem.clone()
        } else {
            String::new()
        }
    }

    /// Adds a source for each track that has none to every scene that shows
    /// the picture source (a UUID). OBS's UI thread, with no lock held:
    /// creating a source takes ours.
    pub fn run(&self, picture: &str, wish: &Wish) {
        let Some(picture) = SourceHandle::by_uuid(picture) else {
            return;
        };
        let picture = picture.source();
        let sender = &wish.sender;
        let mut scenes = Scene::all();
        scenes.retain(|scene| scene.contains(picture));
        if scenes.is_empty() {
            scenes.extend(Scene::edited());
        }

        let existing = track_sources(&sender.target);
        let (mut heard, mut added) = (0u8, Vec::new());
        for track in (0..6).filter(|n| sender.tracks & (1 << n) != 0) {
            let mut sources: Vec<SourceRef> = existing
                .iter()
                .filter(|(n, _)| *n == track)
                .map(|(_, source)| source.source())
                .collect();
            // With no scene to hold it, a new source would be gone at once.
            let new = (sources.is_empty() && !scenes.is_empty())
                .then(|| create(picture, sender, track))
                .flatten();
            sources.extend(new.as_ref().map(SourceHandle::source));
            let Some(first) = sources.first() else {
                continue;
            };
            let mut placed = false;
            for scene in &scenes {
                placed |= sources.iter().any(|source| scene.contains(*source))
                    || scene.add(*first, Placement::Natural);
            }
            if placed {
                heard |= 1 << track;
                added.extend(new.map(|new| format!("'{}'", new.source().name())));
            }
        }

        let missing = sender.tracks & !heard;
        if missing == 0 {
            obs::log!(
                Level::Info,
                "'{}' split into separate faders: {}",
                picture.name(),
                if added.is_empty() {
                    "every track already had a source".into()
                } else {
                    format!("added {}", added.join(", "))
                }
            );
            return;
        }
        let why = if scenes.is_empty() {
            "there is no scene to put one in"
        } else {
            "OBS did not accept one"
        };
        let mut problem = format!("No source for {}: {why}.", tracks_text(missing));
        if left_silent(wish.before(), sender.tracks, heard) {
            problem.push_str(" This source plays its own sound again.");
            let settings = Data::new();
            settings.view().set_int(AUDIO_TRACK, wish.before());
            picture.update(&settings);
        }
        obs::log!(Level::Warning, "'{}': {problem}", picture.name());
        lock(&self.0).problem = (sender.target.clone(), problem);
    }
}

impl Wish {
    /// Audio Track before the button set it to None.
    fn before(&self) -> i64 {
        track_before(&self.id).unwrap_or(0)
    }
}

fn track_before(wish: &str) -> Option<i64> {
    wish.split_once(':')?.0.parse().ok()
}

/// Whether the track the picture source played `before` is one that no
/// source plays now. It then has to play it again.
fn left_silent(before: i64, sent: u8, heard: u8) -> bool {
    playing(before, sent).is_some_and(|track| heard & (1 << track) == 0)
}

/// The track (from 0) a picture source plays with this Audio Track setting,
/// from a sender that sends `sent`; 0 while that is unknown.
fn playing(audio_track: i64, sent: u8) -> Option<u8> {
    let track = u8::try_from(audio_track.clamp(0, 6)).ok()?.checked_sub(1)?;
    if sent == 0 {
        return Some(track);
    }
    AudioWanted::Track(track).playing(sent)
}

/// The track (from 0) that the picture source with these settings plays and
/// an Audio Track source of the same stream plays too.
pub(super) fn doubled(settings: DataRef<'_>, sent: u8) -> Option<u8> {
    let track = playing(settings.int(AUDIO_TRACK), sent)?;
    track_sources(&target(settings))
        .iter()
        .any(|(n, _)| *n == track)
        .then_some(track)
}

/// This OBS's Audio Track sources of one stream, each with its track (from 0).
fn track_sources(of: &str) -> Vec<(u8, SourceHandle)> {
    if of.is_empty() {
        return Vec::new();
    }
    obs::input_sources()
        .into_iter()
        .filter(|source| source.kind.as_bytes() == AudioTrack::ID.to_bytes())
        .filter_map(|source| {
            let source = SourceHandle::by_uuid(&source.uuid)?;
            let settings = source.source().settings();
            let settings = settings.view();
            // An Audio Track source always plays a track.
            let track = settings.int(AUDIO_TRACK).clamp(1, 6) as u8 - 1;
            (target(settings) == of).then_some((track, source))
        })
        .collect()
}

/// An Audio Track source that receives like `picture` and sounds where it
/// did: in the same stream tracks and on the monitoring device.
fn create(picture: SourceRef, sender: &Sender, track: u8) -> Option<SourceHandle> {
    let settings = Data::new();
    {
        let (from, to) = (picture.settings(), settings.view());
        let from = from.view();
        for key in [STREAM, MANUAL_ADDRESS, INTERFACE, PAIRING_CODE] {
            to.set_string(key, &from.string(key));
        }
        to.set_int(RESTORE_TRACKS, from.int(RESTORE_TRACKS));
        to.set_int(AUDIO_TRACK, i64::from(track) + 1);
        if from.string(STREAM) == sender.target {
            to.set_string(REMEMBERED_ID, &sender.target);
            to.set_string(REMEMBERED_ADDRESS, &sender.addr.to_string());
        }
    }
    let name = obs::free_source_name(&format!("{} – Track {}", sender.name, track + 1));
    let made = SourceHandle::create(AudioTrack::ID, &name, Some(&settings))?;
    let monitoring = picture.monitoring();
    // Monitor Only stays out of the stream, which OBS 33 does with no tracks.
    made.source()
        .set_audio_mixers(if monitoring == Monitoring::MonitorOnly {
            0
        } else {
            picture.audio_mixers()
        });
    if monitoring != Monitoring::Off {
        made.source().set_monitoring(true);
    }
    Some(made)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wish_remembers_the_track_before_it() {
        assert_eq!(track_before("3:0b9f"), Some(3));
        assert_eq!(track_before("0:0b9f"), Some(0));
        assert_eq!(track_before(""), None);
    }

    #[test]
    fn the_picture_plays_again_only_a_track_no_source_plays() {
        // Nothing was added.
        assert!(left_silent(1, 0b111, 0));
        // Track 2 is missing, and the picture played track 1.
        assert!(!left_silent(1, 0b111, 0b101));
        assert!(left_silent(2, 0b111, 0b101));
        // Track 5 is not sent, so the picture played the lowest one.
        assert!(left_silent(5, 0b110, 0b100));
        // It was silent before.
        assert!(!left_silent(0, 0b111, 0));
    }

    #[test]
    fn the_track_played_follows_what_the_sender_sends() {
        assert_eq!(playing(0, 0b111), None);
        assert_eq!(playing(2, 0b111), Some(1));
        assert_eq!(playing(5, 0b110), Some(1));
        // Not connected: the track chosen.
        assert_eq!(playing(5, 0), Some(4));
    }
}

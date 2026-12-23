//! "Teleport RS (Any Source)": sends whatever its parent renders, sync
//! sources included (scenes, Game Capture), through an `obs_view` of the
//! parent at the parent's size (docs/DESIGN.md §6). JPEG only; audio is the parent's
//! own, when it has any. "Keep Transparency" renders BGRA so alpha is sent.

use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use engine::media::OwnedFrame;
use obs::{
    AudioFrame, DataRef, Properties, RawVideoTap, SourceHandle, SourceRef, VideoFormat, View,
    ViewFilter,
};

use crate::bridge;
use crate::sender::{self, FilterSender};

pub const ID: &CStr = c"obs-teleport-rs-view-filter";
const TRANSPARENCY: &CStr = c"transparency";

/// What the view shows now. Locked by `tick` (graphics thread), `detached`
/// (whichever thread removes the filter) and `drop`. A parent reference is
/// never released under this lock: see [`AnySourceFilter::hide`].
#[derive(Default)]
struct Showing {
    /// Our own reference to the parent while the view shows it, so the view
    /// never holds the parent's last reference. OBS releases a view's
    /// removed source inside `obs_view_render` under its mix locks, and the
    /// parent's destruction calls `detached` on that thread.
    parent: Option<SourceHandle>,
    /// A view mix exists.
    added: bool,
    size: (u32, u32),
    /// Rendering BGRA with alpha.
    transparent: bool,
    tap: Option<RawVideoTap>,
}

pub struct AnySourceFilter {
    // Dropped first: finishes queued swaps.
    sender: FilterSender,
    filter: SourceRef,
    receivers: Arc<AtomicUsize>,
    transparency: AtomicBool,
    view: Option<View>,
    showing: Mutex<Showing>,
}

impl AnySourceFilter {
    /// An edit swaps the sender once the edits settle.
    fn apply(&self, settings: DataRef<'_>, edited: bool) {
        self.transparency
            .store(settings.bool(TRANSPARENCY), Ordering::Release);
        self.sender.set(settings, true, 1, edited);
    }

    /// Stops rendering and returns our parent reference, which the caller
    /// drops after unlocking `showing`: if it is the last, the parent is
    /// destroyed on the spot and calls `detached`, which locks `showing`.
    #[must_use]
    fn hide(view: &View, showing: &mut Showing) -> Option<SourceHandle> {
        // Disconnect before removing the mix: OBS frees it on its next frame.
        showing.tap = None;
        if std::mem::take(&mut showing.added) {
            view.remove();
        }
        let parent = showing.parent.take();
        if parent.is_some() {
            // Not the parent's last reference: we still hold `parent`.
            view.set_source(None);
        }
        showing.size = (0, 0);
        parent
    }

    /// Hides the view and releases the parent outside the lock.
    fn hide_now(&self) {
        if let Some(view) = &self.view {
            let parent = {
                let mut showing = self.showing.lock().unwrap_or_else(PoisonError::into_inner);
                Self::hide(view, &mut showing)
            };
            drop(parent);
        }
    }

    /// The `tick` work under the lock; returns a parent reference to release
    /// after unlocking.
    #[must_use]
    fn show(
        &self,
        view: &View,
        showing: &mut Showing,
        parent: Option<(SourceRef, u32, u32)>,
    ) -> Option<SourceHandle> {
        let wanted = parent.filter(|_| self.receivers.load(Ordering::Acquire) > 0);
        let Some((parent, width, height)) = wanted else {
            if showing.parent.is_some() || showing.added {
                return Self::hide(view, showing);
            }
            return None;
        };
        let mut released = None;
        if showing.parent.as_ref().map(|p| p.source().as_ptr()) != Some(parent.as_ptr()) {
            // Reference first, so the view never holds the only one.
            let Some(owned) = parent.get_ref() else {
                return Self::hide(view, showing);
            };
            view.set_source(Some(parent));
            released = showing.parent.replace(owned);
            showing.size = (0, 0);
        }
        let transparent = self.transparency.load(Ordering::Acquire);
        if showing.size == (width, height) && showing.transparent == transparent {
            return released;
        }
        // New, resized or switched: render at the parent's size.
        showing.tap = None;
        showing.size = (width, height);
        showing.transparent = transparent;
        let video = view.add(width, height, transparent.then_some(VideoFormat::Bgra));
        showing.added = video.is_some();
        let Some(video) = video else {
            return released;
        };
        let format = video
            .info()
            .map(|i| i.format)
            .filter(|f| bridge::pixel_format(*f).is_some())
            .unwrap_or(VideoFormat::I420);
        let sender = self.sender.slot().clone();
        let owned = Mutex::new(OwnedFrame::new());
        showing.tap = RawVideoTap::new(video, Some(format), move |frame| {
            if transparent {
                let mut owned = owned.lock().unwrap_or_else(PoisonError::into_inner);
                sender.with(|s| sender::push_unpremultiplied_video(s, frame, &mut owned));
            } else {
                sender.with(|s| sender::push_video(s, frame));
            }
        });
        if showing.tap.is_none() {
            obs::log!(
                obs::Level::Warning,
                "'{}' cannot be captured, so it is not sent",
                parent.name()
            );
        }
        released
    }
}

impl ViewFilter for AnySourceFilter {
    fn create(settings: DataRef<'_>, source: SourceRef) -> Self {
        let receivers = Arc::new(AtomicUsize::new(0));
        let counted = receivers.clone();
        let filter = AnySourceFilter {
            // Rendered only for receivers that take video; audio comes
            // through the filter whether or not it renders.
            sender: FilterSender::new(source, move |n| counted.store(n.video, Ordering::Release)),
            filter: source,
            receivers,
            transparency: AtomicBool::new(false),
            view: View::new(),
            showing: Mutex::new(Showing::default()),
        };
        filter.apply(settings, false);
        filter
    }

    fn update(&self, settings: DataRef<'_>) {
        self.apply(settings, true);
    }

    fn defaults(settings: DataRef<'_>) {
        sender::sender_defaults(settings);
        settings.set_default_bool(TRANSPARENCY, false);
    }

    fn properties(&self, props: &mut Properties<Self>) {
        // Not `defer_update`: see `SenderFilter::properties`.
        crate::version_header(props);
        sender::stream_properties(props, self, |s| s.sender.receivers_text());
        props.add_group(c"video-settings", "Video", |props| {
            sender::jpeg_properties(props);
            props
                .add_bool(TRANSPARENCY, "Keep Transparency")
                .long_description(
                    "Sends the alpha channel alongside JPEG so transparent overlays composite cleanly on the receiver. Uses more CPU and bandwidth, and disables strip streaming.",
                );
        });
        sender::advanced_properties(props, sender::advanced_jpeg_properties);
        crate::help_link(props);
    }

    fn tick(&self, parent: Option<(SourceRef, u32, u32)>) {
        let Some(view) = &self.view else {
            return;
        };
        let released = {
            let mut showing = self.showing.lock().unwrap_or_else(PoisonError::into_inner);
            self.show(view, &mut showing, parent)
        };
        drop(released);
    }

    fn audio(&self, audio: &AudioFrame<'_>) {
        self.sender.slot().with(|s| sender::push_audio(s, 0, audio));
    }

    fn attached(&self, parent: SourceRef) {
        self.sender.attached(parent);
    }

    fn detached(&self) {
        self.sender.detached();
        // While the view shows the parent we hold a reference to it, so this
        // runs from a user's filter removal or after `hide` let go, never
        // from inside the view's render.
        self.hide_now();
    }

    fn filter(&self) -> SourceRef {
        self.filter
    }
}

impl Drop for AnySourceFilter {
    fn drop(&mut self) {
        self.hide_now();
    }
}

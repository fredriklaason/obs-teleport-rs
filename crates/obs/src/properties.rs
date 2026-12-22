//! `obs_properties_t` builder whose callbacks receive the source instance.
//!
//! Callback closures live in a store owned by the properties object itself
//! (`obs_properties_set_param` with a destructor), so they are freed exactly
//! when OBS destroys the properties. Each callback's `priv` pointer is one
//! boxed entry in that store, holding the closure and the instance pointer.
//!
//! The instance pointer is valid while the properties are shown: OBS's
//! properties and filter dialogs hold a reference to the source they edit, so
//! its `destroy` (which frees the instance) cannot run while the view lives.
//! This is the same contract every C plugin relies on when it passes its
//! instance as `priv`.

use std::ffi::{CStr, c_void};
use std::marker::PhantomData;
use std::ptr::NonNull;

use obs_sys as sys;

use crate::{DataRef, cstring, guard};

type ModifiedFn<S> = dyn Fn(&S, &mut PropertiesView<'_>, DataRef<'_>) -> bool;
type ClickedFn<S> = dyn Fn(&S, &mut PropertiesView<'_>) -> bool;

enum Callback<S> {
    Modified(Box<ModifiedFn<S>>),
    Clicked(Box<ClickedFn<S>>),
}

struct Entry<S> {
    instance: *const S,
    callback: Callback<S>,
}

/// Owns every callback entry of one properties object. Entries are kept as
/// raw pointers so the `priv` pointers OBS holds stay valid.
struct Store<S> {
    entries: Vec<NonNull<Entry<S>>>,
}

impl<S> Drop for Store<S> {
    fn drop(&mut self) {
        for entry in self.entries.drain(..) {
            // SAFETY: each entry came from `Box::into_raw` in `push` and is
            // freed only here.
            drop(unsafe { Box::from_raw(entry.as_ptr()) });
        }
    }
}

/// Properties of one source instance, under construction.
///
/// Handed to `properties(&self, props)` of a source or filter type; OBS takes
/// ownership when that returns.
pub struct Properties<S: 'static> {
    raw: NonNull<sys::obs_properties_t>,
    store: NonNull<Store<S>>,
    instance: *const S,
}

impl<S: 'static> Properties<S> {
    pub(crate) fn new(instance: &S) -> Self {
        Self::with_instance(instance)
    }

    fn with_instance(instance: *const S) -> Self {
        // SAFETY: no preconditions.
        let raw = unsafe { sys::obs_properties_create() };
        let raw = NonNull::new(raw).expect("obs_properties_create returned NULL");
        let store = Box::into_raw(Box::new(Store::<S> {
            entries: Vec::new(),
        }));
        // SAFETY: `raw` is valid; OBS calls `drop_store::<S>` with `store`
        // exactly once, when the properties are destroyed.
        unsafe { sys::obs_properties_set_param(raw.as_ptr(), store.cast(), Some(drop_store::<S>)) };
        Self {
            raw,
            // SAFETY: `Box::into_raw` never returns NULL.
            store: unsafe { NonNull::new_unchecked(store) },
            instance,
        }
    }

    /// Gives the properties (and the callback store with them) to OBS.
    pub(crate) fn into_raw(self) -> *mut sys::obs_properties_t {
        let raw = self.raw.as_ptr();
        std::mem::forget(self);
        raw
    }

    /// `OBS_PROPERTIES_DEFER_UPDATE`: OBS applies edits when the dialog
    /// closes rather than on every change.
    pub fn defer_update(&mut self) -> &mut Self {
        // SAFETY: `raw` is valid while `self` lives.
        unsafe {
            sys::obs_properties_set_flags(self.raw.as_ptr(), sys::OBS_PROPERTIES_DEFER_UPDATE)
        };
        self
    }

    /// A native, titled section. OBS still looks up settings by their
    /// original names and passes the top-level view to callbacks.
    pub fn add_group(
        &mut self,
        name: &CStr,
        title: &str,
        build: impl FnOnce(&mut Self),
    ) -> Property<'_, S> {
        let mut group = Self::with_instance(self.instance);
        build(&mut group);
        let title = cstring(title);
        // SAFETY: parent and group are distinct, live properties objects.
        // OBS copies both strings and owns the group only on success.
        let raw = unsafe {
            sys::obs_properties_add_group(
                self.raw.as_ptr(),
                name.as_ptr(),
                title.as_ptr(),
                sys::OBS_GROUP_NORMAL,
                group.raw.as_ptr(),
            )
        };
        if !raw.is_null() {
            group.into_raw();
        }
        self.property(raw)
    }

    pub fn add_bool(&mut self, name: &CStr, description: &str) -> Property<'_, S> {
        let description = cstring(description);
        // SAFETY: valid properties and strings; OBS copies the strings.
        let raw = unsafe {
            sys::obs_properties_add_bool(self.raw.as_ptr(), name.as_ptr(), description.as_ptr())
        };
        self.property(raw)
    }

    pub fn add_text(&mut self, name: &CStr, description: &str, kind: TextKind) -> Property<'_, S> {
        let description = cstring(description);
        let kind = match kind {
            TextKind::Default => sys::OBS_TEXT_DEFAULT,
            TextKind::Password => sys::OBS_TEXT_PASSWORD,
            TextKind::Multiline => sys::OBS_TEXT_MULTILINE,
        };
        // SAFETY: valid properties and strings; OBS copies the strings.
        let raw = unsafe {
            sys::obs_properties_add_text(
                self.raw.as_ptr(),
                name.as_ptr(),
                description.as_ptr(),
                kind,
            )
        };
        self.property(raw)
    }

    /// A read-only line of text (`OBS_TEXT_INFO`).
    pub fn add_info(&mut self, name: &CStr, text: &str, kind: InfoKind) -> Property<'_, S> {
        let text = cstring(text);
        // SAFETY: valid properties and strings; OBS copies the strings.
        let raw = unsafe {
            sys::obs_properties_add_text(
                self.raw.as_ptr(),
                name.as_ptr(),
                text.as_ptr(),
                sys::OBS_TEXT_INFO,
            )
        };
        let kind = match kind {
            InfoKind::Normal => sys::OBS_TEXT_INFO_NORMAL,
            InfoKind::Warning => sys::OBS_TEXT_INFO_WARNING,
            InfoKind::Error => sys::OBS_TEXT_INFO_ERROR,
        };
        if !raw.is_null() {
            // SAFETY: `raw` is a text property just added.
            unsafe { sys::obs_property_text_set_info_type(raw, kind) };
        }
        self.property(raw)
    }

    /// An integer spin box.
    pub fn add_int(
        &mut self,
        name: &CStr,
        description: &str,
        min: i32,
        max: i32,
        step: i32,
    ) -> Property<'_, S> {
        let description = cstring(description);
        // SAFETY: valid properties and strings; OBS copies the strings.
        let raw = unsafe {
            sys::obs_properties_add_int(
                self.raw.as_ptr(),
                name.as_ptr(),
                description.as_ptr(),
                min,
                max,
                step,
            )
        };
        self.property(raw)
    }

    pub fn add_int_slider(
        &mut self,
        name: &CStr,
        description: &str,
        min: i32,
        max: i32,
        step: i32,
    ) -> Property<'_, S> {
        let description = cstring(description);
        // SAFETY: valid properties and strings; OBS copies the strings.
        let raw = unsafe {
            sys::obs_properties_add_int_slider(
                self.raw.as_ptr(),
                name.as_ptr(),
                description.as_ptr(),
                min,
                max,
                step,
            )
        };
        self.property(raw)
    }

    /// A drop-down of string values; add items with [`Property::item`].
    pub fn add_list(&mut self, name: &CStr, description: &str) -> Property<'_, S> {
        let description = cstring(description);
        // SAFETY: valid properties and strings; OBS copies the strings.
        let raw = unsafe {
            sys::obs_properties_add_list(
                self.raw.as_ptr(),
                name.as_ptr(),
                description.as_ptr(),
                sys::OBS_COMBO_TYPE_LIST,
                sys::OBS_COMBO_FORMAT_STRING,
            )
        };
        self.property(raw)
    }

    /// A drop-down of integer values, stored as an int setting; add items
    /// with [`Property::int_item`].
    pub fn add_int_list(&mut self, name: &CStr, description: &str) -> Property<'_, S> {
        let description = cstring(description);
        // SAFETY: valid properties and strings; OBS copies the strings.
        let raw = unsafe {
            sys::obs_properties_add_list(
                self.raw.as_ptr(),
                name.as_ptr(),
                description.as_ptr(),
                sys::OBS_COMBO_TYPE_LIST,
                sys::OBS_COMBO_FORMAT_INT,
            )
        };
        self.property(raw)
    }

    /// A button. `on_click` returns whether OBS should rebuild the view.
    pub fn add_button(
        &mut self,
        name: &CStr,
        text: &str,
        on_click: impl Fn(&S, &mut PropertiesView<'_>) -> bool + 'static,
    ) -> Property<'_, S> {
        let text = cstring(text);
        let entry = self.push(Callback::Clicked(Box::new(on_click)));
        // SAFETY: valid properties and strings (copied by OBS); `entry` lives
        // in the store until the properties are destroyed.
        let raw = unsafe {
            sys::obs_properties_add_button2(
                self.raw.as_ptr(),
                name.as_ptr(),
                text.as_ptr(),
                Some(clicked::<S>),
                entry,
            )
        };
        self.property(raw)
    }

    /// A button that opens `url` in the browser (OBS asks first).
    pub fn add_link(&mut self, name: &CStr, text: &str, url: &str) -> Property<'_, S> {
        let text = cstring(text);
        let url = cstring(url);
        // SAFETY: valid properties and strings (copied by OBS). A URL button
        // never calls its callback, so none is set.
        let raw = unsafe {
            let raw = sys::obs_properties_add_button2(
                self.raw.as_ptr(),
                name.as_ptr(),
                text.as_ptr(),
                None,
                std::ptr::null_mut(),
            );
            if !raw.is_null() {
                sys::obs_property_button_set_type(raw, sys::OBS_BUTTON_URL);
                sys::obs_property_button_set_url(raw, url.as_ptr().cast_mut());
            }
            raw
        };
        self.property(raw)
    }

    fn property(&mut self, raw: *mut sys::obs_property_t) -> Property<'_, S> {
        Property {
            // A NULL property means the name was already taken; OBS logs it.
            view: NonNull::new(raw).map(|raw| PropertyView {
                raw,
                _borrow: PhantomData,
            }),
            props: self,
        }
    }

    /// Adds a callback entry to the store and returns its stable address.
    fn push(&mut self, callback: Callback<S>) -> *mut c_void {
        let entry = Box::into_raw(Box::new(Entry {
            instance: self.instance,
            callback,
        }));
        // SAFETY: `Box::into_raw` never returns NULL.
        let entry = unsafe { NonNull::new_unchecked(entry) };
        // SAFETY: the store is alive until OBS destroys the properties, which
        // cannot happen while `self` (not yet handed over) exists.
        unsafe { self.store.as_mut() }.entries.push(entry);
        entry.as_ptr().cast()
    }
}

impl<S: 'static> Drop for Properties<S> {
    fn drop(&mut self) {
        // Only reached if never handed to OBS (for example after a panic).
        // SAFETY: we still own the properties; this also frees the store.
        unsafe { sys::obs_properties_destroy(self.raw.as_ptr()) };
    }
}

/// Kind of editable text field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextKind {
    Default,
    Password,
    Multiline,
}

/// Style of an info line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InfoKind {
    Normal,
    Warning,
    Error,
}

/// A property just added to [`Properties`]; methods chain.
pub struct Property<'a, S: 'static> {
    view: Option<PropertyView<'a>>,
    props: &'a mut Properties<S>,
}

impl<S: 'static> Property<'_, S> {
    /// Tooltip text.
    pub fn long_description(self, text: &str) -> Self {
        if let Some(view) = &self.view {
            view.set_long_description(text);
        }
        self
    }

    pub fn visible(self, visible: bool) -> Self {
        if let Some(view) = &self.view {
            view.set_visible(visible);
        }
        self
    }

    pub fn enabled(self, enabled: bool) -> Self {
        if let Some(view) = &self.view {
            view.set_enabled(enabled);
        }
        self
    }

    /// Appends an item to a list property.
    pub fn item(self, label: &str, value: &str) -> Self {
        if let Some(view) = &self.view {
            view.add_item(label, value);
        }
        self
    }

    /// Appends an item to an integer list property.
    pub fn int_item(self, label: &str, value: i64) -> Self {
        if let Some(view) = &self.view {
            let label = cstring(label);
            // SAFETY: `raw` is valid; OBS copies the label and ignores
            // properties that are not integer lists.
            unsafe { sys::obs_property_list_add_int(view.raw.as_ptr(), label.as_ptr(), value) };
        }
        self
    }

    /// Runs `f` when the user changes this property, and once when OBS first
    /// applies settings to the view. Returns whether OBS should rebuild it.
    pub fn on_modified(
        self,
        f: impl Fn(&S, &mut PropertiesView<'_>, DataRef<'_>) -> bool + 'static,
    ) -> Self {
        if let Some(view) = &self.view {
            let entry = self.props.push(Callback::Modified(Box::new(f)));
            // SAFETY: valid property; `entry` lives in the store until the
            // properties are destroyed.
            unsafe {
                sys::obs_property_set_modified_callback2(
                    view.raw.as_ptr(),
                    Some(modified::<S>),
                    entry,
                )
            };
        }
        self
    }
}

/// The properties of a view, as seen from inside a callback.
pub struct PropertiesView<'a> {
    raw: *mut sys::obs_properties_t,
    _borrow: PhantomData<&'a mut sys::obs_properties_t>,
}

impl PropertiesView<'_> {
    /// The property called `name`, if any.
    pub fn get(&self, name: &CStr) -> Option<PropertyView<'_>> {
        // SAFETY: `raw` is valid for the callback; OBS returns NULL if absent.
        let raw = unsafe { sys::obs_properties_get(self.raw, name.as_ptr()) };
        NonNull::new(raw).map(|raw| PropertyView {
            raw,
            _borrow: PhantomData,
        })
    }
}

/// One property, borrowed from a properties object.
pub struct PropertyView<'a> {
    raw: NonNull<sys::obs_property_t>,
    _borrow: PhantomData<&'a sys::obs_property_t>,
}

impl PropertyView<'_> {
    pub fn is_visible(&self) -> bool {
        // SAFETY: `raw` is valid for the borrow.
        unsafe { sys::obs_property_visible(self.raw.as_ptr()) }
    }

    pub fn set_visible(&self, visible: bool) {
        // SAFETY: `raw` is valid for the borrow.
        unsafe { sys::obs_property_set_visible(self.raw.as_ptr(), visible) };
    }

    pub fn set_enabled(&self, enabled: bool) {
        // SAFETY: `raw` is valid for the borrow.
        unsafe { sys::obs_property_set_enabled(self.raw.as_ptr(), enabled) };
    }

    /// Label, or the text of an info line.
    pub fn set_description(&self, text: &str) {
        let text = cstring(text);
        // SAFETY: `raw` is valid for the borrow; OBS copies the string.
        unsafe { sys::obs_property_set_description(self.raw.as_ptr(), text.as_ptr()) };
    }

    /// Sets the help shown when hovering the property's "?" icon.
    pub fn set_long_description(&self, text: &str) {
        let text = cstring(&rich_text(text));
        // SAFETY: `raw` is valid for the borrow; OBS copies the string.
        unsafe { sys::obs_property_set_long_description(self.raw.as_ptr(), text.as_ptr()) };
    }

    /// Removes every item of a list property.
    pub fn clear_items(&self) {
        // SAFETY: `raw` is valid; OBS ignores non-list properties.
        unsafe { sys::obs_property_list_clear(self.raw.as_ptr()) };
    }

    /// Appends an item to a string list property.
    pub fn add_item(&self, label: &str, value: &str) {
        let (label, value) = (cstring(label), cstring(value));
        // SAFETY: `raw` is valid; OBS copies the strings and ignores
        // properties that are not string lists.
        unsafe {
            sys::obs_property_list_add_string(self.raw.as_ptr(), label.as_ptr(), value.as_ptr())
        };
    }
}

unsafe extern "C" fn drop_store<S>(param: *mut c_void) {
    guard("properties destroy", (), || {
        // SAFETY: `param` is the `Box<Store<S>>` from `Properties::new`, and
        // OBS calls this exactly once.
        drop(unsafe { Box::from_raw(param.cast::<Store<S>>()) });
    });
}

unsafe extern "C" fn modified<S>(
    entry: *mut c_void,
    props: *mut sys::obs_properties_t,
    _property: *mut sys::obs_property_t,
    settings: *mut sys::obs_data_t,
) -> bool {
    guard("property modified", false, || {
        // SAFETY: `entry` is a live store entry (module docs), and its
        // instance outlives the view showing these properties.
        let entry = unsafe { &*entry.cast::<Entry<S>>() };
        let Callback::Modified(f) = &entry.callback else {
            return false;
        };
        let mut view = PropertiesView {
            raw: props,
            _borrow: PhantomData,
        };
        // SAFETY: as above; `settings` is valid for the call.
        let (instance, settings) = unsafe { (&*entry.instance, DataRef::from_raw(settings)) };
        f(instance, &mut view, settings)
    })
}

unsafe extern "C" fn clicked<S>(
    props: *mut sys::obs_properties_t,
    _property: *mut sys::obs_property_t,
    entry: *mut c_void,
) -> bool {
    guard("property clicked", false, || {
        // SAFETY: as in `modified`.
        let entry = unsafe { &*entry.cast::<Entry<S>>() };
        let Callback::Clicked(f) = &entry.callback else {
            return false;
        };
        let mut view = PropertiesView {
            raw: props,
            _borrow: PhantomData,
        };
        // SAFETY: as in `modified`.
        f(unsafe { &*entry.instance }, &mut view)
    })
}

/// Compact rows for a single OBS info label. Keep the labels inside the
/// wrapping field so they don't widen the whole dialog's label column.
#[derive(Default)]
pub struct InfoTable(String);

impl InfoTable {
    /// All input is plain text, including names supplied by a remote peer.
    /// Qt interprets markup and enables links in OBS info labels.
    pub fn row(&mut self, label: &str, values: &[&str]) {
        let mut values = values.iter().filter(|v| !v.is_empty());
        let Some(first) = values.next() else { return };
        self.0
            .push_str("<tr><td style=\"padding-right:16px; padding-bottom:4px\"><b>");
        push_html_text(&mut self.0, label);
        self.0.push_str("</b></td><td>");
        push_html_text(&mut self.0, first);
        for value in values {
            self.0.push_str(" &nbsp;·&nbsp; ");
            push_html_text(&mut self.0, value);
        }
        self.0.push_str("</td></tr>");
    }

    pub fn finish(self) -> String {
        format!(
            "<table cellspacing=\"0\" cellpadding=\"0\">{}</table>",
            self.0
        )
    }
}

/// `text` as rich text that reads the same. Qt word-wraps such a tooltip: it
/// shows a plain-text one as one line, and a sentence or two of help is
/// wider than the screen. And an info line shows names from other PCs in it
/// as they are: Qt interprets markup there too.
pub fn rich_text(text: &str) -> String {
    let mut html = String::with_capacity(text.len() + 16);
    html.push_str("<qt>");
    push_html_text(&mut html, text);
    html.push_str("</qt>");
    html
}

fn push_html_text(html: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '\n' => html.push_str("<br>"),
            c => html.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{InfoTable, rich_text};

    #[test]
    fn info_rows_escape_peer_text_and_skip_missing_values() {
        let mut table = InfoTable::default();
        table.row("Empty", &[""]);
        table.row("Stream", &["A & <img>", "", "60 fps"]);
        let html = table.finish();
        assert!(!html.contains("Empty"));
        assert!(html.contains("<b>Stream</b>"));
        assert!(html.contains("A &amp; &lt;img&gt; &nbsp;·&nbsp; 60 fps"));
    }

    #[test]
    fn a_tooltip_is_rich_text_with_its_markup_characters_escaped() {
        assert_eq!(
            rich_text("Paired senders only: <id> & code.\nSee Help."),
            "<qt>Paired senders only: &lt;id&gt; &amp; code.<br>See Help.</qt>"
        );
    }
}

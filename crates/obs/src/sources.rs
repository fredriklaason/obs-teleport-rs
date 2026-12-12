//! Other sources in this OBS: listing them, finding one by UUID, its audio
//! sync offset and its filters, and running work on OBS's UI thread.

use std::ffi::{CStr, c_void};
use std::ptr::NonNull;

use obs_sys as sys;

use crate::{Data, SourceHandle, SourceRef, cstring, guard, string_from_ptr};

/// One input source, as listed by [`input_sources`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceInfo {
    pub name: String,
    pub uuid: String,
    /// Its type id, for example `"coreaudio_input_capture"`.
    pub kind: String,
    /// `OBS_SOURCE_*` output flags.
    pub flags: u32,
}

/// Every input source of this OBS (not scenes or groups).
pub fn input_sources() -> Vec<SourceInfo> {
    unsafe extern "C" fn collect(param: *mut c_void, source: *mut sys::obs_source_t) -> bool {
        guard("obs_enum_sources", false, || {
            // SAFETY: `param` is the Vec below, alive for the enumeration.
            let found = unsafe { &mut *param.cast::<Vec<SourceInfo>>() };
            let source = SourceRef::from_raw(source);
            found.push(SourceInfo {
                name: source.name(),
                uuid: source.uuid(),
                kind: source.kind(),
                flags: source.output_flags(),
            });
            true
        })
    }
    let mut found = Vec::new();
    // SAFETY: `collect` matches the callback type; `found` outlives the call.
    unsafe { sys::obs_enum_sources(Some(collect), (&raw mut found).cast()) };
    found
}

/// Runs `task` on OBS's UI thread, later. Dropped (with an error in the log)
/// in a libobs host without a UI task handler.
pub fn queue_ui_task(task: impl FnOnce() + Send + 'static) {
    type Task = Box<dyn FnOnce() + Send>;
    unsafe extern "C" fn run(param: *mut c_void) {
        // SAFETY: `param` came from `Box::into_raw` below and runs once.
        let task = unsafe { Box::from_raw(param.cast::<Task>()) };
        guard("UI task", (), task);
    }
    let task: Box<Task> = Box::new(Box::new(task));
    // SAFETY: `run` takes ownership of the box.
    unsafe {
        sys::obs_queue_task(
            sys::OBS_TASK_UI,
            Some(run),
            Box::into_raw(task).cast(),
            false,
        )
    };
}

impl SourceRef {
    /// The source's UUID, stable across renames and restarts.
    pub fn uuid(self) -> String {
        // SAFETY: the source is valid (type docs).
        string_from_ptr(unsafe { sys::obs_source_get_uuid(self.as_ptr()) })
    }

    /// Its type id, for example `"av_capture_input"`.
    pub fn kind(self) -> String {
        // SAFETY: the source is valid (type docs).
        string_from_ptr(unsafe { sys::obs_source_get_id(self.as_ptr()) })
    }

    pub fn output_flags(self) -> u32 {
        // SAFETY: the source is valid (type docs).
        unsafe { sys::obs_source_get_output_flags(self.as_ptr()) }
    }

    /// Set a filter's eye icon, for example when replacing a disabled filter.
    pub fn set_enabled(self, enabled: bool) {
        // SAFETY: the source is valid (type docs).
        unsafe { sys::obs_source_set_enabled(self.as_ptr(), enabled) };
    }

    /// Audio Sync Offset in nanoseconds: positive plays its audio later.
    pub fn sync_offset(self) -> i64 {
        // SAFETY: the source is valid (type docs).
        unsafe { sys::obs_source_get_sync_offset(self.as_ptr()) }
    }

    /// Sets the Sync Offset, as Advanced Audio Properties does.
    pub fn set_sync_offset(self, offset_ns: i64) {
        // SAFETY: the source is valid (type docs).
        unsafe { sys::obs_source_set_sync_offset(self.as_ptr(), offset_ns) };
    }

    /// The filter of this source with this name.
    pub fn filter_by_name(self, name: &str) -> Option<SourceHandle> {
        let name = cstring(name);
        // SAFETY: the source is valid; OBS returns a new reference or NULL.
        let raw = unsafe { sys::obs_source_get_filter_by_name(self.as_ptr(), name.as_ptr()) };
        NonNull::new(raw).map(SourceHandle::from_owned)
    }

    /// Looks only among this source's filters, including renamed ones.
    pub fn filter_by_uuid(self, uuid: &str) -> Option<SourceHandle> {
        if uuid.is_empty() {
            return None;
        }
        struct Search<'a> {
            uuid: &'a str,
            found: Option<SourceHandle>,
        }
        unsafe extern "C" fn visit(
            _: *mut sys::obs_source_t,
            child: *mut sys::obs_source_t,
            param: *mut c_void,
        ) {
            guard("obs_source_enum_filters", (), || {
                // SAFETY: enumeration is synchronous and child is live for this call.
                let search = unsafe { &mut *param.cast::<Search<'_>>() };
                let filter = SourceRef::from_raw(child);
                if search.found.is_none() && filter.uuid() == search.uuid {
                    search.found = filter.get_ref();
                }
            });
        }
        let mut search = Search { uuid, found: None };
        // SAFETY: the callback borrows search only during this call.
        unsafe {
            sys::obs_source_enum_filters(self.as_ptr(), Some(visit), (&raw mut search).cast())
        };
        search.found
    }

    /// Adds `filter` last in this source's filter chain.
    pub fn add_filter(self, filter: SourceRef) {
        // SAFETY: both are valid; OBS takes its own reference.
        unsafe { sys::obs_source_filter_add(self.as_ptr(), filter.as_ptr()) };
    }

    pub fn remove_filter(self, filter: SourceRef) {
        // SAFETY: both are valid.
        unsafe { sys::obs_source_filter_remove(self.as_ptr(), filter.as_ptr()) };
    }
}

impl SourceHandle {
    /// The source with this UUID, scenes and filters included.
    pub fn by_uuid(uuid: &str) -> Option<SourceHandle> {
        if uuid.is_empty() {
            return None;
        }
        let uuid = cstring(uuid);
        // SAFETY: a valid string; OBS returns a new reference or NULL.
        NonNull::new(unsafe { sys::obs_get_source_by_uuid(uuid.as_ptr()) })
            .map(SourceHandle::from_owned)
    }

    /// Creates a source of type `id` that OBS saves with the scene
    /// collection, for example a filter to add to another source. `None` if
    /// `id` is not a registered type.
    pub fn create(id: &CStr, name: &str, settings: Option<&Data>) -> Option<SourceHandle> {
        let name = cstring(name);
        let settings = settings.map_or(std::ptr::null_mut(), Data::as_ptr);
        // SAFETY: valid strings; `settings` is NULL or valid and OBS takes
        // its own reference. OBS returns a new reference or NULL.
        let raw = unsafe {
            sys::obs_source_create(id.as_ptr(), name.as_ptr(), settings, std::ptr::null_mut())
        };
        // OBS can return a placeholder even for a missing type or failed
        // create callback. Never replace a working filter with one of those.
        let source = SourceHandle::from_owned(NonNull::new(raw)?);
        // SAFETY: the handle owns the freshly created OBS object.
        (!unsafe { sys::obs_obj_invalid(raw.cast()) }).then_some(source)
    }
}

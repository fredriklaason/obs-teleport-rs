//! Raw libobs bindings. No logic lives here; use the `obs` crate.

#![allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    unused,
    clippy::all
)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

/// `obs-frontend-api` (OBS's UI library), which reuses the libobs types above.
/// It exists only inside the OBS application, not in headless libobs hosts.
pub mod frontend {
    #![allow(
        non_upper_case_globals,
        non_camel_case_types,
        non_snake_case,
        unused,
        clippy::all
    )]

    use super::*;

    include!(concat!(env!("OUT_DIR"), "/frontend.rs"));
}

/// `MAKE_SEMANTIC_VERSION` from `obs-config.h`, which bindgen cannot translate.
pub const fn make_semantic_version(major: u32, minor: u32, patch: u32) -> u32 {
    (major << 24) | (minor << 16) | patch
}

/// `LIBOBS_API_VER` of the vendored headers: the minimum OBS this plugin supports.
pub const LIBOBS_API_VER: u32 = make_semantic_version(
    LIBOBS_API_MAJOR_VER,
    LIBOBS_API_MINOR_VER,
    LIBOBS_API_PATCH_VER,
);

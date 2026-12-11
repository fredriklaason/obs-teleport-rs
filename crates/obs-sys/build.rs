//! Generates libobs bindings from the vendored headers (see vendor/VENDOR.md).
//!
//! Linking: the plugin never links libobs at build time. On macOS the cdylib
//! uses `-undefined dynamic_lookup` (set by the plugin crate), on Linux shared
//! objects may leave symbols undefined, and on Windows the extern block is
//! marked `raw-dylib` (`obs`, or `obs-frontend-api` for the frontend module)
//! so no import library is needed.

use std::env;
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let vendor = manifest.join("vendor");

    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-changed=vendor");

    let include = |dir: PathBuf| format!("-I{}", dir.display());

    // Windows on arm64 takes simde's path in sse-intrin.h. Under the MSVC
    // target simde's fence helper reaches for C11 atomics that are not
    // declared; steer it to its `_MSC_VER` branch instead. Function bodies are
    // never translated, so this only has to parse.
    let target = env::var("TARGET").unwrap_or_default();
    let windows_args: &[&str] = if target.contains("windows") {
        &[
            "-D__STDC_NO_ATOMICS__",
            "-Wno-implicit-function-declaration",
        ]
    } else {
        &[]
    };

    let base = || {
        bindgen::Builder::default()
            .clang_args(windows_args)
            .clang_arg(include(vendor.join("obs/libobs")))
            .clang_arg(include(vendor.join("stub")))
            .clang_arg(include(vendor.clone()))
            .prepend_enum_name(false)
            .derive_default(true)
            .merge_extern_blocks(true)
            .generate_comments(false)
            .rust_edition(bindgen::RustEdition::Edition2024)
            .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
    };
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    let libobs = base()
        .header(manifest.join("wrapper.h").to_string_lossy())
        .allowlist_function("(obs|os|video|audio|calldata|signal|proc)_.*")
        .allowlist_function("blog|bfree|bmalloc|bzalloc|bstrdup")
        // Reading the main texture back (obs::readback), and scaling and
        // converting it to NV12 first as libobs does for its own outputs.
        .allowlist_function(
            "gs_(stagesurface_(create|destroy|map|unmap)|stage_texture|get_render_target|texture_get_(width|height|color_format))",
        )
        .allowlist_function(
            "gs_(texture_(create|destroy)|effect_(create_from_file|destroy|get_technique|get_param_by_name|set_(float|vec2|vec4|texture|texture_srgb))|technique_(begin|end|begin_pass|end_pass)|draw|draw_sprite|set_render_target|set_render_target_with_color_space|get_zstencil_target|get_color_space|(viewport|projection|blend_state)_(push|pop)|ortho|set_viewport|enable_(blending|depth_test|framebuffer_srgb)|framebuffer_srgb_enabled|(set|get)_cull_mode)",
        )
        .allowlist_function("matrix4_inv")
        .allowlist_type("matrix4")
        .allowlist_type("gs_color_format")
        .allowlist_type("(obs|video|audio|calldata|signal|proc)_.*")
        .allowlist_var("(LIBOBS|OBS|LOG|MAX_AUDIO|MODULE)_.*")
        .allowlist_var("MAX_AV_PLANES")
        .generate()
        .expect("bindgen failed on the vendored libobs headers");
    write_bindings(&out_dir.join("bindings.rs"), libobs, "obs");

    // obs-frontend-api: only its own items; every libobs type it mentions
    // resolves to the libobs bindings through `use super::*` in lib.rs.
    let frontend = base()
        .header(
            vendor
                .join("obs/frontend/api/obs-frontend-api.h")
                .to_string_lossy(),
        )
        .allowlist_recursively(false)
        .allowlist_function("obs_frontend_.*")
        .allowlist_type("obs_frontend_.*")
        .allowlist_type("undo_redo_cb")
        .allowlist_type("darray")
        .allowlist_type("config_t")
        .allowlist_type("config_data")
        .generate()
        .expect("bindgen failed on obs-frontend-api.h");
    write_bindings(&out_dir.join("frontend.rs"), frontend, "obs-frontend-api");
}

/// Writes `bindings`, marking every extern block `raw-dylib` against `dll` on
/// Windows so no import library is needed.
fn write_bindings(path: &std::path::Path, bindings: bindgen::Bindings, dll: &str) {
    let text = bindings.to_string().replace(
        "unsafe extern \"C\" {",
        &format!("#[cfg_attr(windows, link(name = \"{dll}\", kind = \"raw-dylib\"))]\nunsafe extern \"C\" {{"),
    );
    std::fs::write(path, text).expect("write bindings");
}

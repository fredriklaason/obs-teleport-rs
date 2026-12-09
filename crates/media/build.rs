//! Generates FFmpeg 7.1 bindings from the vendored headers (vendor/ffmpeg).
//!
//! Nothing links FFmpeg at build time. Types go to `ffmpeg_types.rs`; the
//! functions used from each library go to a struct that loads them at run
//! time (`ffmpeg_avcodec.rs`, `ffmpeg_avutil.rs`), because the plugin uses the
//! FFmpeg that OBS ships (docs/DESIGN.md §6).

use std::env;
use std::path::PathBuf;

const AVCODEC_FUNCTIONS: &str = "avcodec_version|avcodec_find_decoder|avcodec_alloc_context3|\
avcodec_free_context|avcodec_open2|avcodec_send_packet|avcodec_receive_frame|\
avcodec_flush_buffers|av_packet_alloc|av_packet_free";
const AVUTIL_FUNCTIONS: &str = "avutil_version|av_frame_alloc|av_frame_free|av_frame_unref|\
av_hwdevice_ctx_create|av_hwframe_transfer_data|av_buffer_ref|av_buffer_unref|av_malloc|av_free|\
av_strerror";

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let vendor = manifest.join("vendor/ffmpeg");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-changed=vendor/ffmpeg");

    let base = || {
        bindgen::Builder::default()
            .header(manifest.join("wrapper.h").to_string_lossy())
            .clang_arg(format!("-I{}", vendor.display()))
            .prepend_enum_name(false)
            .default_enum_style(bindgen::EnumVariation::Consts)
            .derive_default(true)
            .generate_comments(false)
            .layout_tests(false)
            .rust_edition(bindgen::RustEdition::Edition2024)
            .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
    };

    base()
        .allowlist_type("AV(CodecContext|Packet|Frame|BufferRef|HWDeviceType|PixelFormat|CodecID|Codec|ColorTransferCharacteristic)")
        .allowlist_var("AV_CODEC_FLAG_LOW_DELAY|AV_INPUT_BUFFER_PADDING_SIZE|FF_THREAD_SLICE")
        .blocklist_function(".*")
        .generate()
        .expect("FFmpeg type bindings")
        .write_to_file(out_dir.join("ffmpeg_types.rs"))
        .expect("write ffmpeg_types.rs");

    for (name, functions, file) in [
        ("Avcodec", AVCODEC_FUNCTIONS, "ffmpeg_avcodec.rs"),
        ("Avutil", AVUTIL_FUNCTIONS, "ffmpeg_avutil.rs"),
    ] {
        base()
            .allowlist_function(functions)
            .allowlist_recursively(false)
            .dynamic_library_name(name)
            .dynamic_link_require_all(true)
            .raw_line("#[allow(unused_imports)] use super::types::*;")
            .generate()
            .expect("FFmpeg function bindings")
            .write_to_file(out_dir.join(file))
            .expect("write FFmpeg function bindings");
    }
}

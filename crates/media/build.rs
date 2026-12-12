//! Generates FFmpeg bindings from the vendored headers: FFmpeg 7.1
//! (vendor/ffmpeg7) and 8.0 (vendor/ffmpeg8).
//!
//! Nothing links FFmpeg at build time. Types go to `ffmpeg_types.rs`; the
//! functions used from each library go to a struct that loads them at run
//! time (`ffmpeg_avcodec.rs`, `ffmpeg_avutil.rs`), because the plugin uses the
//! FFmpeg that OBS ships (docs/DESIGN.md §6).

use std::env;
use std::path::PathBuf;

const AVCODEC_FUNCTIONS: &str = "avcodec_version|avcodec_find_decoder|avcodec_alloc_context3|\
avcodec_free_context|avcodec_open2|avcodec_send_packet|avcodec_receive_frame|\
avcodec_flush_buffers|av_packet_alloc|av_new_packet|av_packet_free|avcodec_find_encoder_by_name|\
avcodec_send_frame|avcodec_receive_packet|av_packet_unref";
const AVUTIL_FUNCTIONS: &str = "avutil_version|av_frame_alloc|av_frame_free|av_frame_unref|\
av_hwdevice_ctx_create|av_hwframe_transfer_data|av_buffer_ref|av_buffer_unref|av_malloc|av_free|\
av_strerror|av_dict_set|av_dict_free";

fn main() {
    // The TurboJPEG API has no custom quantization tables. Use the public
    // libjpeg API in the very same static library for planar 4:2:0.
    println!("cargo:rerun-if-changed=src/jpeg/planar.c");
    let includes = env::var("DEP_TURBOJPEG_INCLUDE").expect("libjpeg-turbo headers");
    cc::Build::new()
        .includes(includes.split(','))
        .file("src/jpeg/planar.c")
        .compile("teleport_planar");

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-changed=vendor");

    let base = |version: &str| {
        let vendor = manifest.join(format!("vendor/ffmpeg{version}"));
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

    // One set of types is used at run time for both versions; src/ffmpeg.rs
    // checks at compile time that every field and constant it uses has the
    // same offset and value in the FFmpeg 8 types.
    for (version, file) in [("7", "ffmpeg_types.rs"), ("8", "ffmpeg_types8.rs")] {
        base(version)
            .allowlist_type("AV(CodecContext|Packet|Frame|BufferRef|HWDeviceType|PixelFormat|CodecID|Codec|ColorTransferCharacteristic|ColorRange)")
            .allowlist_var("AV_CODEC_FLAG_LOW_DELAY|AV_CODEC_FLAG_GLOBAL_HEADER|AV_PKT_FLAG_KEY|AV_INPUT_BUFFER_PADDING_SIZE|FF_THREAD_SLICE")
            .blocklist_function(".*")
            .generate()
            .expect("FFmpeg type bindings")
            .write_to_file(out_dir.join(file))
            .expect("write FFmpeg type bindings");
    }

    for (name, functions, file) in [
        ("Avcodec", AVCODEC_FUNCTIONS, "ffmpeg_avcodec.rs"),
        ("Avutil", AVUTIL_FUNCTIONS, "ffmpeg_avutil.rs"),
    ] {
        let functions = |version: &str| {
            base(version)
                .allowlist_function(functions)
                .allowlist_recursively(false)
                .dynamic_library_name(name)
                .dynamic_link_require_all(true)
                .raw_line("#[allow(unused_imports)] use super::types::*;")
                .generate()
                .expect("FFmpeg function bindings")
                .to_string()
        };
        let (seven, eight) = (functions("7"), functions("8"));
        assert!(
            seven == eight,
            "{name}: a function the plugin calls has a different signature in FFmpeg 8"
        );
        std::fs::write(out_dir.join(file), seven).expect("write FFmpeg function bindings");
    }
}

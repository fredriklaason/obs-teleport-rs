//! FFmpeg loaded at run time (docs/DESIGN.md §6, D10). The plugin runs inside OBS,
//! which already ships and loads FFmpeg with the platform's hardware decoders:
//! FFmpeg 7 (libavcodec 61, libavutil 59) up to OBS 32, FFmpeg 8 (62, 60)
//! from OBS 33. This module finds that copy, checks its major versions, and
//! never unloads it. Both versions share one set of bindings: the build
//! checks that every function, field and constant the decoder uses is the
//! same in both (`build.rs`, and the assertions below `SUPPORTED`). Any other version is
//! reported as unavailable, and the stream falls back to JPEG through
//! negotiation.

#![allow(
    non_camel_case_types,
    non_upper_case_globals,
    non_snake_case,
    dead_code,
    unsafe_op_in_unsafe_fn,
    clippy::all
)]

use std::sync::OnceLock;

use libloading::Library;

pub(crate) mod types {
    include!(concat!(env!("OUT_DIR"), "/ffmpeg_types.rs"));
}

/// FFmpeg 8's types, to compare against [`types`], and for the encoder's
/// settings, whose fields moved in FFmpeg 8.
pub(crate) mod types8 {
    include!(concat!(env!("OUT_DIR"), "/ffmpeg_types8.rs"));
}

mod avcodec {
    include!(concat!(env!("OUT_DIR"), "/ffmpeg_avcodec.rs"));
}

mod avutil {
    include!(concat!(env!("OUT_DIR"), "/ffmpeg_avutil.rs"));
}

pub(crate) use avcodec::Avcodec;
pub(crate) use avutil::Avutil;

/// (libavcodec, libavutil) major versions the vendored headers describe.
const SUPPORTED: [(u32, u32); 2] = [(61, 59), (62, 60)];

/// The size of a field, for comparing field types across versions.
const fn field_size<T, F>(_: fn(&T) -> &F) -> usize {
    size_of::<F>()
}

/// Fails the build when a field or constant the decoder uses differs in
/// FFmpeg 8. Every field and constant `video.rs` reads or writes is listed.
const _: () = {
    macro_rules! same_fields {
        ($ty:ident: $($field:ident),+) => {$(
            assert!(
                std::mem::offset_of!(types::$ty, $field)
                    == std::mem::offset_of!(types8::$ty, $field)
                    && field_size(|v: &types::$ty| &v.$field)
                        == field_size(|v: &types8::$ty| &v.$field),
                concat!(stringify!($ty), "::", stringify!($field), " moved in FFmpeg 8"),
            );
        )+};
    }
    macro_rules! same_values {
        ($($name:ident),+) => {$(
            assert!(
                types::$name as i64 == types8::$name as i64,
                concat!(stringify!($name), " changed in FFmpeg 8"),
            );
        )+};
    }
    same_fields!(AVCodecContext: opaque, extradata, extradata_size, flags, thread_type,
        thread_count, hw_device_ctx, get_format);
    same_fields!(AVFrame: data, linesize, width, height, format);
    same_fields!(AVPacket: data, size);
    // The harness's encoder (`encode.rs`); its AVCodecContext settings moved
    // in FFmpeg 8, so it writes them through the loaded version's layout.
    same_fields!(AVFrame: pts);
    same_fields!(AVPacket: pts, flags);
    same_values!(
        AV_CODEC_FLAG_GLOBAL_HEADER,
        AV_PKT_FLAG_KEY,
        AVCOL_RANGE_MPEG,
        AV_CODEC_FLAG_LOW_DELAY,
        AV_INPUT_BUFFER_PADDING_SIZE,
        FF_THREAD_SLICE,
        AV_CODEC_ID_H264,
        AV_CODEC_ID_HEVC,
        AV_HWDEVICE_TYPE_D3D11VA,
        AV_HWDEVICE_TYPE_VAAPI,
        AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
        AV_PIX_FMT_NONE,
        AV_PIX_FMT_NV12,
        AV_PIX_FMT_P010LE,
        AV_PIX_FMT_YUV420P,
        AV_PIX_FMT_YUV420P10LE,
        AV_PIX_FMT_YUV422P,
        AV_PIX_FMT_YUV444P,
        AV_PIX_FMT_YUVJ420P,
        AV_PIX_FMT_YUVJ422P,
        AV_PIX_FMT_YUVJ444P,
        AV_PIX_FMT_D3D11,
        AV_PIX_FMT_VAAPI,
        AV_PIX_FMT_VIDEOTOOLBOX
    );
};

pub(crate) struct Ffmpeg {
    /// libavcodec's major version, one of [`SUPPORTED`].
    pub avcodec_major: u32,
    pub avcodec: Avcodec,
    pub avutil: Avutil,
    /// Dependencies loaded first so the libraries' `@rpath` references
    /// resolve outside OBS; kept loaded with them.
    _preloaded: Vec<Library>,
}

/// One place FFmpeg may live: libavutil, then libraries libavcodec needs
/// that may not resolve by themselves, then libavcodec.
struct Candidate {
    preload: Vec<String>,
    avutil: String,
    avcodec: String,
}

fn candidates() -> Vec<Candidate> {
    let plain = |avutil: &str, avcodec: &str| Candidate {
        preload: Vec::new(),
        avutil: avutil.into(),
        avcodec: avcodec.into(),
    };
    if cfg!(target_os = "macos") {
        let obs = "/Applications/OBS.app/Contents/Frameworks";
        let brew = |prefix: &str, formula: &str, (codec, util): (u32, u32)| {
            plain(
                &format!("{prefix}/opt/{formula}/lib/libavutil.{util}.dylib"),
                &format!("{prefix}/opt/{formula}/lib/libavcodec.{codec}.dylib"),
            )
        };
        let mut candidates = vec![
            // Inside OBS: already loaded; the main executable's rpath finds it.
            plain("@rpath/libavutil.dylib", "@rpath/libavcodec.dylib"),
            // Outside OBS (tests): OBS's copy, its @rpath dependencies first.
            Candidate {
                preload: vec![
                    format!("{obs}/libswresample.dylib"),
                    format!("{obs}/libx264.dylib"),
                ],
                avutil: format!("{obs}/libavutil.dylib"),
                avcodec: format!("{obs}/libavcodec.dylib"),
            },
        ];
        for prefix in ["/opt/homebrew", "/usr/local"] {
            for (formula, versions) in [("ffmpeg@7", SUPPORTED[0]), ("ffmpeg@8", SUPPORTED[1])] {
                candidates.push(brew(prefix, formula, versions));
            }
        }
        candidates
    } else if cfg!(windows) {
        // OBS's bin folder is on the DLL search path of obs64.exe.
        SUPPORTED
            .iter()
            .map(|(codec, util)| {
                plain(
                    &format!("avutil-{util}.dll"),
                    &format!("avcodec-{codec}.dll"),
                )
            })
            .collect()
    } else {
        SUPPORTED
            .iter()
            .map(|(codec, util)| {
                plain(
                    &format!("libavutil.so.{util}"),
                    &format!("libavcodec.so.{codec}"),
                )
            })
            .collect()
    }
}

/// The loaded FFmpeg, or why there is none. Loaded once per process.
pub(crate) fn get() -> Result<&'static Ffmpeg, &'static str> {
    static FFMPEG: OnceLock<Result<Ffmpeg, String>> = OnceLock::new();
    FFMPEG.get_or_init(load).as_ref().map_err(String::as_str)
}

fn load() -> Result<Ffmpeg, String> {
    let candidates = candidates();
    let mut tried = Vec::new();
    // Pass 1: reuse FFmpeg already mapped into the host process (OBS) before
    // searching disk. Prevents loading FFmpeg 7 from PATH/system when OBS 33
    // already loaded FFmpeg 8 (or vice versa).
    for candidate in &candidates {
        if let Ok(ffmpeg) = load_one(candidate, true) {
            return Ok(ffmpeg);
        }
    }
    // Pass 2: load from disk (tests, harness, or lazy host).
    for candidate in &candidates {
        match load_one(candidate, false) {
            Ok(ffmpeg) => return Ok(ffmpeg),
            Err(e) => tried.push(format!("{}: {e}", candidate.avcodec)),
        }
    }
    Err(format!("FFmpeg 7 or 8 not found ({})", tried.join("; ")))
}

/// Opens a library only if it is already mapped into the current process.
///
/// # Safety
/// The caller ensures the library's symbols match the expected FFmpeg ABI.
unsafe fn open_already_loaded(path: &str) -> Result<Library, String> {
    #[cfg(windows)]
    {
        // SAFETY: `open_already_loaded` calls GetModuleHandleExW without
        // loading new modules from disk and increments the module refcount.
        unsafe { libloading::os::windows::Library::open_already_loaded(path) }
            .map(Library::from)
            .map_err(|e| e.to_string())
    }
    #[cfg(unix)]
    {
        // RTLD_NOLOAD is 0x10 on macOS/BSD and 0x4 on Linux (glibc/musl).
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        const RTLD_NOLOAD: std::os::raw::c_int = 0x10;
        #[cfg(target_os = "linux")]
        const RTLD_NOLOAD: std::os::raw::c_int = 0x4;

        let flags = libloading::os::unix::RTLD_LAZY | RTLD_NOLOAD;
        // SAFETY: RTLD_NOLOAD only returns a handle if the image is already
        // loaded in this process; it runs no new initialisers.
        unsafe { libloading::os::unix::Library::open(Some(path), flags) }
            .map(Library::from)
            .map_err(|e| e.to_string())
    }
}

fn load_one(candidate: &Candidate, already_loaded: bool) -> Result<Ffmpeg, String> {
    let open = |path: &str| -> Result<Library, String> {
        // SAFETY: loading a library runs its initialisers; these are FFmpeg's
        // own, which have no unusual ones. Every symbol is resolved now against
        // the signatures bindgen generated from the matching headers.
        if already_loaded {
            unsafe { open_already_loaded(path) }
        } else {
            unsafe { Library::new(path) }.map_err(|e| e.to_string())
        }
    };
    let avutil_lib = open(&candidate.avutil)?;
    let avutil = unsafe { Avutil::from_library(avutil_lib) }.map_err(|e| e.to_string())?;
    // Dependencies of libavcodec that themselves need libavutil, so they come
    // after it; an image loaded here satisfies a later `@rpath` reference.
    let mut preloaded = Vec::new();
    if !already_loaded {
        for path in &candidate.preload {
            // SAFETY: as above.
            if let Ok(library) = unsafe { Library::new(path) } {
                preloaded.push(library);
            }
        }
    }
    let avcodec_lib = open(&candidate.avcodec)?;
    let avcodec = unsafe { Avcodec::from_library(avcodec_lib) }.map_err(|e| e.to_string())?;
    // SAFETY: both functions take no arguments and only return a constant.
    let (codec_version, util_version) =
        unsafe { (avcodec.avcodec_version(), avutil.avutil_version()) };
    let found = (codec_version >> 16, util_version >> 16);
    if !SUPPORTED.contains(&found) {
        return Err(format!(
            "libavcodec {} and libavutil {}, need one of {SUPPORTED:?}",
            found.0, found.1
        ));
    }
    Ok(Ffmpeg {
        avcodec_major: found.0,
        avcodec,
        avutil,
        _preloaded: preloaded,
    })
}

/// `AVERROR(EAGAIN)`.
pub(crate) const EAGAIN: i32 = -(if cfg!(target_os = "macos") { 35 } else { 11 });
/// `AVERROR_EOF`: `-MKTAG('E','O','F',' ')`.
pub(crate) const EOF: i32 = -(i32::from_le_bytes(*b"EOF "));

impl Ffmpeg {
    /// FFmpeg's text for an error code.
    pub(crate) fn error_text(&self, code: i32) -> String {
        let mut buf = [0 as std::os::raw::c_char; 128];
        // SAFETY: `buf` is writable for its length; FFmpeg NUL-terminates.
        unsafe {
            self.avutil.av_strerror(code, buf.as_mut_ptr(), buf.len());
            std::ffi::CStr::from_ptr(buf.as_ptr())
                .to_string_lossy()
                .into_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_already_loaded_rejects_unloaded_libraries() {
        let result = unsafe { open_already_loaded("nonexistent_teleport_test_lib_999.dylib") };
        assert!(result.is_err());
    }

    #[test]
    fn already_loaded_pass_reuses_mapped_ffmpeg() {
        let Ok(_) = get() else {
            return;
        };
        // Once FFmpeg is mapped in this process, Pass 1 must find it without
        // needing to load anything new from disk.
        let found = candidates()
            .iter()
            .any(|candidate| load_one(candidate, true).is_ok());
        assert!(found, "expected already-loaded pass to find mapped FFmpeg");
    }
}

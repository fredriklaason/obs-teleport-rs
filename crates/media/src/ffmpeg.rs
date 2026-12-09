//! FFmpeg loaded at run time (docs/DESIGN.md §6, D10). The plugin runs inside OBS,
//! which already ships and loads FFmpeg 7 (libavcodec 61, libavutil 59) with
//! the platform's hardware decoders; this module finds that copy, checks its
//! major versions against the vendored headers, and never unloads it.
//! Any other version is reported as unavailable, and the stream falls back to
//! JPEG through negotiation.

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

mod avcodec {
    include!(concat!(env!("OUT_DIR"), "/ffmpeg_avcodec.rs"));
}

mod avutil {
    include!(concat!(env!("OUT_DIR"), "/ffmpeg_avutil.rs"));
}

pub(crate) use avcodec::Avcodec;
pub(crate) use avutil::Avutil;

/// Major versions the vendored headers describe.
const AVCODEC_MAJOR: u32 = 61;
const AVUTIL_MAJOR: u32 = 59;

pub(crate) struct Ffmpeg {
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
        let brew = |prefix: &str| {
            plain(
                &format!("{prefix}/opt/ffmpeg@7/lib/libavutil.59.dylib"),
                &format!("{prefix}/opt/ffmpeg@7/lib/libavcodec.61.dylib"),
            )
        };
        vec![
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
            brew("/opt/homebrew"),
            brew("/usr/local"),
        ]
    } else if cfg!(windows) {
        // OBS's bin folder is on the DLL search path of obs64.exe.
        vec![plain("avutil-59.dll", "avcodec-61.dll")]
    } else {
        vec![plain("libavutil.so.59", "libavcodec.so.61")]
    }
}

/// The loaded FFmpeg, or why there is none. Loaded once per process.
pub(crate) fn get() -> Result<&'static Ffmpeg, &'static str> {
    static FFMPEG: OnceLock<Result<Ffmpeg, String>> = OnceLock::new();
    FFMPEG.get_or_init(load).as_ref().map_err(String::as_str)
}

fn load() -> Result<Ffmpeg, String> {
    let mut tried = Vec::new();
    for candidate in candidates() {
        match load_one(&candidate) {
            Ok(ffmpeg) => return Ok(ffmpeg),
            Err(e) => tried.push(format!("{}: {e}", candidate.avcodec)),
        }
    }
    Err(format!("FFmpeg 7 not found ({})", tried.join("; ")))
}

fn load_one(candidate: &Candidate) -> Result<Ffmpeg, String> {
    // SAFETY: loading a library runs its initialisers; these are FFmpeg's
    // own, which have no unusual ones. Every symbol is resolved now against
    // the signatures bindgen generated from the matching headers.
    let avutil = unsafe { Avutil::new(&candidate.avutil) }.map_err(|e| e.to_string())?;
    // Dependencies of libavcodec that themselves need libavutil, so they come
    // after it; an image loaded here satisfies a later `@rpath` reference.
    let mut preloaded = Vec::new();
    for path in &candidate.preload {
        // SAFETY: as above.
        if let Ok(library) = unsafe { Library::new(path) } {
            preloaded.push(library);
        }
    }
    let avcodec = unsafe { Avcodec::new(&candidate.avcodec) }.map_err(|e| e.to_string())?;
    // SAFETY: both functions take no arguments and only return a constant.
    let (codec_version, util_version) =
        unsafe { (avcodec.avcodec_version(), avutil.avutil_version()) };
    if codec_version >> 16 != AVCODEC_MAJOR || util_version >> 16 != AVUTIL_MAJOR {
        return Err(format!(
            "libavcodec {} and libavutil {}, need {AVCODEC_MAJOR} and {AVUTIL_MAJOR}",
            codec_version >> 16,
            util_version >> 16
        ));
    }
    Ok(Ffmpeg {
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

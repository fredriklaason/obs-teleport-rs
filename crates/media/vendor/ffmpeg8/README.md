# FFmpeg 8.0.4 public headers

Headers from FFmpeg tag `n8.0.4` (commit 254f19d922331abe208bd4f0b7df0fb0d493fd4a),
LGPL 2.1 or later (`COPYING.LGPLv2.1`). The same files as `../ffmpeg7`;
`libavutil/avconfig.h` is that directory's hand-written copy.

OBS 33 ships FFmpeg 8 (libavcodec 62 / libavutil 60). `build.rs` generates
FFmpeg 8 types and function bindings from these headers only to check that
everything the decoder uses matches FFmpeg 7, so one set of bindings serves
both (see `../ffmpeg7/README.md`).

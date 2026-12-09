# Vendored headers

Only headers are vendored; nothing here is compiled into the plugin. Bindings
are generated from them by `crates/obs-sys/build.rs`.

| Path | Source | SHA-256 of the archive |
|---|---|---|
| `obs/libobs/**/*.h`, `obs/frontend/api/obs-frontend-api.h`, `obs/COPYING` | `https://github.com/obsproject/obs-studio/archive/refs/tags/32.0.0.tar.gz` (tag commit `aab5d99c46afe317fff4b46c974b9ea8f1ed0b23`) | `6c73099d53aee7b57faa624431891901d9c84b2d93e284d27799fdc33868d113` |
| `simde/x86/sse2.h` (MIT, licence in the file header) | `https://github.com/simd-everywhere/simde/releases/download/v0.8.2/simde-amalgamated-0.8.2.tar.xz` | `59068edc3420e75c5ff85ecfd80a77196fb3a151227a666cc20abb313a5360bf` |
| `stub/obsconfig.h` | Written here; replaces a file OBS generates at build time | n/a |

The OBS tag is the minimum supported OBS version (docs/DESIGN.md, decision O2).
`libobs/util/sse-intrin.h` includes simde on non-x86 targets, so bindgen needs it
on arm64.

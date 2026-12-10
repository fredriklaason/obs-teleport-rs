# Plan: NV12 from the GPU for Faster Frame Capture

**Status (2026-12-10):** not started.

Goal: Faster Frame Capture reads back NV12 that the GPU converted, at
the output size, instead of the BGRA canvas. That moves 2.7 times fewer
bytes off the GPU and under OBS's graphics context, roughly halves the
JPEG encode, and lets the setting work when the output is scaled from the
canvas.

## What exists today

- `obs::MainReadback` (`crates/obs/src/readback.rs`) registers a main
  rendered callback. Once per tick, while the main texture is the render
  target, it stages that texture (8-bit `GS_BGRA`, canvas size) into one
  of three `GS_BGRA` stage surfaces. A thread of its own maps the surface
  "Read Back After" (2 ms by default) later and copies it straight into
  a frame from the sender's pool (`obs::ReadbackSink`,
  `Sender::push_owned_video`).
- The plugin sends those frames as `PixelFormat::BgrxJfif`: the JPEG
  encoder converts BGRX to YCbCr 4:2:0 itself with JFIF's matrix (BT.601,
  full range), and the sender states that matrix
  (`crates/plugin/src/program.rs`, `start_readback`).
- It falls back to OBS's raw output, logging why, when the output is
  scaled from the canvas or the canvas is not 8-bit.
- What it costs now, measured (docs/PERFORMANCE.md, "Reading the frame
  back sooner" and "Faster Frame Capture"; 1080p60, macOS, OpenGL, M5
  Pro): graphics context held 0.2-0.3 ms p50 for the 8.3 MB copy, JPEG
  encode 1.0 ms p50 from BGRA against 0.55 ms from I420. NV12 now
  encodes like I420: its chroma is split per strip.
- OBS's own outputs get NV12 the same way this plan would: libobs scales
  the canvas to the output size (`render_output_texture`), converts it
  with `format_conversion.effect`'s `NV12_Y` and `NV12_UV` techniques
  into an R8 and an R8G8 texture (`render_convert_texture`, in
  `libobs/obs-video.c`), and stages those. The effect file ships with
  libobs and a plugin can find it with `obs_find_data_file`, as libobs
  does.
- The bindings allow only the `gs_` functions the readback uses now
  (`crates/obs-sys/build.rs`); textures, effects and drawing are not
  bound yet.

Corrections to the proposal:

- 10-bit and HDR canvases stay on the raw output. The proposal said GPU
  conversion would unlock them; JPEG is 8-bit and the encoder rejects
  P010 and I010 today. Making them work needs tone mapping to SDR, not
  conversion. Not planned.
- The 2.7× is bytes read back, not time saved. Mapping and copying 8 MB
  takes about 0.3 ms here, so the saving under the graphics context is
  about 0.2 ms at 1080p. The larger win is the encode, about 0.45 ms at
  1080p. Both grow with the frame, so 4K gains most.

## Phase 0: prototype in the smoke test

Build the conversion inside `cargo xtask smoke`'s readback prototype
first, where it can be checked against OBS's own output, before touching
the shipped path.

- In the rendered callback, render the main texture through
  `format_conversion.effect` into an R8 texture (width × height) and an
  R8G8 texture (half width × half height, rounded up), the way
  `render_convert_texture` does. Use the same uniforms: `color_vec0..2`
  from `video_format_get_parameters_for_format` for OBS's output colour
  space and range, `width_i`/`height_i` and the rest the techniques
  read. Save and restore the render target, viewport, projection and
  blend state around the passes, since OBS's render continues after the
  callback.
- Stage both textures into `GS_R8` and `GS_R8G8` stage surfaces, three
  of each, and map both on the readback thread.
- Compare each frame's planes byte for byte with OBS's raw NV12 output of
  the same tick, as the smoke already compares the BGRA prototype.
- Measure, against the BGRA prototype in the same run: time added to
  OBS's render by the callback (staging today: 0.3 ms p50), graphics
  context held, tick → frame in memory, and OBS's average render time
  and lagged frames.

Decision: go on to phase 1 if the planes match OBS's output (or differ
by at most one code value, with the cause found), and the callback adds
under 0.2 ms to OBS's render at 1080p. If OBS's own output does not
match bit for bit, find out why before shipping a second colour path.

## Phase 1: ship it for unscaled 8-bit canvases

- `MainReadback` gains a mode that does the conversion of phase 0.
  `ReadbackSink::buffer` names the format it fills, and gets one buffer
  per plane. `OwnedFrame` gets a planar counterpart of `packed_mut` that
  hands out both NV12 planes.
- The plugin pushes `PixelFormat::Nv12` frames stamped with OBS's output
  colour space and range, as the raw output's frames are, instead of
  `BgrxJfif` with JFIF's matrix. Receivers see what OBS's raw NV12 output
  would have sent.
- Keep the BGRA path behind the same setting until phase 1 is measured
  on Windows, then remove it.
- The minute log line says which path runs ("NV12 from the GPU") and keeps
  its timings.

Measure, before and after, with `cargo xtask smoke --release` at 1080p
and on a 4K canvas: tick → decoded at the receiver, graphics held, the
callback's time in OBS's render, sender CPU. Run three interleaved times;
the 1080p spread of tick → decoded (6.2-7.8 ms p50) is wider than the
expected saving, so also log encode time per frame.

Only someone with the hardware can test: Windows (Direct3D 11) on a
gaming PC with a game loading the GPU, where two maps instead of one may
wait on the GPU differently; OBS's Metal renderer on macOS.

## Phase 2: scaled outputs

- Before converting, scale the canvas to the output size with the scale
  filter set in OBS (bilinear, area, bicubic or Lanczos), into a texture
  of our own, as `render_output_texture` does; then convert that.
- Remove the fallback for scaled outputs; keep the one for 10-bit
  canvases.
- Compare against OBS's raw output for each scale filter in the smoke.
  Expect the callback's cost to grow with the scale pass; measure it.

## Not planned

- Reading OBS's own converted textures. They are made in the same tick,
  after the rendered callbacks, but they live in libobs's internal video
  mix (`obs-internal.h`), which plugins cannot reach through a stable
  API.
- A single NV12 texture (`gs_texture_create_nv12`). It exists only on
  Direct3D 11; two planes work everywhere.
- 4:4:4 for outputs set to I444. Faster Frame Capture codes 4:2:0 today
  as well; `Planar_*` techniques could add it later if anyone asks.
- 10-bit and HDR canvases, as above.

## Wire changes

None. NV12 frames code to standard JPEGs, as OBS's raw NV12 output does
now.

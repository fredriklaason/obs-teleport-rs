# Media fixtures

128×96, 10 frames at 30 fps, keyframe every 5 frames, no B-frames. Frame `n`
has luma `16 + 20n` and neutral chroma. Each file is a sequence of access
units: `keyframe: u8`, `len: u32` little-endian, then `len` bytes of Annex-B
data (an access unit delimiter first; parameter sets in band before each
keyframe).

Generated with FFmpeg 9.0.2 (libx264, libx265) from
`color=c=black:s=128x96:r=30,format=yuv420p,geq=lum=16+20*N:cb=128:cr=128`:

- `h264.packets`: `-c:v libx264 -preset ultrafast -tune zerolatency -bf 0 -g 5`
- `hevc.packets`: `-c:v libx265 -preset ultrafast -tune zerolatency -x265-params bframes=0:keyint=5`
- `hevc10.packets`: as `hevc`, after `-vf format=yuv420p10le` (Main 10)

The elementary streams were written with `-bsf:v h264_metadata=aud=insert` (or
`hevc_metadata`) and split at the delimiters.

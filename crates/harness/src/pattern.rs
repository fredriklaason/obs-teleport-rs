//! The frames a scenario sends: a test card (colour bars, gradients, fine
//! detail and chroma stripes) or a game-like scene, scrolling sideways, with
//! the frame index stamped as 32 blocks in a band at the bottom. The stamp survives JPEG, so the receiver side can tell which
//! frame it got and spot drops, repeats and reordering without any side
//! channel.
//!
//! The image is rendered once, wider than the frame, and each frame is a view
//! into it at a scroll offset, so a 4K run needs one image, not one per frame.

use engine::media::{FrameRef, PixelFormat, Plane};
use serde::Serialize;

/// What the frames show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scene {
    /// The test card: shows banding, blocking and chroma loss clearly.
    Card,
    /// Like a game: textured terrain with grain, hard-edged sprites, thin
    /// lines and HUD text, in a fast pan. JPEG codes each frame alone, so
    /// what costs bits and time is detail, not motion; the pan keeps every
    /// frame different and off the 8-pixel block grid.
    Game,
}

impl Scene {
    /// Pixels the view moves per frame, and how far it goes before it wraps.
    /// Both even, so 4:2:0 chroma stays aligned.
    fn motion(self) -> (u32, u32) {
        match self {
            Scene::Card => (8, 512),
            // 1320 px/s at 60 fps: a quick camera turn.
            Scene::Game => (22, 2048),
        }
    }
}
const STAMP_BITS: u32 = 32;
/// Blocks start this many block widths in from the left edge.
const STAMP_MARGIN: u32 = 2;

/// An RGBA image, row-major, no padding.
#[derive(Clone)]
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl Rgba {
    fn new(width: u32, height: u32) -> Self {
        Rgba {
            width,
            height,
            data: vec![0; width as usize * height as usize * 4],
        }
    }

    fn put(&mut self, x: u32, y: u32, px: [u8; 4]) {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        self.data[i..i + 4].copy_from_slice(&px);
    }

    pub fn has_alpha(&self) -> bool {
        self.data.as_chunks::<4>().0.iter().any(|px| px[3] != 255)
    }
}

pub struct Pattern {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    speed: u32,
    range: u32,
    planes: Vec<Vec<u8>>,
    linesizes: Vec<usize>,
}

impl Pattern {
    /// NV12, I420 or BGRA (with alpha) at an even size.
    pub fn new(scene: Scene, format: PixelFormat, width: u32, height: u32) -> Self {
        assert!(
            width.is_multiple_of(2) && height.is_multiple_of(2),
            "even sizes only"
        );
        let (speed, range) = scene.motion();
        let base_width = width + range;
        let image = match scene {
            Scene::Card => card(base_width, width, height, format == PixelFormat::Bgra),
            Scene::Game => game(base_width, height),
        };
        let (planes, linesizes) = convert(&image, format);
        Pattern {
            format,
            width,
            height,
            speed,
            range,
            planes,
            linesizes,
        }
    }

    fn offset(&self, index: u64) -> u32 {
        (index % u64::from(self.range)) as u32 * self.speed % self.range
    }

    /// Frame `index`: the card at its scroll offset with `index` stamped.
    pub fn frame(&mut self, index: u64) -> FrameRef<'_> {
        self.frame_at(index, index)
    }

    pub fn frame_at(&mut self, index: u64, motion: u64) -> FrameRef<'_> {
        let x = self.offset(motion);
        self.stamp(x, index as u32);
        let starts: Vec<usize> = match self.format {
            PixelFormat::Nv12 => vec![x as usize, x as usize],
            PixelFormat::I420 => vec![x as usize, x as usize / 2, x as usize / 2],
            _ => vec![x as usize * 4],
        };
        let planes: Vec<Plane<'_>> = self
            .planes
            .iter()
            .zip(&self.linesizes)
            .zip(starts)
            .map(|((data, &linesize), start)| Plane {
                data: &data[start..],
                linesize,
            })
            .collect();
        FrameRef::new(self.format, self.width, self.height, &planes).expect("valid pattern frame")
    }

    /// Frame `index` as RGBA, for comparing with what arrived.
    pub fn rgba(&mut self, index: u64) -> Rgba {
        to_rgba(&self.frame(index)).expect("pattern formats convert")
    }

    /// Writes the stamp band of the frame at offset `x`.
    fn stamp(&mut self, x: u32, value: u32) {
        let (w, h) = (self.width, self.height);
        let band = band_height(h);
        let block = block_width(w);
        let word = encode_stamp(value);
        let shade = |fx: u32| -> u8 {
            let i = fx / block;
            if (STAMP_MARGIN..STAMP_MARGIN + STAMP_BITS).contains(&i) {
                let bit = word >> (i - STAMP_MARGIN) & 1;
                // Leave a dark gap between blocks so blur cannot merge them.
                let edge = fx % block < block / 6 || fx % block >= block - block / 6;
                if bit == 1 && !edge { 255 } else { 0 }
            } else {
                128
            }
        };
        for y in h - band..h {
            match self.format {
                PixelFormat::Bgra => {
                    let row = &mut self.planes[0][y as usize * self.linesizes[0]..];
                    for fx in 0..w {
                        let v = shade(fx);
                        let i = (x + fx) as usize * 4;
                        row[i..i + 4].copy_from_slice(&[v, v, v, 255]);
                    }
                }
                _ => {
                    let row = &mut self.planes[0][y as usize * self.linesizes[0]..];
                    for fx in 0..w {
                        row[(x + fx) as usize] = rgb_to_yuv([shade(fx); 3])[0];
                    }
                }
            }
        }
    }
}

fn band_height(height: u32) -> u32 {
    (height / 18).max(16) & !1
}

fn block_width(width: u32) -> u32 {
    width / (STAMP_BITS + 2 * STAMP_MARGIN)
}

/// 24 bits of index and an 8-bit check, so a damaged stamp reads as none.
fn encode_stamp(index: u32) -> u32 {
    let index = index & 0xFF_FFFF;
    index | u32::from(check(index)) << 24
}

fn check(index: u32) -> u8 {
    (index ^ index >> 8 ^ index >> 16) as u8 ^ 0xA5
}

/// The index stamped on a received frame, or `None` if it cannot be read.
pub fn read_stamp(frame: &FrameRef<'_>) -> Option<u32> {
    let (w, h) = (frame.width(), frame.height());
    let band = band_height(h);
    let block = block_width(w);
    let y = h - band / 2;
    let luma = |x: u32| -> Option<u8> {
        let planes = frame.planes();
        match frame.format() {
            PixelFormat::Bgra | PixelFormat::Bgrx | PixelFormat::Rgba => {
                let p = &planes[0];
                let i = y as usize * p.linesize + x as usize * 4;
                let px = p.data.get(i..i + 3)?;
                Some(((u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2])) / 3) as u8)
            }
            _ => {
                let p = &planes[0];
                let v = *p.data.get(y as usize * p.linesize + x as usize)?;
                // Limited-range luma: 16 black, 235 white.
                Some(v)
            }
        }
    };
    let threshold = match frame.format() {
        PixelFormat::Bgra | PixelFormat::Bgrx | PixelFormat::Rgba => 128,
        _ => 126,
    };
    let mut word = 0u32;
    for i in 0..STAMP_BITS {
        let x = (STAMP_MARGIN + i) * block + block / 2;
        if luma(x)? > threshold {
            word |= 1 << i;
        }
    }
    let index = word & 0xFF_FFFF;
    (word >> 24 == u32::from(check(index))).then_some(index)
}

/// Renders the card `base_width` wide; patterns repeat every `period`
/// pixels so scrolling looks continuous.
fn card(base_width: u32, period: u32, height: u32, alpha: bool) -> Rgba {
    let mut img = Rgba::new(base_width, height);
    let bars_end = height / 6;
    let band_start = height - band_height(height);
    let tile = (period / 4).max(1);
    const BARS: [[u8; 3]; 8] = [
        [191, 191, 191],
        [191, 191, 0],
        [0, 191, 191],
        [0, 191, 0],
        [191, 0, 191],
        [191, 0, 0],
        [0, 0, 191],
        [16, 16, 16],
    ];
    for y in 0..height {
        for x in 0..base_width {
            let px = x % period;
            let rgb = if y < bars_end {
                BARS[(px * 8 / period) as usize % 8]
            } else if y >= band_start {
                [128, 128, 128]
            } else {
                let ty = y - bars_end;
                let th = band_start - bars_end;
                let tx = px % tile;
                match px / tile {
                    // Smooth colour gradient: banding and blocking show here.
                    0 => [
                        (255 * tx / tile) as u8,
                        (255 * ty / th) as u8,
                        (255 - 128 * (tx + ty) / (tile + th)) as u8,
                    ],
                    // Checkerboards, 2 px on top and 8 px below: fine detail.
                    1 => {
                        let size = if ty < th / 2 { 2 } else { 8 };
                        let on = (tx / size + ty / size).is_multiple_of(2);
                        if on { [235, 235, 235] } else { [20, 20, 20] }
                    }
                    // Zone plate: frequency rises toward the edges.
                    2 => {
                        let dx = tx as f32 - tile as f32 / 2.0;
                        let dy = ty as f32 - th as f32 / 2.0;
                        let k = std::f32::consts::PI / tile.max(th) as f32;
                        let v = 128.0 + 110.0 * ((dx * dx + dy * dy) * k).cos();
                        [v as u8; 3]
                    }
                    // Red and blue stripes 3 px wide: chroma subsampling.
                    _ => {
                        if ((tx + ty) / 3).is_multiple_of(2) {
                            [200, 30, 30]
                        } else {
                            [30, 30, 200]
                        }
                    }
                }
            };
            // Alpha: a sideways ramp from transparent to opaque over the
            // middle; bars and stamp stay opaque.
            let a = if alpha && y >= bars_end && y < band_start {
                (255 * px / period) as u8
            } else {
                255
            };
            img.put(x, y, [rgb[0], rgb[1], rgb[2], a]);
        }
    }
    img
}

/// A game-like world `width` wide: terrain, sprites, lines and HUD panels
/// above the grey stamp band. Deterministic, so every run sends the same.
fn game(width: u32, height: u32) -> Rgba {
    let band_start = height - band_height(height);
    // Scale features with the height, so 4K holds the same scene as 1080p.
    let unit = height as f32 / 1080.0;
    let mut img = Rgba::new(width, height);
    let rows = img.data.chunks_mut(width as usize * 4);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let per = (height as usize).div_ceil(threads);
    std::thread::scope(|scope| {
        let mut rows = rows.enumerate().collect::<Vec<_>>();
        while !rows.is_empty() {
            let chunk: Vec<_> = rows.drain(..per.min(rows.len())).collect();
            scope.spawn(move || {
                for (y, row) in chunk {
                    let y = y as u32;
                    for x in 0..width {
                        let rgb = if y >= band_start {
                            [128; 3]
                        } else {
                            terrain(x as f32 / unit, y as f32 / unit, x, y)
                        };
                        row[x as usize * 4..][..4].copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
                    }
                }
            });
        }
    });
    let mut rng = Lcg(0x5EED);
    let area = width as f32 * band_start as f32 / (unit * unit);
    // Sprites: saturated, hard-edged, outlined.
    for _ in 0..(area / 30_000.0) as u32 {
        let (cx, cy) = (rng.below(width), rng.below(band_start));
        let r = (12.0 + rng.unit() * 48.0) * unit;
        let colour = [
            rng.below(256) as u8,
            rng.below(256) as u8,
            rng.below(256) as u8,
        ];
        let round = rng.unit() < 0.5;
        let reach = r as i64 + 3;
        for dy in -reach..=reach {
            for dx in -reach..=reach {
                let (x, y) = (cx as i64 + dx, cy as i64 + dy);
                if x < 0 || y < 0 || x >= i64::from(width) || y >= i64::from(band_start) {
                    continue;
                }
                let d = if round {
                    ((dx * dx + dy * dy) as f32).sqrt()
                } else {
                    dx.abs().max(dy.abs()) as f32
                };
                let px = if d <= r - 2.0 * unit {
                    // Lit from the top left, with surface texture.
                    let shade = 1.15 - 0.5 * ((dx + dy) as f32 / (2.0 * r) + 0.5);
                    let rough = 0.85 + 0.3 * hash(x as i32, y as i32, 6);
                    colour.map(|c| (f32::from(c) * shade * rough).clamp(0.0, 255.0) as u8)
                } else if d <= r {
                    [10, 10, 10]
                } else {
                    continue;
                };
                img.put(x as u32, y as u32, [px[0], px[1], px[2], 255]);
            }
        }
    }
    // Thin dark lines: wires, branches, edges.
    for _ in 0..(area / 20_000.0) as u32 {
        let (mut x, mut y) = (rng.below(width) as f32, rng.below(band_start) as f32);
        let angle = rng.unit() * std::f32::consts::TAU;
        for _ in 0..(100.0 + rng.unit() * 300.0) as u32 {
            if x >= 0.0 && y >= 0.0 && (x as u32) < width && (y as u32) < band_start {
                img.put(x as u32, y as u32, [15, 15, 15, 255]);
            }
            x += angle.cos();
            y += angle.sin();
        }
    }
    // HUD panels: a dark box with lines of small white glyphs and a bar.
    let glyph = (2.0 * unit).max(1.0) as u32;
    let mut panel_x = 0;
    while panel_x + 400 * glyph / 2 < width {
        let (x0, y0) = (panel_x + 24 * glyph, 24 * glyph);
        let (pw, ph) = (200 * glyph, 60 * glyph);
        for y in y0..y0 + ph {
            for x in x0..(x0 + pw).min(width) {
                let i = (y as usize * width as usize + x as usize) * 4;
                for c in &mut img.data[i..i + 3] {
                    *c /= 3;
                }
            }
        }
        for line in 0..3 {
            for g in 0..28 {
                let bits = rng.below(1 << 15);
                for (k, (gx, gy)) in (0..15).map(|k| (k % 3, k / 3)).enumerate() {
                    if bits >> k & 1 == 0 {
                        continue;
                    }
                    for (sx, sy) in (0..glyph * glyph).map(|s| (s % glyph, s / glyph)) {
                        let x = x0 + (4 + g * 7 + gx) * glyph + sx;
                        let y = y0 + (4 + line * 12 + gy * 2) * glyph + sy;
                        img.put(x, y, [240, 240, 240, 255]);
                        img.put(x, y + glyph, [240, 240, 240, 255]);
                    }
                }
            }
        }
        for y in y0 + 44 * glyph..y0 + 52 * glyph {
            for x in x0 + 4 * glyph..x0 + 140 * glyph {
                img.put(x, y, [200, 30, 30, 255]);
            }
        }
        panel_x += 1024 * glyph / 2;
    }
    img
}

/// Terrain at scene position (`fx`, `fy`); `x`, `y` seed the per-pixel grain.
fn terrain(fx: f32, fy: f32, x: u32, y: u32) -> [u8; 3] {
    const GROUND: [[f32; 3]; 4] = [
        [38.0, 70.0, 30.0],
        [96.0, 140.0, 58.0],
        [132.0, 108.0, 72.0],
        [122.0, 118.0, 110.0],
    ];
    let region = fbm(fx / 320.0, fy / 320.0, 1, 4);
    let t = (region * 3.0).clamp(0.0, 2.999);
    let (i, f) = (t as usize, t.fract());
    // Leaves, gravel, bark: most of what a busy game frame costs to code.
    let detail =
        fbm(fx / 10.0, fy / 10.0, 2, 3) - 0.5 + 0.8 * (fbm(fx / 2.5, fy / 2.5, 5, 2) - 0.5);
    let light = 0.75 + 0.5 * fbm(fx / 90.0, fy / 90.0, 3, 2);
    let grain = (hash(x as i32, y as i32, 4) - 0.5) * 12.0;
    let mut out = [0u8; 3];
    for c in 0..3 {
        let base = GROUND[i][c] + (GROUND[i + 1][c] - GROUND[i][c]) * f;
        out[c] = (base * light + detail * 70.0 + grain).clamp(0.0, 255.0) as u8;
    }
    out
}

/// Fractal value noise in 0..1.
fn fbm(x: f32, y: f32, seed: u32, octaves: u32) -> f32 {
    let (mut sum, mut amp, mut freq, mut norm) = (0.0, 0.5, 1.0, 0.0);
    for o in 0..octaves {
        sum += amp * noise(x * freq, y * freq, seed * 16 + o);
        norm += amp;
        amp *= 0.5;
        freq *= 2.0;
    }
    sum / norm
}

fn noise(x: f32, y: f32, seed: u32) -> f32 {
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let (sx, sy) = (fx * fx * (3.0 - 2.0 * fx), fy * fy * (3.0 - 2.0 * fy));
    let (ix, iy) = (x0 as i32, y0 as i32);
    let top = hash(ix, iy, seed) + (hash(ix + 1, iy, seed) - hash(ix, iy, seed)) * sx;
    let bottom =
        hash(ix, iy + 1, seed) + (hash(ix + 1, iy + 1, seed) - hash(ix, iy + 1, seed)) * sx;
    top + (bottom - top) * sy
}

fn hash(x: i32, y: i32, seed: u32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x27D4_EB2D)
        ^ (y as u32).wrapping_mul(0x1656_67B1)
        ^ seed.wrapping_mul(0x9E37_79B9);
    h ^= h >> 15;
    h = h.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 13;
    h = h.wrapping_mul(0xC2B2_AE35);
    h ^= h >> 16;
    h as f32 / u32::MAX as f32
}

/// A small deterministic generator for placing things.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next() % n.max(1)
    }

    fn unit(&mut self) -> f32 {
        self.next() as f32 / (1u64 << 31) as f32
    }
}

/// BT.709 limited range.
fn rgb_to_yuv([r, g, b]: [u8; 3]) -> [u8; 3] {
    let (r, g, b) = (f32::from(r), f32::from(g), f32::from(b));
    let y = 16.0 + (0.2126 * r + 0.7152 * g + 0.0722 * b) * 219.0 / 255.0;
    let cb = 128.0 + (-0.1146 * r - 0.3854 * g + 0.5 * b) * 224.0 / 255.0;
    let cr = 128.0 + (0.5 * r - 0.4542 * g - 0.0458 * b) * 224.0 / 255.0;
    [y.round() as u8, cb.round() as u8, cr.round() as u8]
}

fn yuv_to_rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = (f32::from(y) - 16.0) * 255.0 / 219.0;
    let cb = (f32::from(cb) - 128.0) * 255.0 / 224.0;
    let cr = (f32::from(cr) - 128.0) * 255.0 / 224.0;
    let clamp = |v: f32| v.round().clamp(0.0, 255.0) as u8;
    [
        clamp(y + 1.5748 * cr),
        clamp(y - 0.1873 * cb - 0.4681 * cr),
        clamp(y + 1.8556 * cb),
    ]
}

fn convert(card: &Rgba, format: PixelFormat) -> (Vec<Vec<u8>>, Vec<usize>) {
    let (w, h) = (card.width as usize, card.height as usize);
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * w + x) * 4;
        [
            card.data[i],
            card.data[i + 1],
            card.data[i + 2],
            card.data[i + 3],
        ]
    };
    match format {
        PixelFormat::Bgra => {
            let mut out = vec![0; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let [r, g, b, a] = px(x, y);
                    out[(y * w + x) * 4..][..4].copy_from_slice(&[b, g, r, a]);
                }
            }
            (vec![out], vec![w * 4])
        }
        PixelFormat::Nv12 | PixelFormat::I420 => {
            let mut luma = vec![0; w * h];
            let (cw, ch) = (w / 2, h / 2);
            let mut cb = vec![0; cw * ch];
            let mut cr = vec![0; cw * ch];
            for y in 0..h {
                for x in 0..w {
                    let [r, g, b, _] = px(x, y);
                    luma[y * w + x] = rgb_to_yuv([r, g, b])[0];
                }
            }
            for y in 0..ch {
                for x in 0..cw {
                    let mut sum = [0u32; 3];
                    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        let [r, g, b, _] = px(2 * x + dx, 2 * y + dy);
                        for (s, v) in sum.iter_mut().zip([r, g, b]) {
                            *s += u32::from(v);
                        }
                    }
                    let avg = sum.map(|s| (s / 4) as u8);
                    let [_, u, v] = rgb_to_yuv(avg);
                    cb[y * cw + x] = u;
                    cr[y * cw + x] = v;
                }
            }
            if format == PixelFormat::Nv12 {
                let uv: Vec<u8> = cb.iter().zip(&cr).flat_map(|(&u, &v)| [u, v]).collect();
                (vec![luma, uv], vec![w, w])
            } else {
                (vec![luma, cb, cr], vec![w, cw, cw])
            }
        }
        other => panic!("the harness does not generate {other:?}"),
    }
}

/// Converts a frame to RGBA (limited-range BT.709 for YUV). `None` for
/// formats the harness does not read.
pub fn to_rgba(frame: &FrameRef<'_>) -> Option<Rgba> {
    let (w, h) = (frame.width(), frame.height());
    let planes = frame.planes();
    let at = |plane: usize, x: usize, y: usize| -> u8 {
        let p = &planes[plane];
        p.data[y * p.linesize + x]
    };
    let mut img = Rgba::new(w, h);
    for y in 0..h as usize {
        for x in 0..w as usize {
            let px = match frame.format() {
                PixelFormat::Bgra | PixelFormat::Bgrx => {
                    let p = &planes[0];
                    let i = y * p.linesize + x * 4;
                    let a = if frame.format() == PixelFormat::Bgra {
                        p.data[i + 3]
                    } else {
                        255
                    };
                    [p.data[i + 2], p.data[i + 1], p.data[i], a]
                }
                PixelFormat::Nv12 => {
                    let [r, g, b] = yuv_to_rgb(
                        at(0, x, y),
                        at(1, x / 2 * 2, y / 2),
                        at(1, x / 2 * 2 + 1, y / 2),
                    );
                    [r, g, b, 255]
                }
                format @ (PixelFormat::I420
                | PixelFormat::I40a
                | PixelFormat::I422
                | PixelFormat::I42a
                | PixelFormat::I444
                | PixelFormat::Yuva) => {
                    let (cx, cy) = match format {
                        PixelFormat::I420 | PixelFormat::I40a => (x / 2, y / 2),
                        PixelFormat::I422 | PixelFormat::I42a => (x / 2, y),
                        _ => (x, y),
                    };
                    let [r, g, b] = yuv_to_rgb(at(0, x, y), at(1, cx, cy), at(2, cx, cy));
                    let a = if format.has_alpha() { at(3, x, y) } else { 255 };
                    [r, g, b, a]
                }
                PixelFormat::Y800 => {
                    let [r, g, b] = yuv_to_rgb(at(0, x, y), 128, 128);
                    [r, g, b, 255]
                }
                _ => return None,
            };
            img.put(x as u32, y as u32, px);
        }
    }
    Some(img)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_reads_back_its_own_index() {
        for scene in [Scene::Card, Scene::Game] {
            for format in [PixelFormat::Nv12, PixelFormat::I420, PixelFormat::Bgra] {
                let mut pattern = Pattern::new(scene, format, 320, 180);
                for index in [0, 1, 63, 64, 12_345, 0xFF_FFFF] {
                    assert_eq!(
                        read_stamp(&pattern.frame(index)),
                        Some(index as u32),
                        "{scene:?} {format:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_damaged_stamp_reads_as_none() {
        let mut pattern = Pattern::new(Scene::Card, PixelFormat::I420, 320, 180);
        let frame = pattern.frame(77);
        let mut copy = engine::media::OwnedFrame::new();
        copy.copy_from(&frame);
        let frame = copy.as_frame_ref().unwrap();
        // Flip one block by painting the band's first block row white.
        let p = &frame.planes()[0];
        let mut luma = p.data.to_vec();
        let y = 180 - band_height(180) / 2;
        let x = STAMP_MARGIN * block_width(320) + block_width(320) / 2;
        luma[y as usize * p.linesize + x as usize] ^= 0xFF;
        let planes = [
            Plane {
                data: &luma,
                linesize: p.linesize,
            },
            frame.planes()[1],
            frame.planes()[2],
        ];
        let damaged = FrameRef::new(PixelFormat::I420, 320, 180, &planes).unwrap();
        assert_eq!(read_stamp(&damaged), None);
    }
}

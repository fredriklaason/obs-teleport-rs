//! The test card: colour bars, gradients, fine detail and chroma stripes that
//! scroll sideways, with the frame index stamped as 32 blocks in a band at
//! the bottom. The stamp survives JPEG, so the receiver side can tell which
//! frame it got and spot drops, repeats and reordering without any side
//! channel.
//!
//! The card is rendered once, wider than the frame, and each frame is a view
//! into it at a scroll offset, so a 4K run needs one image, not one per frame.

use engine::media::{FrameRef, PixelFormat, Plane};

/// How far the view scrolls before it wraps, in pixels.
const SCROLL_RANGE: u32 = 512;
/// Pixels per frame. Even, so 4:2:0 chroma stays aligned.
const SCROLL_SPEED: u32 = 8;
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
    planes: Vec<Vec<u8>>,
    linesizes: Vec<usize>,
}

impl Pattern {
    /// NV12, I420 or BGRA (with alpha) at an even size.
    pub fn new(format: PixelFormat, width: u32, height: u32) -> Self {
        assert!(
            width.is_multiple_of(2) && height.is_multiple_of(2),
            "even sizes only"
        );
        let base_width = width + SCROLL_RANGE;
        let card = card(base_width, width, height, format == PixelFormat::Bgra);
        let (planes, linesizes) = convert(&card, format);
        Pattern {
            format,
            width,
            height,
            planes,
            linesizes,
        }
    }

    fn offset(index: u64) -> u32 {
        (index as u32).wrapping_mul(SCROLL_SPEED) % SCROLL_RANGE
    }

    /// Frame `index`: the card at its scroll offset with `index` stamped.
    pub fn frame(&mut self, index: u64) -> FrameRef<'_> {
        let x = Self::offset(index);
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
        for format in [PixelFormat::Nv12, PixelFormat::I420, PixelFormat::Bgra] {
            let mut pattern = Pattern::new(format, 320, 180);
            for index in [0, 1, 63, 64, 12_345, 0xFF_FFFF] {
                assert_eq!(
                    read_stamp(&pattern.frame(index)),
                    Some(index as u32),
                    "{format:?}"
                );
            }
        }
    }

    #[test]
    fn a_damaged_stamp_reads_as_none() {
        let mut pattern = Pattern::new(PixelFormat::I420, 320, 180);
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

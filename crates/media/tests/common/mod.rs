//! Test images built in code: smooth gradients in any pixel format, with every
//! byte outside the image (row padding, the X/alpha byte, an odd width's last
//! packed Y1) set to high-contrast garbage that must not reach the output.

#![allow(dead_code)]

use media::{FrameRef, OwnedFrame, PixelFormat, Plane, format};

/// Bytes written wherever the source holds no image data.
const GARBAGE: [u8; 2] = [0x00, 0xFF];

/// A source frame's planes, each exactly `linesize * (rows - 1) + row_bytes`
/// bytes long.
pub struct Source {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub planes: Vec<Vec<u8>>,
    pub linesizes: Vec<usize>,
}

impl Source {
    pub fn frame(&self) -> FrameRef<'_> {
        let planes: Vec<Plane<'_>> = self
            .planes
            .iter()
            .zip(&self.linesizes)
            .map(|(data, &linesize)| Plane { data, linesize })
            .collect();
        FrameRef::new(self.format, self.width, self.height, &planes).expect("valid test frame")
    }
}

/// Smooth luma.
pub fn luma(x: usize, y: usize, w: usize, h: usize) -> u8 {
    (30 + 190 * (x + y) / (w + h)) as u8
}

/// Smooth Cb over a `cw`×`ch` chroma grid.
pub fn cb(x: usize, _y: usize, cw: usize, _ch: usize) -> u8 {
    (60 + 140 * x / cw) as u8
}

/// Smooth Cr over a `cw`×`ch` chroma grid.
pub fn cr(_x: usize, y: usize, _cw: usize, ch: usize) -> u8 {
    (200 - 140 * y / ch) as u8
}

/// Smooth alpha, from transparent at the top left to opaque at the bottom
/// right.
pub fn alpha(x: usize, y: usize, w: usize, h: usize) -> u8 {
    (255 * (x + y) / (w + h - 2).max(1)).min(255) as u8
}

/// Smooth R, G, B.
pub fn rgb(x: usize, y: usize, w: usize, h: usize) -> [u8; 3] {
    [
        (255 * x / w) as u8,
        (255 * y / h) as u8,
        (255 - 255 * (x + y) / (w + h)) as u8,
    ]
}

/// A gradient source; each plane's linesize is its row size plus `padding`.
pub fn gradient(format: PixelFormat, width: u32, height: u32, padding: usize) -> Source {
    let pixel = |x: usize, y: usize| rgb(x, y, width as usize, height as usize);
    build(format, width, height, padding, &pixel, false)
}

/// A source whose pixels `pixel` gives as (R, G, B), in any format: YUV
/// formats take JFIF's matrix of them, chroma from each block's top-left
/// pixel.
pub fn painted(
    format: PixelFormat,
    width: u32,
    height: u32,
    pixel: &dyn Fn(usize, usize) -> [u8; 3],
) -> Source {
    build(format, width, height, 0, pixel, true)
}

/// A source where every pixel is `color` (R, G, B).
pub fn solid_rgb(format: PixelFormat, width: u32, height: u32, color: [u8; 3]) -> Source {
    build(format, width, height, 0, &|_, _| color, true)
}

/// Where a source's samples come from.
struct Paint<'a> {
    pixel: &'a dyn Fn(usize, usize) -> [u8; 3],
    /// YUV samples from `pixel` too, else the gradient's [`luma`], [`cb`]
    /// and [`cr`].
    yuv: bool,
    w: usize,
    h: usize,
}

impl Paint<'_> {
    fn rgb(&self, x: usize, y: usize) -> [u8; 3] {
        (self.pixel)(x, y)
    }

    /// JFIF's Y, Cb, Cr of the pixel at (x, y).
    fn ycc(&self, x: usize, y: usize) -> [u8; 3] {
        let [r, g, b] = self.rgb(x, y).map(f64::from);
        [
            0.299 * r + 0.587 * g + 0.114 * b,
            128.0 - 0.168_736 * r - 0.331_264 * g + 0.5 * b,
            128.0 + 0.5 * r - 0.418_688 * g - 0.081_312 * b,
        ]
        .map(|v| v.round().clamp(0.0, 255.0) as u8)
    }

    /// The pixel under chroma sample (x, y) of a `cw`×`ch` grid.
    fn under(&self, x: usize, y: usize, cw: usize, ch: usize) -> (usize, usize) {
        let at = |v: usize, n: usize, full: usize| (v * full.div_ceil(n)).min(full - 1);
        (at(x, cw, self.w), at(y, ch, self.h))
    }

    fn luma(&self, x: usize, y: usize) -> u8 {
        if self.yuv {
            self.ycc(x, y)[0]
        } else {
            luma(x, y, self.w, self.h)
        }
    }

    fn cb(&self, x: usize, y: usize, cw: usize, ch: usize) -> u8 {
        if self.yuv {
            let (px, py) = self.under(x, y, cw, ch);
            self.ycc(px, py)[1]
        } else {
            cb(x, y, cw, ch)
        }
    }

    fn cr(&self, x: usize, y: usize, cw: usize, ch: usize) -> u8 {
        if self.yuv {
            let (px, py) = self.under(x, y, cw, ch);
            self.ycc(px, py)[2]
        } else {
            cr(x, y, cw, ch)
        }
    }
}

fn build(
    format: PixelFormat,
    width: u32,
    height: u32,
    padding: usize,
    pixel: &dyn Fn(usize, usize) -> [u8; 3],
    yuv: bool,
) -> Source {
    let (w, h) = (width as usize, height as usize);
    let paint = Paint { pixel, yuv, w, h };
    let (cw2, ch2) = (w.div_ceil(2), h.div_ceil(2));
    let mut planes = Vec::new();
    let mut linesizes = Vec::new();
    for plane in 0..format::plane_count(format) {
        let row_bytes = format::row_bytes(format, width, plane);
        let rows = format::plane_rows(format, height, plane);
        let linesize = row_bytes + padding;
        let mut data: Vec<u8> = (0..linesize * (rows - 1) + row_bytes)
            .map(|i| GARBAGE[i % 2])
            .collect();
        for y in 0..rows {
            let row = &mut data[y * linesize..y * linesize + row_bytes];
            fill_row(format, plane, row, y, w, h, cw2, ch2, &paint);
        }
        planes.push(data);
        linesizes.push(linesize);
    }
    Source {
        format,
        width,
        height,
        planes,
        linesizes,
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_row(
    format: PixelFormat,
    plane: usize,
    row: &mut [u8],
    y: usize,
    w: usize,
    h: usize,
    cw2: usize,
    ch2: usize,
    paint: &Paint<'_>,
) {
    use PixelFormat::*;
    match (format, plane) {
        (I40a | I42a | Yuva, 3) => {
            for (x, s) in row.iter_mut().enumerate() {
                *s = alpha(x, y, w, h);
            }
        }
        (I40a | I42a | Yuva, _) => {
            let colour = match format {
                I40a => I420,
                I42a => I422,
                _ => I444,
            };
            fill_row(colour, plane, row, y, w, h, cw2, ch2, paint);
        }
        (I420 | I422 | I444 | Nv12 | Y800, 0) => {
            for (x, s) in row.iter_mut().enumerate() {
                *s = paint.luma(x, y);
            }
        }
        (I420, 1) => row
            .iter_mut()
            .enumerate()
            .for_each(|(x, s)| *s = paint.cb(x, y, cw2, ch2)),
        (I420, 2) => row
            .iter_mut()
            .enumerate()
            .for_each(|(x, s)| *s = paint.cr(x, y, cw2, ch2)),
        (I422, 1) => row
            .iter_mut()
            .enumerate()
            .for_each(|(x, s)| *s = paint.cb(x, y, cw2, h)),
        (I422, 2) => row
            .iter_mut()
            .enumerate()
            .for_each(|(x, s)| *s = paint.cr(x, y, cw2, h)),
        (I444, 1) => row
            .iter_mut()
            .enumerate()
            .for_each(|(x, s)| *s = paint.cb(x, y, w, h)),
        (I444, 2) => row
            .iter_mut()
            .enumerate()
            .for_each(|(x, s)| *s = paint.cr(x, y, w, h)),
        (Nv12, 1) => {
            for (x, pair) in row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                pair[0] = paint.cb(x, y, cw2, ch2);
                pair[1] = paint.cr(x, y, cw2, ch2);
            }
        }
        (Yuy2 | Uyvy | Yvyu, 0) => {
            // Byte positions of Y0, U, Y1, V.
            let [y0, u, y1, v] = match format {
                Yuy2 => [0, 1, 2, 3],
                Uyvy => [1, 0, 3, 2],
                _ => [0, 3, 2, 1],
            };
            for (k, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[y0] = paint.luma(2 * k, y);
                if 2 * k + 1 < w {
                    px[y1] = paint.luma(2 * k + 1, y);
                }
                px[u] = paint.cb(k, y, cw2, h);
                px[v] = paint.cr(k, y, cw2, h);
            }
        }
        (Rgba | Bgra | Bgrx | BgrxJfif | Bgr3, 0) => {
            let (size, [r, g, b]) = match format {
                Rgba => (4, [0, 1, 2]),
                Bgr3 => (3, [2, 1, 0]),
                _ => (4, [2, 1, 0]),
            };
            for (x, px) in row.chunks_exact_mut(size).enumerate() {
                let [pr, pg, pb] = paint.rgb(x, y);
                px[r] = pr;
                px[g] = pg;
                px[b] = pb;
                if matches!(format, Rgba | Bgra) {
                    px[3] = alpha(x, y, w, h);
                }
            }
        }
        // 16-bit little-endian samples: P010 keeps 10 bits high, I010 low.
        (P010 | I010, 0) => {
            let shift = if format == P010 { 8 } else { 2 };
            for (x, s) in row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                *s = (u16::from(paint.luma(x, y)) << shift).to_le_bytes();
            }
        }
        (P010, 1) => {
            for (x, s) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let [b0, b1] = (u16::from(paint.cb(x, y, cw2, ch2)) << 8).to_le_bytes();
                let [r0, r1] = (u16::from(paint.cr(x, y, cw2, ch2)) << 8).to_le_bytes();
                *s = [b0, b1, r0, r1];
            }
        }
        (I010, 1 | 2) => {
            for (x, s) in row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let v = if plane == 1 {
                    paint.cb(x, y, cw2, ch2)
                } else {
                    paint.cr(x, y, cw2, ch2)
                };
                *s = (u16::from(v) << 2).to_le_bytes();
            }
        }
        _ => unreachable!("{format:?} has no plane {plane}"),
    }
}

/// The format a source decodes to.
pub fn decoded_format(format: PixelFormat) -> PixelFormat {
    use PixelFormat::*;
    match format {
        I420 | Nv12 | I40a => I420,
        I422 | Yuy2 | Uyvy | Yvyu | I42a => I422,
        I444 | Yuva => I444,
        Rgba | Bgra | Bgrx | Bgr3 => Bgrx,
        BgrxJfif => I420,
        Y800 => Y800,
        P010 | I010 => unreachable!("{format:?} is not a JPEG format"),
    }
}

/// Image samples of `source` in the order [`decoded_samples`] returns them
/// for its decoded format: Y, Cb, Cr planes, or B, G, R per pixel.
pub fn expected_samples(source: &Source) -> Vec<u8> {
    let (w, h) = (source.width as usize, source.height as usize);
    let target = decoded_format(source.format);
    let mut out = Vec::new();
    if source.format == PixelFormat::BgrxJfif {
        return jfif_samples(w, h);
    }
    if target == PixelFormat::Bgrx {
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = rgb(x, y, w, h);
                out.extend([b, g, r]);
            }
        }
        return out;
    }
    for y in 0..h {
        for x in 0..w {
            out.push(luma(x, y, w, h));
        }
    }
    if target == PixelFormat::Y800 {
        return out;
    }
    let cw = format::row_bytes(target, source.width, 1);
    let ch = format::plane_rows(target, source.height, 1);
    for chroma in [cb, cr] {
        for y in 0..ch {
            for x in 0..cw {
                out.push(chroma(x, y, cw, ch));
            }
        }
    }
    out
}

/// The I420 samples JFIF's BT.601 full-range matrix makes of the source's
/// RGB: Y per pixel, then Cb and Cr averaged over each 2×2 block.
fn jfif_samples(w: usize, h: usize) -> Vec<u8> {
    let ycc = |x: usize, y: usize| {
        let [r, g, b] = rgb(x, y, w, h).map(f64::from);
        [
            0.299 * r + 0.587 * g + 0.114 * b,
            128.0 - 0.168_736 * r - 0.331_264 * g + 0.5 * b,
            128.0 + 0.5 * r - 0.418_688 * g - 0.081_312 * b,
        ]
    };
    let byte = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    let mut out: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .map(|(x, y)| byte(ycc(x, y)[0]))
        .collect();
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for component in [1, 2] {
        for cy in 0..ch {
            for cx in 0..cw {
                let block: Vec<f64> = [(0, 0), (1, 0), (0, 1), (1, 1)]
                    .iter()
                    .map(|&(dx, dy)| ((2 * cx + dx).min(w - 1), (2 * cy + dy).min(h - 1)))
                    .map(|(x, y)| ycc(x, y)[component])
                    .collect();
                out.push(byte(block.iter().sum::<f64>() / 4.0));
            }
        }
    }
    out
}

/// Colour samples of a decoded frame, without padding, the X byte or alpha.
pub fn decoded_samples(frame: &OwnedFrame) -> Vec<u8> {
    let format = frame.format().expect("decoded frame");
    let mut out = Vec::new();
    // Colour planes only: alpha is checked by `decoded_alpha`.
    for index in 0..format::plane_count(format).min(3) {
        let plane = frame.plane(index).expect("plane");
        let row_bytes = format::row_bytes(format, frame.width(), index);
        for y in 0..format::plane_rows(format, frame.height(), index) {
            let row = &plane.data[y * plane.linesize..][..row_bytes];
            if matches!(format, PixelFormat::Bgrx | PixelFormat::Bgra) {
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .for_each(|px| out.extend(&px[..3]));
            } else {
                out.extend_from_slice(row);
            }
        }
    }
    out
}

/// Peak signal-to-noise ratio of `actual` against `expected`, in dB.
pub fn psnr(expected: &[u8], actual: &[u8]) -> f64 {
    assert_eq!(expected.len(), actual.len(), "sample counts differ");
    let sum: f64 = expected
        .iter()
        .zip(actual)
        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
        .sum();
    let mse = sum / expected.len() as f64;
    if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

/// The alpha a source should decode to, row by row.
pub fn expected_alpha(source: &Source) -> Vec<u8> {
    let (w, h) = (source.width as usize, source.height as usize);
    (0..h)
        .flat_map(|y| (0..w).map(move |x| alpha(x, y, w, h)))
        .collect()
}

/// The alpha of a decoded I40A, I42A, YUVA or BGRA frame, row by row.
pub fn decoded_alpha(frame: &OwnedFrame) -> Vec<u8> {
    let format = frame.format().expect("decoded frame");
    let (w, h) = (frame.width() as usize, frame.height() as usize);
    let mut out = Vec::new();
    if format == PixelFormat::Bgra {
        let plane = frame.plane(0).expect("plane");
        for y in 0..h {
            let row = &plane.data[y * plane.linesize..][..w * 4];
            out.extend(row.as_chunks::<4>().0.iter().map(|px| px[3]));
        }
        return out;
    }
    let plane = frame.plane(3).expect("alpha plane");
    for y in 0..h {
        out.extend_from_slice(&plane.data[y * plane.linesize..][..w]);
    }
    out
}

//! Single-pass baseline scan writer. Gather and transform one MCU, then
//! emit the non-zero coefficients using precombined Huffman and amplitude
//! bits. The header, integer transforms and byte stuffing are ordinary JPEG.

use super::transform::{Divisors, Rows};
use super::{EMPTY, Error, Handle, Huffman, Yuv, ZIGZAG, strips, teleport_planar_template};
use std::sync::OnceLock;

// Flush after 32 KiB and leave room for one more MCU. Even six blocks
// of 64 symbols of 27 bits plus a partial word fit in 512 words.
const CHUNK_WORDS: usize = 32 * 1024 / 4;
const SCRATCH_WORDS: usize = CHUNK_WORDS + 512;

/// (DC difference) and (zero run, signed AC amplitude) to a complete bit
/// string. Only the two sets of tables selected in planar.c can occur here.
/// Share the large lookups across every sender and lane.
struct Book {
    dc: Box<[u32; 4096]>,
    ac: Box<[u32; 16 * 2048]>,
    end: u32,
    zeros: u32,
}

impl Book {
    fn new(dc: &Huffman, ac: &Huffman) -> Self {
        // Store each length in the low five bits, followed by its code.
        fn codes(table: &Huffman) -> [u32; 256] {
            let mut out = [0; 256];
            table
                .codes(|code, width, symbol| {
                    out[usize::from(symbol)] = (code as u32) << 5 | width as u32;
                })
                .expect("built-in JPEG Huffman table");
            out
        }
        fn pack(codes: &[u32; 256], run: usize, value: i32) -> u32 {
            let n = 32 - value.unsigned_abs().leading_zeros();
            let magnitude = (value - i32::from(value < 0)) as u32 & ((1 << n) - 1);
            let code = codes[16 * run + n as usize];
            let bits = ((code >> 5) << n) | magnitude;
            (bits << 5) | ((code & 31) + n)
        }

        let dc = codes(dc);
        let ac = codes(ac);
        let mut lookup = vec![0; 16 * 2048];
        for (i, code) in lookup.iter_mut().enumerate() {
            *code = pack(&ac, i / 2048, (i % 2048) as i32 - 1024);
        }
        Self {
            dc: Box::new(std::array::from_fn(|i| pack(&dc, 0, i as i32 - 2048))),
            ac: lookup.into_boxed_slice().try_into().unwrap(),
            end: ac[0],
            zeros: ac[0xf0],
        }
    }

    fn for_quality(q: u8, tables: &[Huffman; 4]) -> &'static [Self; 2] {
        static BOOKS: [OnceLock<[Book; 2]>; 2] = [const { OnceLock::new() }; 2];
        let screen = (76..=95).contains(&q);
        BOOKS[usize::from(screen)].get_or_init(|| {
            let [y_dc, c_dc, y_ac, c_ac] = tables;
            [Book::new(y_dc, y_ac), Book::new(c_dc, c_ac)]
        })
    }
}

/// Up to 31 pending bits plus one symbol (at most 27 bits) fit in u64.
/// Write a speculative big-endian word after each symbol. Only advance
/// when it fills, avoiding a hard-to-predict branch on every coefficient.
struct Bits<'a> {
    out: &'a mut [[u8; 4]],
    words: usize,
    pending: u32,
    buffer: u64,
}

impl Bits<'_> {
    #[inline(always)]
    fn put(&mut self, code: u32) {
        let n = code & 31;
        self.buffer = (self.buffer << n) | u64::from(code >> 5);
        let total = self.pending + n;
        // When total < 32 the shift wraps and this slot is overwritten.
        let word = self.buffer.wrapping_shr(total.wrapping_sub(32)) as u32;
        self.out[self.words] = word.to_be_bytes();
        self.words += (total >> 5) as usize;
        self.pending = total & 31;
    }

    #[inline(always)]
    fn block(&mut self, block: &super::Block, nonzero: u64, book: &Book, last: &mut i16) {
        let dc = block.0[0];
        let mut mask = nonzero & !1;
        let delta = dc - *last;
        debug_assert!((-2047..=2047).contains(&delta));
        self.put(book.dc[(2048 + delta) as usize & 4095]);
        *last = dc;
        let mut previous = 0;
        while mask != 0 {
            let pos = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let coefficient = block.0[ZIGZAG[pos] as usize];
            let mut run = pos - previous - 1;
            previous = pos;
            while run >= 16 {
                self.put(book.zeros);
                run -= 16;
            }
            debug_assert!((-1023..=1023).contains(&coefficient));
            // Four run bits and eleven signed-amplitude index bits.
            let index = run * 2048 + (coefficient + 1024) as usize;
            self.put(book.ac[index & 0x7fff]);
        }
        if previous != 63 {
            self.put(book.end);
        }
    }

    // Escape marker prefixes in runs. Flushing complete words leaves
    // pending bits in the accumulator for the next chunk.
    #[inline]
    fn flush(&mut self, out: &mut Vec<u8>, n: usize, bound: usize) -> Option<()> {
        if out.len() + n + 2 > bound {
            return None;
        }
        let mut scan = &self.out.as_flattened()[..n];
        while let Some(i) = memchr::memchr(0xff, scan) {
            if out.len() + scan.len() + 3 > bound {
                return None;
            }
            out.extend_from_slice(&scan[..=i]);
            out.push(0);
            scan = &scan[i + 1..];
        }
        out.extend_from_slice(scan);
        self.words = 0;
        Some(())
    }

    fn finish(&mut self) -> usize {
        let n = self.pending;
        if n == 0 {
            return self.words * 4;
        }
        let padded = ((self.buffer as u32) << (32 - n)) | (u32::MAX >> n);
        self.out[self.words] = padded.to_be_bytes();
        self.words * 4 + n.div_ceil(8) as usize
    }
}

struct Template {
    quality: u8,
    sampling: (usize, usize),
    header: Vec<u8>,
    height_at: usize,
    quant: [Divisors; 2],
    books: &'static [Book; 2],
}

impl Template {
    fn new(handle: &Handle, quality: u8, sampling: (usize, usize)) -> Result<Self, Error> {
        let mut header = vec![0; 2048];
        let mut steps = [[0; 64]; 2];
        let mut codes = [Huffman::EMPTY; 4];
        // SAFETY: the exclusively owned encoder writes at most header.len()
        // bytes, two tables of 64 steps and four complete Huffman tables.
        let len = unsafe {
            teleport_planar_template(
                handle.0.as_ptr(),
                sampling.0 as i32,
                sampling.1 as i32,
                quality.into(),
                header.as_mut_ptr(),
                header.len(),
                steps.as_mut_ptr(),
                codes.as_mut_ptr(),
            )
        };
        header.truncate(len);
        let layout = strips::header(&header)
            .ok_or_else(|| Error::Codec("could not prepare planar JPEG tables".into()))?;
        header.truncate(layout.sos.1);
        Ok(Self {
            quality,
            sampling,
            header,
            height_at: layout.height_at,
            quant: [
                Divisors::new(&steps[0], quality, false),
                Divisors::new(&steps[1], quality, true),
            ],
            books: Book::for_quality(quality, &codes),
        })
    }

    fn scan(
        &self,
        image: &Yuv<'_>,
        width: usize,
        height: usize,
        raw: &mut [[u8; 4]],
        out: &mut Vec<u8>,
        bound: usize,
    ) -> Option<()> {
        let (h, v) = self.sampling;
        let [yd, cd] = &self.quant;
        let [yt, ct] = self.books;
        let mut bits = Bits {
            out: raw,
            words: 0,
            pending: 0,
            buffer: 0,
        };
        let mut last = [0; 3];
        let mut blocks = [EMPTY; 6];
        let mut masks = [0; 6];
        for y in (0..height).step_by(8 * v) {
            let top = Rows::new(image, 0, width, height, y);
            let bottom =
                (v == 2 && y + 8 < height).then(|| Rows::new(image, 0, width, height, y + 8));
            let chroma = |p| Rows::new(image, p, width / h, height.div_ceil(v), y / v);
            let cb = chroma(1);
            let cr = chroma(2);
            for x in (0..width / h).step_by(8) {
                if bits.words >= CHUNK_WORDS {
                    bits.flush(out, bits.words * 4, bound)?;
                }
                masks[0] = top.transform(x * h, yd, &mut blocks[0]);
                if h == 2 {
                    masks[1] = top.transform(x * h + 8, yd, &mut blocks[1]);
                }
                if let Some(bottom) = &bottom {
                    masks[2] = bottom.transform(x * h, yd, &mut blocks[2]);
                    masks[3] = bottom.transform(x * h + 8, yd, &mut blocks[3]);
                }
                masks[4] = cb.transform(x, cd, &mut blocks[4]);
                masks[5] = cr.transform(x, cd, &mut blocks[5]);

                for i in 0..h * v {
                    if i >= 2 && bottom.is_none() {
                        // Like libjpeg, pad a wholly absent bottom block
                        // with zero DC difference and no AC coefficients.
                        bits.put(yt.dc[2048]);
                        bits.put(yt.end);
                    } else {
                        bits.block(&blocks[i], masks[i], yt, &mut last[0]);
                    }
                }
                bits.block(&blocks[4], masks[4], ct, &mut last[1]);
                bits.block(&blocks[5], masks[5], ct, &mut last[2]);
            }
        }
        let n = bits.finish();
        bits.flush(out, n, bound)
    }
}

#[derive(Default)]
pub(super) struct Writer {
    template: Option<Box<Template>>,
    raw: Vec<[u8; 4]>,
}

impl Writer {
    pub(super) fn encode(
        &mut self,
        handle: &Handle,
        image: &Yuv<'_>,
        size: (usize, usize),
        quality: u8,
        out: &mut Vec<u8>,
        bound: usize,
    ) -> Result<(), Error> {
        let sampling = (image.subsamp.width(), image.subsamp.height());
        if self
            .template
            .as_ref()
            .is_none_or(|t| t.quality != quality || t.sampling != sampling)
        {
            self.template = Some(Box::new(Template::new(handle, quality, sampling)?));
        }
        let template = self.template.as_ref().unwrap();
        let (width, height) = size;
        if self.raw.is_empty() {
            self.raw
                .try_reserve_exact(SCRATCH_WORDS)
                .map_err(|e| Error::Codec(e.to_string()))?;
            self.raw.resize(SCRATCH_WORDS, [0; 4]);
        }
        let full = || Error::Codec("planar JPEG output too small".into());
        if template.header.len() + 2 > bound {
            return Err(full());
        }
        out.extend_from_slice(&template.header);
        let at = template.height_at;
        out[at..at + 2].copy_from_slice(&(height as u16).to_be_bytes());
        out[at + 2..at + 4].copy_from_slice(&(width as u16).to_be_bytes());
        template
            .scan(image, width, height, &mut self.raw, out, bound)
            .ok_or_else(full)?;
        out.extend_from_slice(&[0xff, 0xd9]);
        Ok(())
    }
}

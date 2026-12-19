//! Baseline, interleaved JPEG scans. Libjpeg has already validated the frame,
//! tables, sampling and output layout. We only consume the borrowed entropy
//! bytes. Any unsupported code, bad length or incomplete MCU gives the whole
//! strip back to the ordinary decoder, whose source hasn't advanced.

use super::{Block, EMPTY, Huffman, ZIGZAG};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::OnceLock;

const LOOKAHEAD: usize = 12;
const PREFIXES: usize = 1 << LOOKAHEAD;
const PADDING: usize = 16;

#[derive(Default)]
pub(super) struct Reader {
    tables: [Table; 4],
    shared: Option<&'static [Table; 4]>,
    bytes: Vec<u8>,
    blocks: Vec<Block>,
    #[cfg(test)]
    pub(super) completed: usize,
}

/// This borrow lasts for one synchronous call into planar.c.
pub(super) struct Scan<'a> {
    reader: &'a mut Reader,
    entropy: &'a [u8],
    bits: Bits,
    last_dc: [i16; 3],
}

impl Reader {
    pub(super) fn scan<'a>(&'a mut self, entropy: &'a [u8]) -> Scan<'a> {
        Scan {
            reader: self,
            entropy,
            bits: Bits::default(),
            last_dc: [0; 3],
        }
    }

    fn select_tables(&mut self, codes: &[Huffman; 4]) -> Option<()> {
        // Each set of lookup tables takes 96 KiB. Share two complete,
        // validated sets across lanes (normally standard and screen).
        // Bound the cache even when a sender changes tables every strip.
        static SHARED: [OnceLock<[Table; 4]>; 2] = [const { OnceLock::new() }; 2];
        for slot in &SHARED {
            if slot.get().is_none() {
                let mut tables: [Table; 4] = Default::default();
                load_tables(&mut tables, codes)?;
                let _ = slot.set(tables);
            }
            // Another lane may have populated the slot first. Always
            // match every code count and symbol against the parsed DHT.
            let tables = slot.get()?;
            if tables
                .iter()
                .zip(codes)
                .all(|(t, h)| t.source.as_ref() == Some(h))
            {
                self.shared = Some(tables);
                return Some(());
            }
        }
        self.shared = None;
        load_tables(&mut self.tables, codes)
    }

    fn start(&mut self, codes: &[Huffman; 4], mut src: &[u8]) -> Option<()> {
        // Cap retained scratch per lane. Large scans still work through libjpeg.
        if src.len() > 1 << 20 {
            return None;
        }
        self.select_tables(codes)?;

        // Remove stuffed zero bytes in one pass so refill is a single word
        // load. A marker inside a scan isn't part of this fast path.
        self.bytes.clear();
        self.bytes.try_reserve(src.len() + PADDING).ok()?;
        while let Some(i) = memchr::memchr(0xff, src) {
            if *src.get(i + 1)? != 0 {
                return None;
            }
            self.bytes.extend_from_slice(&src[..=i]);
            src = &src[i + 2..];
        }
        self.bytes.extend_from_slice(src);
        self.bytes.extend_from_slice(&[0xff; PADDING]);
        Some(())
    }
}

pub(super) type ReadBlocks =
    unsafe extern "C" fn(*mut c_void, *const Huffman, u32, u32, i32) -> *mut Block;

/// # Safety
/// `context` must point to the live, exclusively borrowed scan. On the first call
/// `tables` points to four initialized Huffman tables, on later calls it is
/// null. The C caller consumes each batch before asking for the next.
pub(super) unsafe extern "C" fn read_blocks(
    context: *mut c_void,
    tables: *const Huffman,
    luma: u32,
    columns: u32,
    last: i32,
) -> *mut Block {
    // SAFETY: see the lifetime and exclusivity requirements above.
    let scan = unsafe { &mut *context.cast::<Scan<'_>>() };
    // A panic must not leave the Rust callback. On any failure libjpeg
    // starts from the original scan, and the next strip starts a new block
    // buffer and bit reader. A table rebuild publishes its key last.
    let read = || {
        if !tables.is_null() {
            // SAFETY: copy_codes initializes all four tables including unused tails.
            let tables = unsafe { &*tables.cast::<[Huffman; 4]>() };
            scan.reader.start(tables, scan.entropy)?;
        }
        scan.decode_blocks(luma as usize, columns as usize, last != 0)?;
        Some(scan.reader.blocks.as_mut_ptr())
    };
    catch_unwind(AssertUnwindSafe(read))
        .ok()
        .flatten()
        .unwrap_or(ptr::null_mut())
}

impl Scan<'_> {
    fn decode_blocks(&mut self, luma: usize, columns: usize, last: bool) -> Option<()> {
        if !(1..=4).contains(&luma) || !(1..=24).contains(&columns) {
            return None;
        }
        let total = columns * (luma + 2);
        let Reader {
            tables,
            shared,
            bytes,
            blocks,
            ..
        } = &mut *self.reader;
        blocks.clear();
        blocks.try_reserve_exact(total).ok()?;
        blocks.resize(total, EMPTY);
        let [y_dc, c_dc, y_ac, c_ac] = shared.unwrap_or(tables);
        let mut bits = self.bits;
        for mcu in blocks.chunks_exact_mut(luma + 2) {
            let (y, chroma) = mcu.split_at_mut(luma);
            for block in y {
                bits.block(bytes, y_dc, y_ac, &mut self.last_dc[0], block)?;
            }
            for (block, dc) in chroma.iter_mut().zip(&mut self.last_dc[1..]) {
                bits.block(bytes, c_dc, c_ac, dc, block)?;
            }
        }
        // Padding permits speculative lookahead, never actual consumption.
        // After the final block there can be at most seven one bits.
        let used = bits.at * 8 - bits.available as usize;
        let remaining = ((bytes.len() - PADDING) * 8).checked_sub(used)?;
        if last && (remaining > 7 || bits.word.leading_ones() < remaining as u32) {
            return None;
        }
        #[cfg(test)]
        if last {
            self.reader.completed += 1;
        }
        self.bits = bits;
        Some(())
    }
}

/// A short prefix includes both the code and its signed amplitude. For a
/// longer one, `bits` is the total length and `value` holds the code length.
/// Zero bits means even the Huffman code didn't fit.
#[derive(Clone, Copy, Default)]
struct Symbol {
    bits: u8,
    advance: u8,
    value: i16,
}

/// A 12-bit prefix often covers two small AC values, or a value followed by
/// end-of-block. Keep the two signed bytes and two advances in a single load.
/// Layout from low to high: length (5), advances (5 each), end flag, values.
/// With one value the second write repeats it at the same position.
#[derive(Clone, Copy, Default)]
struct Pair(u32);

impl Pair {
    const END: u32 = 1 << 15;

    fn at(singles: &[Symbol], prefix: usize) -> Self {
        let a = singles[prefix];
        if a.bits == 0 || a.bits as usize > LOOKAHEAD || i8::try_from(a.value).is_err() {
            return Self(0);
        }
        let first = u32::from(a.value as u8) << 16 | u32::from(a.advance) << 5;
        let b = singles[(prefix << a.bits) & (PREFIXES - 1)];
        let length = a.bits + b.bits;
        if a.advance == 0
            || b.bits == 0
            || length as usize > LOOKAHEAD
            || i8::try_from(b.value).is_err()
        {
            return Self(first | u32::from(a.bits) | u32::from(a.value as u8) << 24);
        }
        if b.advance == 0 {
            return Self(first | u32::from(length) | Self::END | u32::from(a.value as u8) << 24);
        }
        Self(
            first | u32::from(length) | u32::from(b.advance) << 10 | u32::from(b.value as u8) << 24,
        )
    }
}

#[derive(Default)]
struct Table {
    source: Option<Huffman>,
    singles: Vec<Symbol>,
    pairs: Vec<Pair>,
    // Last canonical code at each length and code-to-symbol index adjustment.
    maximum: [i32; 17],
    offset: [i32; 17],
}

fn load_tables(tables: &mut [Table; 4], codes: &[Huffman; 4]) -> Option<()> {
    for (i, (table, raw)) in tables.iter_mut().zip(codes).enumerate() {
        table.load(raw, i < 2)?;
    }
    Some(())
}

impl Table {
    fn load(&mut self, raw: &Huffman, dc: bool) -> Option<()> {
        if self.source.as_ref() == Some(raw) {
            return Some(());
        }
        // A failed rebuild must never make this cache hit on the old DHT.
        self.source = None;
        self.singles.clear();
        self.singles.resize(PREFIXES, Symbol::default());
        let mut index = 0;
        self.maximum.fill(-1);
        let mut valid = true;
        raw.codes(|code, width, symbol| {
            let size = usize::from(symbol & 15);
            if (dc && symbol > 11)
                || (!dc && (size > 10 || (size == 0 && !matches!(symbol, 0 | 0xf0))))
            {
                valid = false;
                return;
            }
            self.maximum[width] = code as i32;
            self.offset[width] = index - code as i32;
            index += 1;
            if width > LOOKAHEAD {
                return;
            }
            let advance = if symbol == 0 { 0 } else { (symbol >> 4) + 1 };
            let bits = (width + size) as u8;
            let start = code << (LOOKAHEAD - width);
            let end = (code + 1) << (LOOKAHEAD - width);
            if width + size > LOOKAHEAD {
                self.singles[start..end].fill(Symbol {
                    advance,
                    bits,
                    value: width as i16,
                });
            } else {
                for (tail, slot) in self.singles[start..end].iter_mut().enumerate() {
                    let amplitude = tail >> (LOOKAHEAD - width - size);
                    let value = extend(amplitude as u32, size as u32);
                    *slot = Symbol {
                        advance,
                        bits,
                        value,
                    };
                }
            }
        })?;
        if !valid {
            return None;
        }
        if !dc {
            self.pairs.clear();
            self.pairs
                .extend((0..PREFIXES).map(|p| Pair::at(&self.singles, p)));
        }
        self.source = Some(*raw);
        Some(())
    }
}

// JPEG represents negative amplitudes by complementing the magnitude bits.
#[inline]
fn extend(bits: u32, size: u32) -> i16 {
    if size != 0 && bits < (1 << (size - 1)) {
        (bits as i32 + 1 - (1 << size)) as i16
    } else {
        bits as i16
    }
}

#[derive(Default, Clone, Copy)]
struct Bits {
    word: u64,
    available: u32,
    at: usize,
}

impl Bits {
    #[inline(always)]
    fn refill(&mut self, bytes: &[u8]) -> Option<()> {
        // At most a 16-bit code and 11 amplitude bits. Load only when
        // needed, advancing by whole bytes. The next load overlaps any
        // partial byte at the bottom of the word with the same bits.
        if self.available < 27 {
            let next = bytes.get(self.at..self.at + 8)?;
            self.word |= u64::from_be_bytes(next.try_into().ok()?) >> self.available;
            self.at += ((63 - self.available) >> 3) as usize;
            self.available |= 56;
        }
        Some(())
    }

    #[inline(always)]
    fn take(&mut self, n: u32) {
        self.word <<= n;
        self.available -= n;
    }

    #[inline(always)]
    fn prefix(self) -> usize {
        (self.word >> (64 - LOOKAHEAD)) as usize
    }

    #[inline(always)]
    fn symbol(&mut self, table: &Table) -> Option<(usize, i16)> {
        let s = table.singles[self.prefix()];
        if s.bits != 0 && s.bits as usize <= LOOKAHEAD {
            self.take(s.bits.into());
            return Some((s.advance as usize, s.value));
        }
        let (width, size, advance) = if s.bits != 0 {
            let width = s.value as u32;
            (width, u32::from(s.bits) - width, s.advance)
        } else {
            let mut k = LOOKAHEAD + 1;
            while k <= 16 && (self.word >> (64 - k)) as i32 > table.maximum[k] {
                k += 1;
            }
            if k > 16 {
                return None;
            }
            let i = (table.offset[k] + (self.word >> (64 - k)) as i32) as usize;
            let symbol = *table.source.as_ref()?.values.get(i)?;
            (
                k as u32,
                u32::from(symbol & 15),
                if symbol == 0 { 0 } else { (symbol >> 4) + 1 },
            )
        };
        let value = if size == 0 {
            0
        } else {
            extend(((self.word << width) >> (64 - size)) as u32, size)
        };
        self.take(width + size);
        Some((advance as usize, value))
    }

    #[inline(always)]
    fn block(
        &mut self,
        src: &[u8],
        dc: &Table,
        ac: &Table,
        last: &mut i16,
        block: &mut Block,
    ) -> Option<()> {
        self.refill(src)?;
        let (_, difference) = self.symbol(dc)?;
        let sum = *last + difference;
        if !(-2048..=2047).contains(&sum) {
            return None;
        }
        *last = sum;
        block.0[0] = sum;
        let mut k = 0;
        while k < 63 {
            self.refill(src)?;
            let pair = ac.pairs[self.prefix()].0;
            let next = k + ((pair >> 5) & 31) as usize;
            // Do not eat a second code from the following block if the
            // first coefficient lands on the very last zigzag position.
            if pair == 0 || next >= 63 {
                let (advance, value) = self.symbol(ac)?;
                if advance == 0 {
                    break;
                }
                k += advance;
                block.0[*ZIGZAG.get(k)? as usize] = value;
            } else {
                self.take(pair & 31);
                if k == next {
                    break;
                }
                block.0[ZIGZAG[next] as usize] = (pair >> 16) as i8 as i16;
                k = next + ((pair >> 10) & 31) as usize;
                block.0[*ZIGZAG.get(k)? as usize] = (pair >> 24) as i8 as i16;
                if pair & Pair::END != 0 {
                    break;
                }
            }
        }
        if k == 0 {
            // Out-of-band sentinel consumed by read_scan in planar.c.
            block.0[1] = i16::MIN;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_codes_and_zero_runs_can_reach_the_last_coefficient_without_an_eob() {
        // A 4:4:4 MCU with deliberately unusual but valid baseline codes.
        // The last luma coefficient is followed immediately by chroma DC.
        let mut dc = Huffman::EMPTY;
        dc.counts[15] = 2;
        dc.values[1] = 11;
        let mut ac = Huffman::EMPTY;
        ac.counts[0] = 1;
        ac.counts[1] = 1;
        ac.counts[15] = 2;
        ac.values[..4].copy_from_slice(&[0xf0, 0xe1, 0, 10]);
        let tables = [dc, dc, ac, ac];
        let bits = concat!(
            "0000000000000001",
            "11111111111", // +2047
            "000",
            "10",
            "1", // 48+14 zeros, +1
            "0000000000000001",
            "00000000000", // -2047
            "1100000000000001",
            "0000000000",       // -1023
            "1100000000000000", // EOB
            "0000000000000000", // DC 0
            "1100000000000000", // EOB
            "11",               // pad to a byte
        );
        assert_eq!(bits.len() % 8, 0);
        let mut bytes = Vec::new();
        for chunk in bits.as_bytes().as_chunks::<8>().0 {
            let byte = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 2).unwrap();
            bytes.push(byte);
            if byte == 0xff {
                bytes.push(0);
            }
        }
        let mut reader = Reader::default();
        reader.start(&tables, &bytes).unwrap();
        reader.scan(&bytes).decode_blocks(1, 1, true).unwrap();
        let [y, cb, cr] = reader.blocks.as_slice() else {
            panic!("expected exactly one MCU");
        };
        assert_eq!((y.0[0], y.0[63]), (2047, 1));
        assert!(y.0[1..63].iter().all(|v| *v == 0));
        assert_eq!((cb.0[0], cb.0[1]), (-2047, -1023));
        assert_eq!((cr.0[0], cr.0[1]), (0, i16::MIN));

        bytes.pop();
        reader.start(&tables, &bytes).unwrap();
        assert!(reader.scan(&bytes).decode_blocks(1, 1, true).is_none());
    }

    #[test]
    fn alternating_more_codebooks_than_shared_slots_preserves_each_scan() {
        let mut reader = Reader::default();
        for size in [0, 1, 2, 3, 4, 1, 0, 4, 3, 2] {
            // Every table has the same one-bit code. Only its luma DC
            // symbol changes. All other coefficients are zero.
            let mut raw = Huffman::EMPTY;
            raw.counts[0] = 1;
            let mut tables = [raw; 4];
            tables[0].values[0] = size;
            let mut bits = format!("0{}00000", "1".repeat(usize::from(size)));
            while !bits.len().is_multiple_of(8) {
                bits.push('1');
            }
            let bytes: Vec<_> = bits
                .as_bytes()
                .as_chunks::<8>()
                .0
                .iter()
                .map(|s| u8::from_str_radix(std::str::from_utf8(s).unwrap(), 2).unwrap())
                .collect();
            reader.start(&tables, &bytes).unwrap();
            reader.scan(&bytes).decode_blocks(1, 1, true).unwrap();
            assert_eq!(reader.blocks[0].0[0], (1 << size) - 1);
            assert_eq!(reader.blocks[1].0[0], 0);
            assert_eq!(reader.blocks[2].0[0], 0);
        }
    }

    #[test]
    fn a_rejected_table_cannot_poison_the_next_strip() {
        let mut eob = Huffman::EMPTY;
        eob.counts[0] = 1;
        let tables = [eob; 4];
        let mut reader = Reader::default();
        for (index, invalid) in [(0, 12), (1, 255), (2, 0x10), (3, 0x0b)] {
            reader.start(&tables, &[3]).unwrap();
            let mut bad = tables;
            bad[index].values[0] = invalid;
            assert!(reader.start(&bad, &[3]).is_none());
            reader.start(&tables, &[3]).unwrap();
            reader.scan(&[3]).decode_blocks(1, 1, true).unwrap();
        }
        for input in [&[][..], &[0], &[3, 0]] {
            reader.start(&tables, input).unwrap();
            assert!(reader.scan(input).decode_blocks(1, 1, true).is_none());
        }
    }
}

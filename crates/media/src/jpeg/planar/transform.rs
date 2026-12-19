//! 8-bit, accurate integer DCT and quantization from the same static
//! libjpeg-turbo as planar.c. No private compressor structure is accessed.

use super::{Block, EMPTY, Yuv, ZIGZAG};

// jsimddct.h in the pinned SIMD build. These kernels take aligned buffers,
// do not retain them and cannot call libjpeg's error handler.
unsafe extern "C" {
    fn teleport_planar_simd() -> i32;
    fn jsimd_fdct_islow(data: *mut i16);
    fn jsimd_quantize(out: *mut i16, divisors: *const i16, data: *mut i16);
}

pub(super) fn available() -> bool {
    // SAFETY: the dispatch checks take no arguments. Run them on the
    // calling thread, as the library caches CPU features per thread.
    unsafe { teleport_planar_simd() != 0 }
}

/// libjpeg-turbo 3.1 jcdctmgr.c, 16-bit SIMD layout. The accurate forward
/// transform scales coefficients by eight. Division by 8*step becomes
/// (abs(coefficient) + correction) * reciprocal, then a right shift.
/// x86 needs the scale plane and Arm uses the shift plane.
#[repr(C, align(32))]
struct Table([i16; 256]);

impl Table {
    fn new(steps: &[u16; 64], threshold: impl Fn(usize) -> u32) -> Self {
        let mut table = Self([0; 256]);
        for (i, step) in steps.iter().copied().enumerate() {
            let divisor = 8 * u32::from(step);
            let mut shift = 16 + divisor.ilog2();
            let mut reciprocal = (1 << shift) / divisor;
            let remainder = (1 << shift) % divisor;
            let mut correction = divisor / 2;
            if remainder == 0 {
                reciprocal >>= 1;
                shift -= 1;
            } else if remainder <= divisor / 2 {
                correction += 1;
            } else {
                reciprocal += 1;
            }
            table.0[i] = reciprocal as i16;
            // Express the extra fraction of a step in 1/256ths. A
            // threshold of zero is libjpeg's normal nearest rounding.
            let extra = (divisor * threshold(i) + 128) / 256;
            table.0[i + 64] = (correction - extra) as i16;
            table.0[i + 128] = (1u32 << (32 - shift)) as i16;
            table.0[i + 192] = (shift - 16) as i16;
        }
        table
    }

    fn flat_dc(&self, sample: u8) -> i16 {
        let dc = (i32::from(sample) - 128) * 64;
        let magnitude = dc.unsigned_abs() + self.0[64] as u32;
        let q = (magnitude * u32::from(self.0[0] as u16)) >> (self.0[192] + 16);
        (dc.signum() * q as i32) as i16
    }
}

/// Keep more small coefficients in low-contrast blocks, where rounding
/// noise can erase a gradient. The DQT stays the same for the whole frame.
/// Only the encoder's decision to round up changes, never the DC value.
pub(super) struct Divisors {
    detail: Table,
    smooth: Table,
}

impl Divisors {
    pub(super) fn new(steps: &[u16; 64], quality: u8, chroma: bool) -> Self {
        let q = u32::from(quality);
        let (weight, scale) = match q {
            76..=90 => ((q - 75).pow(2), 225),
            91..=95 => (97 - q, 7),
            _ => (0, 1),
        };
        let scaled = |value| (value * weight + scale / 2) / scale;
        // Fractions of a step at Q90, tapered off towards the stock
        // settings. Retain more of the finest luma patterns (thin lines
        // and small text) and round almost normally on smooth gradients.
        let mut detail = Table::new(steps, |i| {
            scaled(match (chroma, i / 8 + i % 8) {
                (_, 0) => 0,
                (true, _) => 33,
                (_, 1..=8) => 38,
                _ => 30,
            })
        });
        if !chroma {
            // Rounding small AC values towards zero also weakens strong
            // edges. Compensate in the reciprocal plane (up to 1% at
            // Q90), without a filter pass or a change to DC or gradients.
            let gain = scaled(10);
            for factor in &mut detail.0[1..64] {
                let base = u32::from(*factor as u16);
                *factor = ((base * (1000 + gain) + 500) / 1000).min(u16::MAX.into()) as i16;
            }
        }
        let smooth = Table::new(steps, |i| {
            if i == 0 {
                0
            } else {
                scaled(if chroma { 15 } else { 4 })
            }
        });
        Self { detail, smooth }
    }
}

/// All eight rows have the same checked width, even at the bottom of a
/// partial strip or when the source has padding or a nonzero tile offset.
pub(super) struct Rows<'a>([&'a [u8]; 8]);

impl<'a> Rows<'a> {
    pub(super) fn new(
        image: &Yuv<'a>,
        plane: usize,
        width: usize,
        height: usize,
        y: usize,
    ) -> Self {
        Self(std::array::from_fn(|r| {
            let at = (y + r).min(height - 1) * image.strides[plane];
            &image.planes[plane][at..at + width]
        }))
    }

    /// Return the nonzero mask in zigzag order. Only entries in that mask
    /// and the DC value are subsequently read.
    #[inline(always)]
    pub(super) fn transform(&self, x: usize, divisors: &Divisors, out: &mut Block) -> u64 {
        let mut work = EMPTY;
        let (low, high) = self.load(x, &mut work);
        if low == high {
            out.0[0] = divisors.detail.flat_dc(low);
            return 0;
        }
        let table = if high - low <= 8 {
            &divisors.smooth
        } else {
            &divisors.detail
        };
        // SAFETY: available() selected these kernels. Both blocks and
        // all four divisor planes are aligned, complete and disjoint.
        unsafe {
            jsimd_fdct_islow(work.0.as_mut_ptr());
            jsimd_quantize(out.0.as_mut_ptr(), table.0.as_ptr(), work.0.as_mut_ptr());
        }
        nonzero(out)
    }

    // Compute the range while widening and centring the same eight rows.
    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    fn load(&self, x: usize, work: &mut Block) -> (u8, u8) {
        assert!(self.0[0].len().saturating_sub(x) >= 8);
        use std::arch::aarch64::*;
        // SAFETY: every row is as wide as the first, checked above.
        // Each 8-byte load produces one complete row in the aligned block.
        unsafe {
            let pixels: [uint8x8_t; 8] =
                std::array::from_fn(|r| vld1_u8(self.0[r].as_ptr().add(x)));
            let (mut lo, mut hi) = (pixels[0], pixels[0]);
            for row in &pixels[1..] {
                lo = vmin_u8(lo, *row);
                hi = vmax_u8(hi, *row);
            }
            let range = (vminv_u8(lo), vmaxv_u8(hi));
            if range.0 != range.1 {
                for (i, p) in pixels.into_iter().enumerate() {
                    let row = vreinterpretq_s16_u16(vsubl_u8(p, vdup_n_u8(128)));
                    vst1q_s16(work.0.as_mut_ptr().add(i * 8), row);
                }
            }
            range
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn load(&self, x: usize, work: &mut Block) -> (u8, u8) {
        assert!(self.0[0].len().saturating_sub(x) >= 8);
        use std::arch::x86_64::*;
        // SAFETY: the same row bounds as on Arm. Each SSE2 store is
        // aligned to 16 bytes, starting at an 8-coefficient row boundary.
        unsafe {
            let pixels: [__m128i; 8] =
                std::array::from_fn(|r| _mm_loadl_epi64(self.0[r].as_ptr().add(x).cast()));
            let (mut lo, mut hi) = (pixels[0], pixels[0]);
            for row in &pixels[1..] {
                lo = _mm_min_epu8(lo, *row);
                hi = _mm_max_epu8(hi, *row);
            }
            // Only the low eight lanes hold pixels.
            for shift in [4, 2, 1] {
                let reduce = |v| match shift {
                    4 => _mm_srli_si128::<4>(v),
                    2 => _mm_srli_si128::<2>(v),
                    _ => _mm_srli_si128::<1>(v),
                };
                lo = _mm_min_epu8(lo, reduce(lo));
                hi = _mm_max_epu8(hi, reduce(hi));
            }
            let range = (_mm_cvtsi128_si32(lo) as u8, _mm_cvtsi128_si32(hi) as u8);
            if range.0 != range.1 {
                for (i, p) in pixels.into_iter().enumerate() {
                    let row = _mm_sub_epi16(
                        _mm_unpacklo_epi8(p, _mm_setzero_si128()),
                        _mm_set1_epi16(128),
                    );
                    _mm_store_si128(work.0.as_mut_ptr().add(i * 8).cast(), row);
                }
            }
            range
        }
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn load(&self, x: usize, work: &mut Block) -> (u8, u8) {
        let (mut lo, mut hi) = (255, 0);
        for (r, row) in self.0.iter().enumerate() {
            for (i, &v) in row[x..x + 8].iter().enumerate() {
                lo = lo.min(v);
                hi = hi.max(v);
                work.0[r * 8 + i] = i16::from(v) - 128;
            }
        }
        (lo, hi)
    }
}

// Saturating to a signed byte preserves exactly the zero/nonzero decision.
// Arm's four-register table lookup moves all 64 entries into scan order.
// Pairwise sums of per-lane bits pack them into a single mask.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn nonzero(block: &Block) -> u64 {
    use std::arch::aarch64::*;
    // SAFETY: NEON is baseline on our ARM64 targets. The four loads cover
    // exactly one block and four disjoint quarters of the zigzag table.
    unsafe {
        let p = block.0.as_ptr();
        let data = |i: usize| {
            vreinterpretq_u8_s8(vqmovn_high_s16(
                vqmovn_s16(vld1q_s16(p.add(i))),
                vld1q_s16(p.add(i + 8)),
            ))
        };
        let values = uint8x16x4_t(data(0), data(16), data(32), data(48));
        let weights = vreinterpretq_u8_u64(vdupq_n_u64(0x8040201008040201));
        let bits = |i: usize| {
            let v = vqtbl4q_u8(values, vld1q_u8(ZIGZAG.as_ptr().add(i)));
            vandq_u8(vtstq_u8(v, v), weights)
        };
        let m = vpaddq_u8(vpaddq_u8(bits(0), bits(16)), vpaddq_u8(bits(32), bits(48)));
        vgetq_lane_u64::<0>(vreinterpretq_u64_u8(vpaddq_u8(m, m)))
    }
}

// SSE2 yields a raster-order mask for two rows. Scatter each byte to its
// final zigzag positions via a small, shared read-only table.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn nonzero(block: &Block) -> u64 {
    use std::arch::x86_64::*;
    static MAP: [[u64; 256]; 8] = {
        let mut table = [[0; 256]; 8];
        let mut i = 0;
        while i < 64 {
            let z = ZIGZAG[i] as usize;
            let mut k = 0;
            while k < 256 {
                if k & (1 << (z % 8)) != 0 {
                    table[z / 8][k] |= 1u64 << i;
                }
                k += 1;
            }
            i += 1;
        }
        table
    };
    // SAFETY: SSE2 is baseline on x86_64. Block is 32-byte aligned and
    // each pair of 16-byte loads stays inside its 128 bytes.
    unsafe {
        let mut mask = 0;
        for i in 0..4 {
            let p = block.0.as_ptr().add(i * 16);
            let a = _mm_load_si128(p.cast());
            let b = _mm_load_si128(p.add(8).cast());
            let bits =
                !_mm_movemask_epi8(_mm_cmpeq_epi8(_mm_packs_epi16(a, b), _mm_setzero_si128()))
                    as u16;
            mask |= MAP[2 * i][(bits & 255) as usize] | MAP[2 * i + 1][(bits >> 8) as usize];
        }
        mask
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn nonzero(block: &Block) -> u64 {
    ZIGZAG.iter().enumerate().fold(0, |mask, (i, &p)| {
        mask | (u64::from(block.0[p as usize] != 0) << i)
    })
}

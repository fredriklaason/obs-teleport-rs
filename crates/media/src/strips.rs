//! One JPEG made of horizontal strips, so a frame encodes and decodes on
//! several cores at once.
//!
//! The encoder compresses each strip as its own JPEG with the same settings,
//! then [`stitch`]es them into one baseline JPEG: the first strip's header
//! with the full height, a restart interval (DRI) of one strip, and the
//! strips' entropy-coded data separated by restart markers. Each strip starts
//! with fresh DC predictors and ends byte-aligned, exactly what a restart
//! requires, so the result is a standard JPEG any decoder reads, including
//! receivers that decode it whole.
//!
//! The decoder [`split`]s such a JPEG at its restart markers back into strip
//! JPEGs and decodes them in parallel. A JPEG whose restart interval is not a
//! whole number of MCU rows (or that has none) is decoded whole.

/// Rows of an image a strip covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Strip {
    pub y: usize,
    pub rows: usize,
}

/// Strips of whole MCU rows for an image, about `want` of them, and the
/// restart interval in MCUs that separates them. One strip (no stitching)
/// when `want` is 1 or the image has a single MCU row.
pub(crate) fn plan(
    width: usize,
    height: usize,
    (mcu_width, mcu_height): (usize, usize),
    want: usize,
) -> (Vec<Strip>, u16) {
    let mcu_rows = height.div_ceil(mcu_height);
    let per_row = width.div_ceil(mcu_width).max(1);
    // The restart interval is 16 bits.
    let most = (usize::from(u16::MAX) / per_row).max(1);
    let per_strip = mcu_rows.div_ceil(want.max(1)).clamp(1, most);
    let strip_rows = per_strip * mcu_height;
    let strips = (0..height)
        .step_by(strip_rows)
        .map(|y| Strip {
            y,
            rows: strip_rows.min(height - y),
        })
        .collect::<Vec<_>>();
    let interval = if strips.len() > 1 {
        (per_strip * per_row) as u16
    } else {
        0
    };
    (strips, interval)
}

/// Where the parts of a JPEG are.
#[derive(Debug)]
struct Layout {
    /// Offset of the frame height in the SOF segment.
    height_at: usize,
    width: usize,
    height: usize,
    /// MCU size in pixels.
    mcu: (usize, usize),
    /// The DRI segment's offset and interval, if any.
    restart: Option<(usize, u16)>,
    /// The SOS segment: from its marker to the first entropy-coded byte.
    sos: (usize, usize),
    /// Offset of the closing EOI marker.
    eoi: usize,
}

fn be16(bytes: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_be_bytes([
        *bytes.get(at)?,
        *bytes.get(at + 1)?,
    ])))
}

/// Walks the markers up to the scan. None for anything this module does not
/// produce: several scans, no EOI at the end, or a malformed segment.
fn layout(jpeg: &[u8]) -> Option<Layout> {
    if jpeg.get(..2)? != [0xFF, 0xD8] || jpeg.get(jpeg.len().checked_sub(2)?..)? != [0xFF, 0xD9] {
        return None;
    }
    let mut at = 2;
    let mut sof = None;
    let mut restart = None;
    loop {
        if *jpeg.get(at)? != 0xFF {
            return None;
        }
        let marker = *jpeg.get(at + 1)?;
        let len = be16(jpeg, at + 2)?;
        let end = at + 2 + len;
        if len < 2 || end > jpeg.len() {
            return None;
        }
        match marker {
            // SOF0..SOF15 except DHT (C4), JPG (C8) and DAC (CC).
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let components = usize::from(*jpeg.get(at + 9)?);
                let (mut h_max, mut v_max) = (1, 1);
                for c in 0..components {
                    let factors = *jpeg.get(at + 11 + 3 * c)?;
                    h_max = h_max.max(usize::from(factors >> 4));
                    v_max = v_max.max(usize::from(factors & 15));
                }
                // A single-component scan is not interleaved: one block per MCU.
                let mcu = if components == 1 {
                    (8, 8)
                } else {
                    (8 * h_max, 8 * v_max)
                };
                sof = Some((at + 5, be16(jpeg, at + 7)?, be16(jpeg, at + 5)?, mcu));
            }
            0xDD => restart = Some((at, be16(jpeg, at + 4)? as u16)),
            0xDA => {
                let (height_at, width, height, mcu) = sof?;
                return Some(Layout {
                    height_at,
                    width,
                    height,
                    mcu,
                    restart,
                    sos: (at, end),
                    eoi: jpeg.len() - 2,
                });
            }
            _ => {}
        }
        at = end;
    }
}

/// Joins strip JPEGs made with identical settings, top to bottom, into one
/// JPEG of `height` rows with a restart every `interval` MCUs. False, leaving
/// `out` unspecified, if a part is not a single-scan JPEG.
pub(crate) fn stitch(parts: &[&[u8]], interval: u16, height: usize, out: &mut Vec<u8>) -> bool {
    out.clear();
    let Some(first) = parts.first() else {
        return false;
    };
    let Some(head) = layout(first) else {
        return false;
    };
    let Ok(height) = u16::try_from(height) else {
        return false;
    };
    out.extend_from_slice(&first[..head.sos.0]);
    out[head.height_at..head.height_at + 2].copy_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[0xFF, 0xDD, 0, 4]);
    out.extend_from_slice(&interval.to_be_bytes());
    out.extend_from_slice(&first[head.sos.0..head.eoi]);
    for (i, part) in parts.iter().enumerate().skip(1) {
        let Some(l) = layout(part) else {
            return false;
        };
        out.extend_from_slice(&[0xFF, 0xD0 + ((i - 1) % 8) as u8]);
        out.extend_from_slice(&part[l.sos.1..l.eoi]);
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    true
}

/// Where a stitched JPEG cuts into strips.
#[derive(Debug)]
pub(crate) struct Cuts {
    pub strips: Vec<Strip>,
    /// Each strip's entropy-coded data in the JPEG.
    data: Vec<(usize, usize)>,
    /// End of the header (after the SOS segment).
    header_end: usize,
    height_at: usize,
}

impl Cuts {
    /// Writes strip `k` of `jpeg` as a standalone JPEG into `out`.
    pub(crate) fn write(&self, jpeg: &[u8], k: usize, out: &mut Vec<u8>) {
        let (start, end) = self.data[k];
        out.clear();
        out.reserve(self.header_end + (end - start) + 2);
        out.extend_from_slice(&jpeg[..self.header_end]);
        let rows = self.strips[k].rows as u16;
        out[self.height_at..self.height_at + 2].copy_from_slice(&rows.to_be_bytes());
        out.extend_from_slice(&jpeg[start..end]);
        out.extend_from_slice(&[0xFF, 0xD9]);
    }
}

/// Finds where `jpeg` cuts into strips, when its restart interval is a whole
/// number of MCU rows and its restart markers match. None for a JPEG to
/// decode whole.
pub(crate) fn split(jpeg: &[u8]) -> Option<Cuts> {
    let l = layout(jpeg)?;
    let (_, interval) = l.restart?;
    let per_row = l.width.div_ceil(l.mcu.0).max(1);
    let interval = usize::from(interval);
    if interval == 0 || !interval.is_multiple_of(per_row) {
        return None;
    }
    let strip_rows = interval / per_row * l.mcu.1;
    let count = l.height.div_ceil(strip_rows);
    if count < 2 {
        return None;
    }
    // Entropy-coded data never holds FF followed by D0..D7 except as a
    // restart marker (data FF bytes are stuffed as FF 00).
    let (begin, eoi) = (l.sos.1, l.eoi);
    let mut data = Vec::with_capacity(count);
    let mut start = begin;
    for at in memchr::memchr_iter(0xFF, &jpeg[begin..eoi]).map(|i| begin + i) {
        let Some(&next) = jpeg.get(at + 1) else { break };
        if (0xD0..=0xD7).contains(&next) {
            if next != 0xD0 + (data.len() % 8) as u8 {
                return None;
            }
            data.push((start, at));
            start = at + 2;
        }
    }
    data.push((start, eoi));
    if data.len() != count {
        return None;
    }
    let strips = (0..count)
        .map(|k| {
            let y = k * strip_rows;
            Strip {
                y,
                rows: strip_rows.min(l.height - y),
            }
        })
        .collect();
    Some(Cuts {
        strips,
        data,
        header_end: l.sos.1,
        height_at: l.height_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_are_whole_mcu_rows_and_cover_the_image() {
        let (strips, interval) = plan(1920, 1080, (16, 16), 8);
        assert_eq!(strips.len(), 8);
        assert!(strips.iter().all(|s| s.y % 16 == 0));
        assert_eq!(strips.iter().map(|s| s.rows).sum::<usize>(), 1080);
        assert_eq!(interval, 9 * 120);
    }

    #[test]
    fn the_restart_interval_stays_within_sixteen_bits() {
        let (strips, interval) = plan(16384, 16384, (16, 16), 2);
        assert!(interval > 0);
        assert_eq!(strips.iter().map(|s| s.rows).sum::<usize>(), 16384);
        assert!(strips.len() > 2);
    }

    #[test]
    fn one_strip_needs_no_restart() {
        assert_eq!(
            plan(64, 16, (16, 16), 8),
            (vec![Strip { y: 0, rows: 16 }], 0)
        );
        assert_eq!(plan(1920, 1080, (16, 16), 1).1, 0);
    }

    #[test]
    fn a_jpeg_without_restarts_is_decoded_whole() {
        assert!(split(&[0xFF, 0xD8, 0xFF, 0xD9]).is_none());
        assert!(split(b"not a jpeg").is_none());
    }
}

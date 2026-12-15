//! One JPEG made of horizontal strips, so a frame encodes and decodes on
//! several cores at once.
//!
//! The encoder compresses each strip as its own JPEG with the same settings,
//! then stitches them, a part at a time ([`append_part`]), into one baseline
//! JPEG: the first strip's header
//! with the full height, a restart interval (DRI) of one strip, and the
//! strips' entropy-coded data separated by restart markers. Each strip starts
//! with fresh DC predictors and ends byte-aligned, exactly what a restart
//! requires, so the result is a standard JPEG any decoder reads, including
//! receivers that decode it whole.
//!
//! The decoder [`split`]s such a JPEG at its restart markers back into strip
//! JPEGs and decodes them in parallel. A JPEG whose restart interval is not a
//! whole number of MCU rows (or that has none) is decoded whole.
//!
//! The stitched JPEG also travels in parts, one strip each, so a strip can
//! cross the network and decode while later strips are still being coded.
//! The parts are consecutive byte ranges of the stitched JPEG
//! ([`append_part`]): part 0 is SOI, the header with the DRI, the SOS and
//! strip 0's entropy-coded data; part k is the restart marker before strip k
//! and strip k's data; the last part ends with EOI. A frame of one strip is
//! one part, the strip's JPEG unchanged. [`Head`] reads the strips from part
//! 0 and finds each later part's data ([`Head::data`]).

/// Rows of an image a strip covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Strip {
    pub y: usize,
    pub rows: usize,
}

/// Fills `strips` with strips of whole MCU rows for an image, about `want`
/// of them, and returns the restart interval in MCUs that separates them.
/// One strip (no stitching) when `want` is 1 or the image has a single MCU
/// row.
pub(crate) fn plan(
    width: usize,
    height: usize,
    (mcu_width, mcu_height): (usize, usize),
    want: usize,
    strips: &mut Vec<Strip>,
) -> u16 {
    let mcu_rows = height.div_ceil(mcu_height);
    let per_row = width.div_ceil(mcu_width).max(1);
    // The restart interval is 16 bits.
    let most = (usize::from(u16::MAX) / per_row).max(1);
    let per_strip = mcu_rows.div_ceil(want.max(1)).clamp(1, most);
    let strip_rows = per_strip * mcu_height;
    strips.clear();
    strips.extend((0..height).step_by(strip_rows).map(|y| Strip {
        y,
        rows: strip_rows.min(height - y),
    }));
    if strips.len() > 1 {
        (per_strip * per_row) as u16
    } else {
        0
    }
}

/// Where the parts of a JPEG's header are, up to its scan.
#[derive(Debug)]
pub(crate) struct Header {
    /// The SOF segment: from its marker to the end of the segment.
    pub sof: (usize, usize),
    /// Offset of the frame height in the SOF segment (the width follows).
    pub height_at: usize,
    pub width: usize,
    pub height: usize,
    /// MCU size in pixels.
    pub mcu: (usize, usize),
    /// Offset of the two-byte restart interval in the last DRI segment.
    pub restart_at: Option<usize>,
    /// The SOS segment: from its marker to the first entropy-coded byte.
    pub sos: (usize, usize),
}

/// A whole JPEG: its header and the offset of its closing EOI marker.
#[derive(Debug)]
struct Layout {
    header: Header,
    eoi: usize,
}

fn be16(bytes: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_be_bytes([
        *bytes.get(at)?,
        *bytes.get(at + 1)?,
    ])))
}

/// Longest header (SOI to the end of SOS) read. Ours are about 600 bytes;
/// a longer one would be copied into every strip.
const MAX_HEADER: usize = 64 * 1024;

/// Most strips read from a header: as many parts as a sender cuts a frame
/// into, so one frame cannot ask for thousands of strip copies.
const MAX_STRIPS: usize = crate::jpeg::MAX_PARTS;

/// Walks the markers from SOI up to the scan; `jpeg` may end anywhere after
/// the SOS segment. None for a malformed segment, no scan, a header over
/// [`MAX_HEADER`], or a marker libjpeg-turbo reads without a length (fill
/// bytes, TEM, RSTn, SOI): every segment must look the same to this walk
/// as to the decoder.
pub(crate) fn header(jpeg: &[u8]) -> Option<Header> {
    if jpeg.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut at = 2;
    let mut sof = None;
    let mut restart_at = None;
    loop {
        if *jpeg.get(at)? != 0xFF {
            return None;
        }
        let marker = *jpeg.get(at + 1)?;
        if matches!(marker, 0x00 | 0x01 | 0xD0..=0xD8 | 0xFF) {
            return None;
        }
        let len = be16(jpeg, at + 2)?;
        let end = at + 2 + len;
        if len < 2 || end > jpeg.len() || end > MAX_HEADER {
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
                sof = Some((
                    (at, end),
                    at + 5,
                    be16(jpeg, at + 7)?,
                    be16(jpeg, at + 5)?,
                    mcu,
                ));
            }
            0xDD if len == 4 => restart_at = Some(at + 4),
            0xDD => return None,
            0xDA => {
                let (sof_range, height_at, width, height, mcu) = sof?;
                return Some(Header {
                    sof: sof_range,
                    height_at,
                    width,
                    height,
                    mcu,
                    restart_at,
                    sos: (at, end),
                });
            }
            _ => {}
        }
        at = end;
    }
}

/// A whole single-scan JPEG. None for anything this module does not
/// produce: several scans, no EOI at the end, or a malformed segment.
fn layout(jpeg: &[u8]) -> Option<Layout> {
    if jpeg.get(jpeg.len().checked_sub(2)?..)? != [0xFF, 0xD9] {
        return None;
    }
    let header = header(jpeg)?;
    let eoi = jpeg.len() - 2;
    (header.sos.1 <= eoi).then_some(Layout { header, eoi })
}

/// A whole single-scan JPEG's header and the range of its entropy-coded
/// data (after SOS, before EOI).
pub(crate) fn scan(jpeg: &[u8]) -> Option<(Header, std::ops::Range<usize>)> {
    let Layout { header, eoi } = layout(jpeg)?;
    let start = header.sos.1;
    Some((header, start..eoi))
}

/// Appends part `k` of `count` of a stitched JPEG to `out`: `strip` is strip
/// `k` coded as its own JPEG, with the same settings as the others. Part 0
/// carries the header, with the frame's `height` and a restart every
/// `interval` MCUs; part k carries the restart marker before strip k; the
/// last part ends with EOI. One strip is copied unchanged. False, leaving
/// `out` unspecified, if `strip` is not a single-scan JPEG.
pub(crate) fn append_part(
    out: &mut Vec<u8>,
    strip: &[u8],
    k: usize,
    count: usize,
    interval: u16,
    height: usize,
) -> bool {
    let Some(Layout { header: h, eoi }) = layout(strip) else {
        return false;
    };
    if count == 1 {
        out.extend_from_slice(strip);
        return true;
    }
    if k == 0 {
        let Ok(height) = u16::try_from(height) else {
            return false;
        };
        let start = out.len();
        out.extend_from_slice(&strip[..h.sos.0]);
        out[start + h.height_at..start + h.height_at + 2].copy_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&[0xFF, 0xDD, 0, 4]);
        out.extend_from_slice(&interval.to_be_bytes());
        out.extend_from_slice(&strip[h.sos.0..eoi]);
    } else {
        out.extend_from_slice(&[0xFF, 0xD0 + ((k - 1) % 8) as u8]);
        out.extend_from_slice(&strip[h.sos.1..eoi]);
    }
    if k + 1 == count {
        out.extend_from_slice(&[0xFF, 0xD9]);
    }
    true
}

/// The strips of a stitched JPEG, read from its header: enough to cut it, or
/// to decode each part as it arrives.
#[derive(Debug, Clone)]
pub(crate) struct Head {
    pub strips: Vec<Strip>,
    /// End of the header (after the SOS segment).
    header_end: usize,
    /// The SOF segment byte range inside the header.
    sof: (usize, usize),
    /// The SOS segment byte range inside the header.
    sos: (usize, usize),
    height_at: usize,
    restart_at: Option<usize>,
}

impl Head {
    /// Reads the strips from the start of a stitched JPEG (its first part
    /// will do). One strip for a JPEG without restarts. None when the
    /// restart interval is not a whole number of MCU rows, or for a
    /// malformed header.
    pub(crate) fn read(jpeg: &[u8]) -> Option<Head> {
        let h = header(jpeg)?;
        let interval = match h.restart_at {
            Some(at) => be16(jpeg, at)?,
            None => 0,
        };
        let strip_rows = if interval == 0 {
            h.height
        } else {
            let per_row = h.width.div_ceil(h.mcu.0).max(1);
            if !interval.is_multiple_of(per_row) {
                return None;
            }
            interval / per_row * h.mcu.1
        };
        if h.height == 0 || strip_rows == 0 || h.height.div_ceil(strip_rows) > MAX_STRIPS {
            return None;
        }
        let strips = (0..h.height)
            .step_by(strip_rows)
            .map(|y| Strip {
                y,
                rows: strip_rows.min(h.height - y),
            })
            .collect();
        Some(Head {
            strips,
            header_end: h.sos.1,
            sof: h.sof,
            sos: h.sos,
            height_at: h.height_at,
            restart_at: h.restart_at,
        })
    }

    /// The entropy-coded data in part `k` of the stitched JPEG this head was
    /// read from, checking the part's framing. None if the part does not
    /// start or end as part `k` must, or `last` is wrong.
    pub(crate) fn data<'a>(&self, part: &'a [u8], k: usize, last: bool) -> Option<&'a [u8]> {
        if last != (k + 1 == self.strips.len()) {
            return None;
        }
        let data = if k == 0 {
            part.get(self.header_end..)?
        } else {
            let marker = [0xFF, 0xD0 + ((k - 1) % 8) as u8];
            part.strip_prefix(&marker)?
        };
        if last {
            data.strip_suffix(&[0xFF, 0xD9])
        } else {
            Some(data)
        }
    }

    /// Writes strip `k` as a standalone JPEG into `out`: the header from
    /// `first` (the stitched JPEG or its first part) with the strip's height,
    /// then `data`, the strip's entropy-coded data, then EOI.
    pub(crate) fn write(&self, first: &[u8], k: usize, data: &[u8], out: &mut Vec<u8>) {
        out.clear();
        out.reserve(self.header_end + data.len() + 2);
        self.write_header(first, k, out);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0xFF, 0xD9]);
    }

    /// Writes only the patched header (SOI..end of SOS, with strip `k`'s
    /// height and DRI cleared) into `out`, without copying entropy data.
    pub(crate) fn write_header(&self, first: &[u8], k: usize, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(&first[..self.header_end]);
        let rows = self.strips[k].rows as u16;
        out[self.height_at..self.height_at + 2].copy_from_slice(&rows.to_be_bytes());
        // The restart markers are between strips. A nonzero interval
        // disables libjpeg-turbo's fast Huffman decoder even if no marker
        // occurs in this strip. Clear it only in the standalone copy.
        if let Some(at) = self.restart_at {
            out[at..at + 2].fill(0);
        }
    }

    /// Writes a normalized copy of `first`'s header (with height and DRI
    /// zeroed) for exact table-cache comparison across strips and frames.
    pub(crate) fn write_normalized_header(&self, first: &[u8], out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(&first[..self.header_end]);
        out[self.height_at..self.height_at + 2].fill(0);
        if let Some(at) = self.restart_at {
            out[at..at + 2].fill(0);
        }
    }

    /// Whether `cached` (written by [`Self::write_normalized_header`]) has the
    /// exact same tables and markers as `first` (ignoring height and DRI).
    pub(crate) fn header_matches(&self, cached: &[u8], first: &[u8]) -> bool {
        if cached.len() != self.header_end {
            return false;
        }
        let src = &first[..self.header_end];
        let mut gaps = [self.height_at, self.restart_at.unwrap_or(self.height_at)];
        if gaps[0] > gaps[1] {
            gaps.swap(0, 1);
        }
        let (a, b) = (gaps[0], gaps[1]);
        if cached[..a] != src[..a] {
            return false;
        }
        if a == b {
            cached[a + 2..] == src[a + 2..]
        } else {
            cached[a + 2..b] == src[a + 2..b] && cached[b + 2..] == src[b + 2..]
        }
    }

    /// Writes a minimal header (`SOI` + `SOF` with strip `k`'s height + `SOS`)
    /// for a decoder that already holds this header's DQT and DHT tables.
    pub(crate) fn write_mini_header(&self, first: &[u8], k: usize, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(&[0xFF, 0xD8]);
        let sof_start = out.len();
        out.extend_from_slice(&first[self.sof.0..self.sof.1]);
        let rows = self.strips[k].rows as u16;
        let h_rel = self.height_at - self.sof.0;
        out[sof_start + h_rel..sof_start + h_rel + 2].copy_from_slice(&rows.to_be_bytes());
        out.extend_from_slice(&first[self.sos.0..self.sos.1]);
    }
}

/// Where a stitched JPEG cuts into strips.
#[derive(Debug)]
pub(crate) struct Cuts {
    pub head: Head,
    /// Each strip's entropy-coded data in the JPEG.
    data: Vec<(usize, usize)>,
}

impl Cuts {
    /// Writes strip `k` of `jpeg` as a standalone JPEG into `out`.
    #[cfg(test)]
    pub(crate) fn write(&self, jpeg: &[u8], k: usize, out: &mut Vec<u8>) {
        let (start, end) = self.data[k];
        self.head.write(jpeg, k, &jpeg[start..end], out);
    }

    /// Borrows strip `k`'s entropy-coded data directly from `jpeg`.
    pub(crate) fn strip_data<'a>(&self, jpeg: &'a [u8], k: usize) -> &'a [u8] {
        let (start, end) = self.data[k];
        &jpeg[start..end]
    }
}

/// Finds where `jpeg` cuts into strips, when its restart interval is a whole
/// number of MCU rows and its restart markers match. None for a JPEG to
/// decode whole.
pub(crate) fn split(jpeg: &[u8]) -> Option<Cuts> {
    let l = layout(jpeg)?;
    let head = Head::read(jpeg)?;
    let count = head.strips.len();
    if count < 2 {
        return None;
    }
    // Entropy-coded data never holds FF followed by D0..D7 except as a
    // restart marker (data FF bytes are stuffed as FF 00).
    let (begin, eoi) = (l.header.sos.1, l.eoi);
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
    Some(Cuts { head, data })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planned(width: usize, height: usize, mcu: (usize, usize), want: usize) -> (Vec<Strip>, u16) {
        let mut strips = Vec::new();
        let interval = plan(width, height, mcu, want, &mut strips);
        (strips, interval)
    }

    #[test]
    fn a_plan_replaces_the_strips_it_is_given() {
        let mut strips = Vec::new();
        plan(1920, 1080, (16, 16), 8, &mut strips);
        assert_eq!(plan(64, 16, (16, 16), 8, &mut strips), 0);
        assert_eq!(strips, [Strip { y: 0, rows: 16 }]);
    }

    #[test]
    fn strips_are_whole_mcu_rows_and_cover_the_image() {
        let (strips, interval) = planned(1920, 1080, (16, 16), 8);
        assert_eq!(strips.len(), 8);
        assert!(strips.iter().all(|s| s.y % 16 == 0));
        assert_eq!(strips.iter().map(|s| s.rows).sum::<usize>(), 1080);
        assert_eq!(interval, 9 * 120);
    }

    #[test]
    fn the_restart_interval_stays_within_sixteen_bits() {
        let (strips, interval) = planned(16384, 16384, (16, 16), 2);
        assert!(interval > 0);
        assert_eq!(strips.iter().map(|s| s.rows).sum::<usize>(), 16384);
        assert!(strips.len() > 2);
    }

    #[test]
    fn one_strip_needs_no_restart() {
        assert_eq!(
            planned(64, 16, (16, 16), 8),
            (vec![Strip { y: 0, rows: 16 }], 0)
        );
        assert_eq!(planned(1920, 1080, (16, 16), 1).1, 0);
    }

    #[test]
    fn a_jpeg_without_restarts_is_decoded_whole() {
        assert!(split(&[0xFF, 0xD8, 0xFF, 0xD9]).is_none());
        assert!(split(b"not a jpeg").is_none());
    }

    #[test]
    fn a_standalone_strip_has_no_internal_restarts() {
        // A 16×17 greyscale image. DRI is not next to SOS, and a comment
        // contains the same bytes. Only the real interval may be cleared.
        let jpeg = [
            0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 17, 0, 16, 1, 1, 0x11, 0, 0xff, 0xdd, 0, 4, 0, 4,
            0xff, 0xfe, 0, 8, 0xff, 0xdd, 0, 4, 0, 4, 0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, 11,
            0xff, 0xd0, 22, 0xff, 0xd9,
        ];
        let cuts = split(&jpeg).unwrap();
        let mut strip = Vec::new();
        for (k, rows) in [16, 1].into_iter().enumerate() {
            cuts.write(&jpeg, k, &mut strip);
            let mut expected = jpeg[..41].to_vec();
            expected[8] = rows;
            expected[20] = 0;
            expected.extend_from_slice(&[if k == 0 { 11 } else { 22 }, 0xff, 0xd9]);
            assert_eq!(strip, expected);
        }
    }
}

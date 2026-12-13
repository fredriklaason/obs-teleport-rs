//! Discard only a terminal, canonical filler NAL from an Annex B picture.
//! VideoToolbox and hardware CBR encoders pad simple frames (both P-frames and
//! keyframes) up to the CBR target. There is no need to put that padding into
//! either the TCP queue or the late-join cache.
use proto::Codec;

pub(super) fn picture(codec: Codec, packet: &[u8]) -> &[u8] {
    if packet.last() != Some(&0x80) {
        return packet;
    }
    let (header4, header3): (&[u8], &[u8]) = match codec {
        Codec::Hevc => (&[0, 0, 0, 1, 0x4c, 1], &[0, 0, 1, 0x4c, 1]),
        Codec::H264 => (&[0, 0, 0, 1, 0x0c], &[0, 0, 1, 0x0c]),
        _ => return packet,
    };
    let body = &packet[..packet.len() - 1];
    let Some(end) = body.iter().rposition(|&b| b != 0xff) else {
        return packet;
    };
    // Match 4-byte start code first so we never leave a stray trailing 0x00
    // byte from a `[0, 0, 0, 1]` filler prefix attached to the preceding NAL.
    let Some(prefix) = body[..=end]
        .strip_suffix(header4)
        .or_else(|| body[..=end].strip_suffix(header3))
    else {
        return packet;
    };
    // A standalone filler unit has no preceding picture. Require a valid
    // Annex B lead-in or VCL slice NAL at the start of `prefix`.
    let first = prefix
        .strip_prefix(&[0, 0, 0, 1])
        .or_else(|| prefix.strip_prefix(&[0, 0, 1]));
    if has_valid_lead_nal(codec, first) {
        prefix
    } else {
        packet
    }
}

/// Checks that `first` (immediately after the access unit's opening Annex B
/// start code) begins with a recognized non-filler H.264/HEVC NAL unit header
/// and at least one payload byte.
fn has_valid_lead_nal(codec: Codec, first: Option<&[u8]>) -> bool {
    match (codec, first) {
        (Codec::H264, Some([hdr, _, ..])) => {
            if hdr & 0x80 != 0 {
                return false;
            }
            // Non-IDR slice (1), IDR slice (5), SEI (6), SPS (7), PPS (8), AUD (9).
            matches!(hdr & 0x1f, 1 | 5 | 6 | 7 | 8 | 9)
        }
        (Codec::Hevc, Some([b0, b1, _, ..])) => {
            if b0 & 0x80 != 0 || (b1 & 0x07) == 0 {
                return false;
            }
            let nal_type = (b0 >> 1) & 0x3f;
            // TRAIL_N/R (0..=1), TSA (2..=3), STSA (4..=5), RADL/RASL (6..=9),
            // BLA/IDR/CRA (16..=21), VPS (32), SPS (33), PPS (34), AUD (35),
            // PREFIX_SEI (39). Never FD_NUT (38) standalone.
            matches!(nal_type, 0..=9 | 16..=21 | 32..=35 | 39)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_the_slice_and_removes_only_terminal_padding() {
        for (codec, picture, filler3, filler4) in [
            (
                Codec::H264,
                &[0, 0, 1, 0x41, 0x80][..],
                &[0, 0, 1, 12][..],
                &[0, 0, 0, 1, 12][..],
            ),
            (
                Codec::Hevc,
                &[0, 0, 0, 1, 2, 1, 0x80][..],
                &[0, 0, 1, 76, 1][..],
                &[0, 0, 0, 1, 76, 1][..],
            ),
        ] {
            for filler in [filler3, filler4] {
                for n in [0, 1, 64, 200_000] {
                    let packet = [picture, filler, &vec![255; n], &[0x80]].concat();
                    assert_eq!(super::picture(codec, &packet), picture);
                    assert_eq!(super::picture(Codec::Jpeg, &packet), packet);
                    for bad in [
                        [picture, filler, &[255, 0, 255, 128]].concat(),
                        [picture, filler, &[255, 128], picture].concat(),
                        [filler, &[255, 128]].concat(),
                    ] {
                        assert_eq!(super::picture(codec, &bad), bad);
                    }
                }
            }
        }
        for n in 0..10 {
            let packet = vec![128; n];
            assert_eq!(picture(Codec::Hevc, &packet), packet);
        }
    }

    #[test]
    fn strips_terminal_filler_from_keyframes_and_aud_or_parameter_set_prefixed_units() {
        let h264_idr = &[
            0, 0, 0, 1, 0x09, 0x10, // AUD
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, // SPS
            0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, // IDR slice
        ][..];
        let padded_h264 = [h264_idr, &[0, 0, 0, 1, 0x0c, 0xff, 0xff, 0x80]].concat();
        assert_eq!(picture(Codec::H264, &padded_h264), h264_idr);

        let hevc_idr = &[
            0, 0, 0, 1, 0x40, 0x01, 0x0c, // VPS
            0, 0, 0, 1, 0x42, 0x01, 0x01, // SPS
            0, 0, 0, 1, 0x44, 0x01, 0xc0, // PPS
            0, 0, 0, 1, 0x26, 0x01, 0xaf, // IDR_W_RADL
        ][..];
        let padded_hevc = [hevc_idr, &[0, 0, 0, 1, 0x4c, 0x01, 0xff, 0xff, 0x80]].concat();
        assert_eq!(picture(Codec::Hevc, &padded_hevc), hevc_idr);

        // Standalone filler preceded only by another filler is still left untouched.
        let double_filler = &[0, 0, 1, 0x0c, 0x80, 0, 0, 1, 0x0c, 0xff, 0x80][..];
        assert_eq!(picture(Codec::H264, double_filler), double_filler);
    }
}

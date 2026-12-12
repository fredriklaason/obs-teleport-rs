//! Discard only a terminal, canonical filler NAL from an Annex B picture.
//! VideoToolbox pads simple frames up to the CBR target. There is no need to
//! put that padding into either the TCP queue or the late-join cache.
use proto::Codec;

pub(super) fn picture(codec: Codec, packet: &[u8]) -> &[u8] {
    if packet.last() != Some(&0x80) {
        return packet;
    }
    let header: &[u8] = match codec {
        Codec::Hevc => &[0, 0, 1, 0x4c, 1],
        Codec::H264 => &[0, 0, 1, 0x0c],
        _ => return packet,
    };
    let body = &packet[..packet.len() - 1];
    let Some(end) = body.iter().rposition(|&b| b != 0xff) else {
        return packet;
    };
    let Some(prefix) = body[..=end].strip_suffix(header) else {
        return packet;
    };
    // A standalone filler unit has no preceding picture. Be conservative
    // about other packet formats and about unexpected lead-in units.
    let first = prefix
        .strip_prefix(&[0, 0, 0, 1])
        .or_else(|| prefix.strip_prefix(&[0, 0, 1]));
    match (codec, first) {
        (Codec::Hevc, Some([0x02, 0x01, _, ..]))
        | (Codec::H264, Some([0x01 | 0x21 | 0x41 | 0x61, _, ..])) => prefix,
        _ => packet,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_the_slice_and_removes_only_terminal_padding() {
        for (codec, picture, filler) in [
            (Codec::H264, &[0, 0, 1, 0x41, 0x80][..], &[0, 0, 1, 12][..]),
            (
                Codec::Hevc,
                &[0, 0, 0, 1, 2, 1, 0x80][..],
                &[0, 0, 1, 76, 1][..],
            ),
        ] {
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
        for n in 0..10 {
            let packet = vec![128; n];
            assert_eq!(picture(Codec::Hevc, &packet), packet);
        }
    }
}

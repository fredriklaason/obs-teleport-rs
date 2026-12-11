mod common;

use common::gradient;
use media::{FrameError, FrameRef, OwnedFrame, PixelFormat, Plane};

#[test]
fn frame_ref_rejects_a_plane_shorter_than_its_rows() {
    // 4x4 I420: luma needs 4 * 3 + 4 = 16 bytes.
    let (luma, chroma) = ([0u8; 15], [0u8; 4]);
    let planes = [
        Plane {
            data: &luma,
            linesize: 4,
        },
        Plane {
            data: &chroma,
            linesize: 2,
        },
        Plane {
            data: &chroma,
            linesize: 2,
        },
    ];
    let result = FrameRef::new(PixelFormat::I420, 4, 4, &planes);
    assert_eq!(
        result.unwrap_err(),
        FrameError::PlaneTooShort {
            plane: 0,
            len: 15,
            required: 16
        }
    );
}

#[test]
fn frame_ref_rejects_a_linesize_narrower_than_a_row() {
    let data = [0u8; 64];
    let planes = [Plane {
        data: &data,
        linesize: 12,
    }];
    let result = FrameRef::new(PixelFormat::Bgra, 4, 4, &planes);
    assert_eq!(
        result.unwrap_err(),
        FrameError::LinesizeTooSmall {
            plane: 0,
            linesize: 12,
            row_bytes: 16
        }
    );
}

#[test]
fn copy_from_reuses_the_allocation_for_same_size_frames() {
    let first = gradient(PixelFormat::Nv12, 64, 48, 16);
    let mut second = gradient(PixelFormat::Nv12, 64, 48, 16);
    second.planes[0][0] = 7;

    let mut owned = OwnedFrame::new();
    owned.copy_from(&first.frame());
    let before = owned.plane(0).unwrap().data.as_ptr();
    owned.copy_from(&second.frame());

    let luma = owned.plane(0).unwrap();
    assert_eq!(luma.data.as_ptr(), before);
    assert_eq!(luma.data[0], 7);
}

#[test]
fn a_packed_frame_filled_in_place_matches_one_copied_in() {
    let source = gradient(PixelFormat::Bgra, 33, 17, 7);
    let mut copied = OwnedFrame::new();
    copied.copy_from(&source.frame());

    let mut filled = OwnedFrame::new();
    let (pixels, linesize) = filled.packed_mut(PixelFormat::Bgra, 33, 17).unwrap();
    for (y, row) in pixels.chunks_mut(linesize).take(17).enumerate() {
        let src = source.frame().planes()[0];
        row[..33 * 4].copy_from_slice(&src.data[y * src.linesize..][..33 * 4]);
    }
    let (a, b) = (
        copied.as_frame_ref().unwrap(),
        filled.as_frame_ref().unwrap(),
    );
    assert_eq!((b.format(), b.width(), b.height()), (a.format(), 33, 17));
    for y in 0..17 {
        let (pa, pb) = (a.planes()[0], b.planes()[0]);
        assert_eq!(
            &pa.data[y * pa.linesize..][..33 * 4],
            &pb.data[y * pb.linesize..][..33 * 4]
        );
    }
    assert!(filled.packed_mut(PixelFormat::Nv12, 33, 17).is_none());
    assert!(filled.packed_mut(PixelFormat::Bgra, 0, 17).is_none());
}

#[test]
fn a_planar_frame_filled_in_place_matches_one_copied_in() {
    use media::format::{plane_count, plane_rows, row_bytes};
    for format in [PixelFormat::Nv12, PixelFormat::I420, PixelFormat::Bgra] {
        let (w, h) = (34u32, 18u32);
        let source = gradient(format, w, h, 5);
        let source = source.frame();
        let mut copied = OwnedFrame::new();
        copied.copy_from(&source);

        let mut filled = OwnedFrame::new();
        let planes = filled.planes_mut(format, w, h).unwrap();
        for (index, (data, linesize)) in planes.into_iter().enumerate() {
            if index >= plane_count(format) {
                assert!(data.is_empty(), "{format:?} plane {index}");
                continue;
            }
            let (row, rows) = (row_bytes(format, w, index), plane_rows(format, h, index));
            assert!(
                linesize % 32 == 0 && linesize >= row,
                "{format:?} plane {index}"
            );
            assert!(data.len() >= linesize * rows, "{format:?} plane {index}");
            let src = source.planes()[index];
            for y in 0..rows {
                data[y * linesize..][..row].copy_from_slice(&src.data[y * src.linesize..][..row]);
            }
        }
        let (a, b) = (
            copied.as_frame_ref().unwrap(),
            filled.as_frame_ref().unwrap(),
        );
        assert_eq!((b.format(), b.width(), b.height()), (format, w, h));
        for index in 0..plane_count(format) {
            let (pa, pb) = (a.planes()[index], b.planes()[index]);
            let row = row_bytes(format, w, index);
            for y in 0..plane_rows(format, h, index) {
                assert_eq!(
                    &pa.data[y * pa.linesize..][..row],
                    &pb.data[y * pb.linesize..][..row],
                    "{format:?} plane {index} row {y}"
                );
            }
        }
    }
    assert!(
        OwnedFrame::new()
            .planes_mut(PixelFormat::Nv12, 0, 18)
            .is_none()
    );
}

#[test]
fn tightly_packed_and_padded_planes_copy_the_same_pixels() {
    for format in [PixelFormat::Nv12, PixelFormat::I420, PixelFormat::Bgra] {
        let mut packed = OwnedFrame::new();
        let mut padded = OwnedFrame::new();
        packed.copy_from(&gradient(format, 128, 48, 0).frame());
        padded.copy_from(&gradient(format, 128, 48, 13).frame());
        for (a, b) in packed
            .as_frame_ref()
            .unwrap()
            .planes()
            .iter()
            .zip(padded.as_frame_ref().unwrap().planes())
        {
            assert_eq!(a.data, b.data);
        }
    }
}

//! Oversized payloads are rejected from the header alone: nothing is
//! allocated for them and no payload byte is read.
//!
//! This binary installs an allocator that records the largest single
//! allocation, so it holds exactly one test to keep the measurement free of
//! concurrent tests.

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};

use proto::{ReadError, limits, read_message};

struct LargestAllocation;

static LARGEST: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for LargestAllocation {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LARGEST.fetch_max(new_size, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: LargestAllocation = LargestAllocation;

#[test]
fn oversized_payloads_are_rejected_without_allocating_or_reading_them() {
    let cases = [
        (
            "video",
            support::message_type(&support::video(Vec::new())),
            limits::VIDEO,
        ),
        (
            "audio",
            support::message_type(&support::audio()),
            limits::AUDIO,
        ),
        (
            "hello",
            support::message_type(&support::hello()),
            limits::CONTROL,
        ),
        (
            "stream_info",
            support::message_type(&support::stream_info()),
            limits::CONTROL,
        ),
        (
            "bye",
            support::message_type(
                &support::golden_messages()
                    .into_iter()
                    .find(|(name, _)| *name == "bye")
                    .unwrap()
                    .1,
            ),
            limits::CONTROL,
        ),
        ("unknown", 0x7abc, limits::VIDEO),
    ];
    for (name, message_type, limit) in cases {
        for len in [limit + 1, u32::MAX] {
            let mut reader = Cursor::new(support::frame(message_type, len, b"payload bytes"));
            LARGEST.store(0, Ordering::Relaxed);

            let result = read_message(&mut reader);

            let largest = LARGEST.load(Ordering::Relaxed);
            assert!(
                matches!(result, Err(ReadError::TooLarge { len: l, .. }) if l == len),
                "{name} len {len}: {result:?}"
            );
            assert!(
                largest < 64 * 1024,
                "{name} len {len}: allocated {largest} bytes"
            );
            assert_eq!(
                reader.position(),
                8,
                "{name} len {len}: read past the header"
            );
        }
    }
}

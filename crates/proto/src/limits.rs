//! Payload caps. This module is their only owner; the reader checks them
//! against the frame header before allocating or reading a payload, and the
//! encoder refuses to produce a message its peer would reject.

/// Largest payload of a control message (`Hello`, `StreamInfo`, `Bye`).
pub const CONTROL: u32 = 64 * 1024;

/// Largest payload of an `Audio` message, including its fixed fields.
pub const AUDIO: u32 = 1024 * 1024;

/// Largest payload of a `Video` message, including its fixed fields.
pub const VIDEO: u32 = 64 * 1024 * 1024;

/// Largest UTF-8 string inside a message, in bytes. Small enough that the same
/// text also fits an mDNS TXT entry (255 bytes including `key=`).
pub const STRING: usize = 240;

/// Cap for a message type this version does not know. Such a message is
/// skipped without allocating, but an unbounded length would still stall the
/// reader, so it gets the largest cap any message can have.
pub(crate) const UNKNOWN: u32 = VIDEO;

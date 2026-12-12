//! Media for obs-teleport-rs: OBS pixel formats with real row strides, and
//! JPEG encode/decode on reused libjpeg-turbo handles. No OBS dependency.
//!
//! [`mod@format`] owns the layout rules. [`FrameRef`] borrows a validated
//! frame, [`OwnedFrame`] owns one and [`jpeg`] compresses and decompresses them.

mod convert;
mod crew;
#[cfg(feature = "encode")]
pub mod encode;
mod ffmpeg;
pub mod format;
mod frame;
pub mod jpeg;
mod strips;
pub mod video;

pub use format::PixelFormat;
pub use frame::{FrameError, FrameRef, OwnedFrame, Plane};

//! obs-teleport-rs wire protocol (docs/DESIGN.md §4, §5, §7).
//!
//! Callers work with typed [`Message`]s and never see offsets. Framing is
//! `type: u16, flags: u16, len: u32` followed by `len` payload bytes, all
//! little-endian. Payload layouts are private to this crate; any change to them
//! updates the golden fixtures in `fixtures/proto/` and [`PROTOCOL_VERSION`] in
//! the same commit. The one exception is a new message type that a sender
//! sends only to receivers that ask for it with a capability in their
//! `Hello` (such as [`Codec::JpegStrips`] for [`VideoPart`], or the sender's
//! [`Codec::Subscribe`] for [`Subscribe`] and [`Codec::Reports`] for
//! [`ReceiverReport`]): peers that do not know it never
//! receive it, so the version stays and 1.x peers keep connecting.

pub mod announce;
pub mod clock;
mod frame;
pub mod limits;
mod message;
pub mod pairing;
pub mod secure;

pub use frame::{
    EncodeError, ReadError, encode, encode_audio, encode_audio_silence, encode_tile_part,
    encode_video, encode_video_part, read_hello, read_message, read_message_with,
    set_video_catch_up, write_message,
};
pub use message::{
    Audio, AudioTiming, Bye, ByeReason, Codec, ColorInfo, Hello, Message, Ping, Pong,
    ReceiverReport, SenderStats, StreamInfo, Subscribe, Transfer, Video, VideoInfo, VideoPart,
};

/// Version of the wire format described by this crate.
/// 3: Ping, Pong and SenderStats (P2).
/// 4: `Hello.auth` and the Noise handshake after Hello (P4).
/// 5: H.264/HEVC codecs, StreamInfo transfer and extradata, Video catch-up
///    flag, KeyframeRequest (P5).
/// 6: StreamInfo audio track bitmask and Audio track number (P6).
/// 7: Video alpha flag with a greyscale alpha JPEG after the colour one (P7).
pub const PROTOCOL_VERSION: u16 = 7;

/// OBS has six audio mixes; `Audio::track` and `StreamInfo::audio_tracks`
/// stay below this.
pub const MAX_AUDIO_TRACKS: u8 = 6;

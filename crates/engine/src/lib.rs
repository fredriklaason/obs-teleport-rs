//! Sender and receiver engines (docs/DESIGN.md §5–§8). Talks to OBS only through the
//! [`FrameSink`] trait and plain data, and logs through the `log` facade;
//! never imports the `obs` crate.

pub mod audio_timeline;
pub mod check;
pub mod clock;
pub mod discovery;
mod governor;
pub mod netinfo;
pub mod pacer;
pub mod receiver;
pub mod sender;
pub mod stats;
mod tcpinfo;
mod util;
pub mod version;

pub use discovery::{Announcer, Discovery, Interface, Peer, interfaces};
pub use receiver::{
    AudioFrame, AudioWanted, FrameSink, Receiver, ReceiverConfig, Status, Target, playing_track,
};
pub use sender::{ReceiverInfo, Receivers, Sender, SenderConfig};
pub use stats::Stats;
pub use version::Version;

/// Re-exported so the plugin builds frames and colour data without its own
/// dependency on these crates' versions.
pub use media;
pub use proto;
pub use proto::pairing::PairingCode;

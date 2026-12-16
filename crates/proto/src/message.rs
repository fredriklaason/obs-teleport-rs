//! Typed messages. Their byte layouts live in `frame.rs`.

/// A media codec a peer can produce or decode.
///
/// Ids this version does not know are kept as `Unknown`, never rejected, so a
/// newer peer's codec list still parses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    Jpeg,
    /// H.264 Annex-B access units.
    H264,
    /// HEVC Annex-B access units.
    Hevc,
    /// Not a stream codec but a receiver capability: listed in a receiver's
    /// `Hello`, it takes JPEG frames as [`VideoPart`]s. Senders before it
    /// read it as `Unknown` and ignore it.
    JpegStrips,
    /// Not a stream codec but a sender capability: listed in a sender's
    /// `Hello`, it honours a receiver's [`Subscribe`]. Receivers before it
    /// read it as `Unknown` and ignore it.
    Subscribe,
    /// Not a stream codec but a sender capability: listed in a sender's
    /// `Hello`, it takes a receiver's [`ReceiverReport`]s. Receivers before
    /// it read it as `Unknown` and ignore it.
    Reports,
    /// Not a stream codec but a sender capability: listed in a sender's
    /// `Hello`, it sends no video (an audio filter), so a receiver need not
    /// wait for any. Receivers before it read it as `Unknown` and ignore it.
    NoVideo,
    /// Not a stream codec but a receiver capability: listed in a receiver's
    /// `Hello`, it takes [`AudioTiming`] messages carrying the sender's
    /// persistent audio buffering. Senders before it read it as `Unknown`
    /// and ignore it.
    AudioTiming,
    /// Not a stream codec but a receiver capability: listed in a receiver's
    /// `Hello` beside [`Codec::JpegStrips`], it takes JPEG frames in tiles
    /// ([`VideoPart::tiles`]) and answers a broken reference with
    /// [`Message::TileResync`]. Senders before it read it as `Unknown` and
    /// ignore it.
    JpegTiles,
    /// Not a stream codec but a receiver capability: listed in a receiver's
    /// `Hello`, it takes silent audio blocks without their zero PCM bytes
    /// (reconstructed to identical zero PCM on read). Senders before it read
    /// it as `Unknown` and ignore it.
    AudioSilence,
    /// A codec id not listed above.
    Unknown(u8),
}

impl Codec {
    pub(crate) fn from_id(id: u8) -> Self {
        match id {
            1 => Codec::Jpeg,
            2 => Codec::H264,
            3 => Codec::Hevc,
            4 => Codec::JpegStrips,
            5 => Codec::Subscribe,
            6 => Codec::Reports,
            7 => Codec::JpegTiles,
            8 => Codec::NoVideo,
            9 => Codec::AudioTiming,
            10 => Codec::AudioSilence,
            other => Codec::Unknown(other),
        }
    }

    pub(crate) fn id(self) -> u8 {
        match self {
            Codec::Jpeg => 1,
            Codec::H264 => 2,
            Codec::Hevc => 3,
            Codec::JpegStrips => 4,
            Codec::Subscribe => 5,
            Codec::Reports => 6,
            Codec::JpegTiles => 7,
            Codec::NoVideo => 8,
            Codec::AudioTiming => 9,
            Codec::AudioSilence => 10,
            Codec::Unknown(id) => id,
        }
    }

    /// Name used in mDNS TXT records; `None` for unknown codecs and
    /// capabilities.
    pub(crate) fn name(self) -> Option<&'static str> {
        match self {
            Codec::Jpeg => Some("jpeg"),
            Codec::H264 => Some("h264"),
            Codec::Hevc => Some("hevc"),
            Codec::JpegStrips
            | Codec::Subscribe
            | Codec::Reports
            | Codec::JpegTiles
            | Codec::NoVideo
            | Codec::AudioTiming
            | Codec::AudioSilence
            | Codec::Unknown(_) => None,
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "jpeg" => Some(Codec::Jpeg),
            "h264" => Some(Codec::H264),
            "hevc" => Some(Codec::Hevc),
            _ => None,
        }
    }
}

/// Why a peer closes the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ByeReason {
    Shutdown,
    ProtocolMismatch,
    NoCommonCodec,
    Overloaded,
    /// A reason code not listed above.
    Other(u16),
}

impl ByeReason {
    pub(crate) fn from_code(code: u16) -> Self {
        match code {
            1 => ByeReason::Shutdown,
            2 => ByeReason::ProtocolMismatch,
            3 => ByeReason::NoCommonCodec,
            4 => ByeReason::Overloaded,
            other => ByeReason::Other(other),
        }
    }

    pub(crate) fn code(self) -> u16 {
        match self {
            ByeReason::Shutdown => 1,
            ByeReason::ProtocolMismatch => 2,
            ByeReason::NoCommonCodec => 3,
            ByeReason::Overloaded => 4,
            ByeReason::Other(code) => code,
        }
    }
}

/// First message in each direction, always in plaintext. A sender lists the
/// codecs it offers, a receiver the codecs it can decode. A sender with
/// `auth: Paired` runs the Noise handshake next ([`crate::secure`]), with both
/// Hellos as the prologue; a receiver's `auth` is informational.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub protocol: u16,
    pub plugin_version: String,
    pub id: String,
    pub name: String,
    pub codecs: Vec<Codec>,
    pub auth: crate::announce::Auth,
}

/// Colour conversion parameters, as OBS passes them with a frame.
#[derive(Debug, Clone, PartialEq)]
pub struct ColorInfo {
    pub matrix: [f32; 16],
    pub range_min: [f32; 3],
    pub range_max: [f32; 3],
    pub full_range: bool,
}

/// Transfer function of the video: SDR, or HDR as PQ or HLG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    Sdr,
    Pq,
    Hlg,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub color: ColorInfo,
    pub transfer: Transfer,
    /// Codec parameter sets (Annex-B SPS/PPS, plus VPS for HEVC); empty for
    /// JPEG.
    pub extradata: Vec<u8>,
}

/// Describes the stream that follows. Re-sent whenever any of it changes; the
/// receiver uses the latest.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    pub codec: Codec,
    pub video: Option<VideoInfo>,
    /// Audio tracks the sender sends: bit n is OBS mix n + 1. Zero for none.
    pub audio_tracks: u8,
}

/// One encoded video frame. JPEG: every frame is a keyframe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Video {
    /// Capture time on the sender's clock.
    pub timestamp_ns: u64,
    pub keyframe: bool,
    /// Sent from the sender's cache of the current group of pictures so a
    /// late joiner can decode the live frame: decode, do not show.
    pub catch_up: bool,
    pub data: Vec<u8>,
    /// JPEG only: the alpha plane as a greyscale JPEG of the same size, or
    /// empty for an opaque frame (docs/DESIGN.md §6, P7).
    pub alpha: Vec<u8>,
}

/// One strip of a JPEG frame, sent as soon as it is coded, to receivers
/// that list [`Codec::JpegStrips`]. A frame's parts share its timestamp and
/// follow each other with no other video between them; in order of `index`
/// their `data` is exactly the JPEG a [`Video`] would carry. Part 0 holds
/// the header and the first strip; the part with `last` set ends the frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPart {
    /// Capture time on the sender's clock.
    pub timestamp_ns: u64,
    pub index: u16,
    pub last: bool,
    /// The part is a strip of a frame in tiles (`media::jpeg::TileDecoder`
    /// reads it), not a byte range of a JPEG. Only to receivers that list
    /// [`Codec::JpegTiles`].
    pub tiles: bool,
    pub data: Vec<u8>,
}

/// One block of f32 planar PCM: `channels` planes of `frames` samples each, so
/// `data.len() == channels * frames * 4`. Both encoding and reading enforce it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audio {
    /// Capture time on the sender's clock.
    pub timestamp_ns: u64,
    /// OBS mix index, 0..6 (track 1 is 0).
    pub track: u8,
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: u32,
    pub data: Vec<u8>,
}

impl Audio {
    /// The byte length `data` must have, or `None` if it overflows `usize`.
    pub(crate) fn expected_len(&self) -> Option<usize> {
        usize::from(self.channels)
            .checked_mul(usize::try_from(self.frames).ok()?)?
            .checked_mul(4)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bye {
    pub reason: ByeReason,
}

/// Clock probe from the receiver: `t1` is its send time on its own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ping {
    pub t1: u64,
}

/// Answer to a [`Ping`]: `t1` echoed, `t2` when the sender read the ping and
/// `t3` when it wrote this answer, both on the sender's clock (docs/DESIGN.md §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pong {
    pub t1: u64,
    pub t2: u64,
    pub t3: u64,
}

/// What a receiver wants of the stream, sent once to a sender that lists
/// [`Codec::Subscribe`]. A receiver that never sends one gets video and
/// every track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subscribe {
    pub video: bool,
    /// Audio tracks wanted: bit n is OBS mix n + 1. Zero for none.
    pub tracks: u8,
}

/// What the sender sees of one receiver, sent about once a second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenderStats {
    /// Media queued for this receiver, in milliseconds.
    pub queued_ms: u32,
    /// Video frames dropped for this receiver since it connected.
    pub dropped_frames: u64,
    /// Mean encode time over the last second, in microseconds.
    pub encode_us: u32,
}

/// What a receiver sees of the link from its sender, sent about twice a
/// second to a sender that lists [`Codec::Reports`]. Times are in
/// microseconds and saturate at `u32::MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReceiverReport {
    /// Video frames that arrived since the last report. With none, the
    /// transit fields are 0 and mean nothing.
    pub frames: u32,
    /// Capture on the sender to arrival here, median and 90th percentile
    /// over the frames since the last report. For a frame in parts this is
    /// the arrival of its first part: its wait behind earlier bytes,
    /// independent of its own size.
    pub transit_p50_us: u32,
    pub transit_p90_us: u32,
    /// Lowest `transit_p50_us` of this connection: transit with the link
    /// empty, the baseline queueing adds to. Reports from the connection's
    /// first moments, while the receiver's clock estimate may still carry
    /// its first exchange's error, do not count toward it; until one does
    /// it is this report's `transit_p50_us`.
    pub transit_floor_us: u32,
    /// Round trip of the latest clock exchange, and the fastest of this
    /// connection.
    pub rtt_us: u32,
    pub rtt_min_us: u32,
    /// Video frames this receiver dropped for being behind since the last
    /// report. One captured before it was reading this connection does
    /// not count: that frame waited while the receiver connected.
    pub dropped: u32,
    /// Link capacity from the sender, in kbit/s, or 0 if not known yet. A
    /// lower bound when the sender produces bytes slower than the link
    /// carries them.
    pub capacity_kbps: u32,
}

/// Persistent audio buffering observed on the sender, sent on connect,
/// on change, and alongside [`SenderStats`] to receivers that list
/// [`Codec::AudioTiming`]. Times are in microseconds and saturate at `u32::MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioTiming {
    /// Persistent capture-to-send delay of audio packets on the sender
    /// (the packet's own sample duration plus any OBS audio buffering).
    pub hold_us: u32,
    /// Persistent OBS audio buffering beyond the packet's own sample
    /// duration (`0` on an unbuffered OBS mixer).
    pub buffering_us: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Hello(Hello),
    StreamInfo(StreamInfo),
    Video(Video),
    VideoPart(VideoPart),
    Audio(Audio),
    Bye(Bye),
    Ping(Ping),
    Pong(Pong),
    SenderStats(SenderStats),
    /// From a receiver whose decoder failed: resend the current group of
    /// pictures. Empty payload.
    KeyframeRequest,
    Subscribe(Subscribe),
    ReceiverReport(ReceiverReport),
    AudioTiming(AudioTiming),
    /// From a receiver taking frames in tiles whose reference lost tiles
    /// (a frame that never fully arrived or failed to decode): code every
    /// tile in its next frame. Empty payload. Sent only by receivers that
    /// were sent tiles, so only to senders that understand it.
    TileResync,
}

//! Framing and payload layouts. Nothing outside this file knows an offset.
//!
//! Header: `type: u16, flags: u16, len: u32`, little-endian. `flags` is
//! reserved: written as zero, ignored on read.
//!
//! Payloads (little-endian; a string is `len: u16` + UTF-8; a bool is one byte,
//! 0 or 1):
//!
//! - `Hello`: protocol u16, plugin_version str, id str, name str,
//!   codec count u8, codec ids u8 each, paired bool.
//! - `StreamInfo`: codec u8, has_video bool, [width u32, height u32,
//!   matrix 16×f32, range_min 3×f32, range_max 3×f32, full_range bool,
//!   transfer u8 (0 SDR, 1 PQ, 2 HLG), extradata len u16 + bytes] when
//!   has_video, audio_tracks u8 (bit n = track n; bits 6 and 7 must be 0).
//! - `Video`: timestamp_ns u64, flags u8 (bit 0 keyframe, bit 1 catch-up,
//!   bit 2 alpha; other bits must be 0), then with alpha: data length u32,
//!   data, alpha (rest of payload); without: data (rest of payload).
//! - `VideoPart`: timestamp_ns u64, index u16, flags u8 (bit 0 last; other
//!   bits must be 0), data (rest of payload). Sent only to receivers that
//!   list `Codec::JpegStrips`, so peers that predate it never see one.
//! - `KeyframeRequest`: empty.
//! - `Subscribe`: video bool, tracks u8 (bit n = track n; bits 6 and 7 must
//!   be 0). Sent only to senders that list `Codec::Subscribe`.
//! - `ReceiverReport`: frames u32, transit_p50_us u32, transit_p90_us u32,
//!   transit_floor_us u32, rtt_us u32, rtt_min_us u32, dropped u32,
//!   capacity_kbps u32. Sent only to senders that list `Codec::Reports`.
//! - `Audio`: timestamp_ns u64, track u8 (0..6), sample_rate u32,
//!   channels u16, frames u32,
//!   data (rest of payload, exactly channels × frames × 4 bytes).
//! - `Bye`: reason u16.
//!
//! Control payloads must be consumed exactly; trailing bytes are malformed.

use std::fmt;
use std::io::{self, Read, Write};

use crate::announce::Auth;
use crate::limits;
use crate::message::{
    Audio, Bye, ByeReason, Codec, ColorInfo, Hello, Message, Ping, Pong, ReceiverReport,
    SenderStats, StreamInfo, Subscribe, Transfer, Video, VideoInfo, VideoPart,
};

const HEADER_LEN: usize = 8;

const TYPE_HELLO: u16 = 1;
const TYPE_STREAM_INFO: u16 = 2;
const TYPE_VIDEO: u16 = 3;
const TYPE_AUDIO: u16 = 4;
/// OBS has six audio mixes.
const MAX_AUDIO_TRACKS: u8 = crate::MAX_AUDIO_TRACKS;
const TYPE_BYE: u16 = 5;
const TYPE_PING: u16 = 6;
const TYPE_PONG: u16 = 7;
const TYPE_SENDER_STATS: u16 = 8;
const TYPE_KEYFRAME_REQUEST: u16 = 9;
const TYPE_VIDEO_PART: u16 = 10;
const TYPE_SUBSCRIBE: u16 = 11;
const TYPE_RECEIVER_REPORT: u16 = 12;

/// Payload cap for a message type (see [`limits`]).
fn max_payload(message_type: u16) -> u32 {
    match message_type {
        TYPE_HELLO
        | TYPE_STREAM_INFO
        | TYPE_BYE
        | TYPE_PING
        | TYPE_PONG
        | TYPE_SENDER_STATS
        | TYPE_KEYFRAME_REQUEST
        | TYPE_SUBSCRIBE
        | TYPE_RECEIVER_REPORT => limits::CONTROL,
        TYPE_VIDEO | TYPE_VIDEO_PART => limits::VIDEO,
        TYPE_AUDIO => limits::AUDIO,
        _ => limits::UNKNOWN,
    }
}

/// A message this side refuses to encode because its peer would reject it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// The payload exceeds the cap in [`limits`] for its message class.
    TooLarge { len: usize, limit: u32 },
    /// A field breaks a protocol rule (string over [`limits::STRING`], more
    /// than 255 codecs, or audio data whose length disagrees with its shape).
    Invalid(&'static str),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::TooLarge { len, limit } => {
                write!(f, "payload of {len} bytes exceeds the {limit}-byte limit")
            }
            EncodeError::Invalid(reason) => write!(f, "invalid message: {reason}"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// Why [`read_message`] could not return a message. Every variant means the
/// stream is no longer usable and the connection should close.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// The stream ended inside a header or payload.
    Truncated,
    /// The header announced a payload over its cap; the payload was not read.
    TooLarge {
        message_type: u16,
        len: u32,
        limit: u32,
    },
    /// The payload of a known message type does not follow its layout.
    Malformed {
        message_type: u16,
        reason: &'static str,
    },
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Io(err) => write!(f, "read failed: {err}"),
            ReadError::Truncated => f.write_str("stream ended inside a message"),
            ReadError::TooLarge {
                message_type,
                len,
                limit,
            } => write!(
                f,
                "message type {message_type} announces {len} bytes, over the {limit}-byte limit"
            ),
            ReadError::Malformed {
                message_type,
                reason,
            } => {
                write!(f, "malformed message type {message_type}: {reason}")
            }
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ReadError::Io(err) => Some(err),
            _ => None,
        }
    }
}

/// Appends one framed message to `out`. The sender encodes once and shares the
/// bytes between receivers. On error `out` is left as it was.
pub fn encode(message: &Message, out: &mut Vec<u8>) -> Result<(), EncodeError> {
    let start = out.len();
    out.extend_from_slice(&[0; HEADER_LEN]);
    let result = encode_payload(message, out).and_then(|message_type| {
        let len = out.len() - start - HEADER_LEN;
        let limit = max_payload(message_type);
        match u32::try_from(len) {
            Ok(len32) if len32 <= limit => {
                let header = &mut out[start..start + HEADER_LEN];
                header[0..2].copy_from_slice(&message_type.to_le_bytes());
                header[4..8].copy_from_slice(&len32.to_le_bytes());
                Ok(())
            }
            _ => Err(EncodeError::TooLarge { len, limit }),
        }
    });
    if result.is_err() {
        out.truncate(start);
    }
    result
}

/// Encodes `message` and writes it. An [`EncodeError`] surfaces as
/// [`io::ErrorKind::InvalidInput`] with the `EncodeError` as its inner error.
pub fn write_message<W: Write + ?Sized>(writer: &mut W, message: &Message) -> io::Result<()> {
    let mut buf = Vec::new();
    encode(message, &mut buf).map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    writer.write_all(&buf)
}

/// Reads the next known message, skipping unknown types by their length.
///
/// Returns `Ok(None)` only when the stream ends exactly on a message boundary.
/// A payload over its cap is rejected from the header alone, before anything is
/// allocated or read.
pub fn read_message<R: Read + ?Sized>(reader: &mut R) -> Result<Option<Message>, ReadError> {
    loop {
        let Some((message_type, len)) = read_header(reader)? else {
            return Ok(None);
        };
        let limit = max_payload(message_type);
        if len > limit {
            return Err(ReadError::TooLarge {
                message_type,
                len,
                limit,
            });
        }
        if !matches!(
            message_type,
            TYPE_HELLO
                | TYPE_STREAM_INFO
                | TYPE_VIDEO
                | TYPE_AUDIO
                | TYPE_BYE
                | TYPE_PING
                | TYPE_PONG
                | TYPE_SENDER_STATS
                | TYPE_KEYFRAME_REQUEST
                | TYPE_VIDEO_PART
                | TYPE_SUBSCRIBE
                | TYPE_RECEIVER_REPORT
        ) {
            skip(reader, len)?;
            continue;
        }
        let payload = read_payload(reader, len)?;
        return decode(message_type, payload)
            .map(Some)
            .map_err(|reason| ReadError::Malformed {
                message_type,
                reason,
            });
    }
}

/// Reads the first message a sender expects: a `Hello`, rejected before any
/// allocation if the type differs or the length exceeds the control limit,
/// so an unauthenticated peer cannot make the sender buffer media-sized
/// payloads or skip messages forever.
pub fn read_hello<R: Read + ?Sized>(reader: &mut R) -> Result<Option<Hello>, ReadError> {
    let Some((message_type, len)) = read_header(reader)? else {
        return Ok(None);
    };
    if message_type != TYPE_HELLO {
        return Err(ReadError::Malformed {
            message_type,
            reason: "expected Hello first",
        });
    }
    let limit = max_payload(TYPE_HELLO);
    if len > limit {
        return Err(ReadError::TooLarge {
            message_type,
            len,
            limit,
        });
    }
    match decode(TYPE_HELLO, read_payload(reader, len)?) {
        Ok(Message::Hello(hello)) => Ok(Some(hello)),
        Ok(_) => unreachable!("decode(TYPE_HELLO) returns a Hello"),
        Err(reason) => Err(ReadError::Malformed {
            message_type,
            reason,
        }),
    }
}

fn read_header<R: Read + ?Sized>(reader: &mut R) -> Result<Option<(u16, u32)>, ReadError> {
    let mut header = [0u8; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(ReadError::Truncated),
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(ReadError::Io(err)),
        }
    }
    let message_type = u16::from_le_bytes([header[0], header[1]]);
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    Ok(Some((message_type, len)))
}

/// Reads a payload whose length already passed its cap. Growth follows the
/// bytes that actually arrive, so a peer that lies about the length and stops
/// sending costs at most what it sent.
fn read_payload<R: Read + ?Sized>(reader: &mut R, len: u32) -> Result<Vec<u8>, ReadError> {
    const FIRST_CHUNK: usize = 1024 * 1024;
    let len = len as usize;
    let mut payload = Vec::with_capacity(len.min(FIRST_CHUNK));
    reader
        .take(len as u64)
        .read_to_end(&mut payload)
        .map_err(ReadError::Io)?;
    if payload.len() < len {
        return Err(ReadError::Truncated);
    }
    Ok(payload)
}

fn skip<R: Read + ?Sized>(reader: &mut R, len: u32) -> Result<(), ReadError> {
    let skipped =
        io::copy(&mut reader.take(u64::from(len)), &mut io::sink()).map_err(ReadError::Io)?;
    if skipped < u64::from(len) {
        return Err(ReadError::Truncated);
    }
    Ok(())
}

// ---- payload encoding ----

fn encode_payload(message: &Message, out: &mut Vec<u8>) -> Result<u16, EncodeError> {
    match message {
        Message::Hello(hello) => {
            put_u16(out, hello.protocol);
            put_str(out, &hello.plugin_version)?;
            put_str(out, &hello.id)?;
            put_str(out, &hello.name)?;
            let count = u8::try_from(hello.codecs.len())
                .map_err(|_| EncodeError::Invalid("more than 255 codecs"))?;
            out.push(count);
            out.extend(hello.codecs.iter().map(|codec| codec.id()));
            put_bool(out, hello.auth == Auth::Paired);
            Ok(TYPE_HELLO)
        }
        Message::StreamInfo(info) => {
            out.push(info.codec.id());
            put_bool(out, info.video.is_some());
            if let Some(video) = &info.video {
                out.extend_from_slice(&video.width.to_le_bytes());
                out.extend_from_slice(&video.height.to_le_bytes());
                let color = &video.color;
                for value in color
                    .matrix
                    .iter()
                    .chain(&color.range_min)
                    .chain(&color.range_max)
                {
                    out.extend_from_slice(&value.to_le_bytes());
                }
                put_bool(out, color.full_range);
                out.push(match video.transfer {
                    Transfer::Sdr => 0,
                    Transfer::Pq => 1,
                    Transfer::Hlg => 2,
                });
                let len = u16::try_from(video.extradata.len())
                    .map_err(|_| EncodeError::Invalid("extradata over 65535 bytes"))?;
                put_u16(out, len);
                out.extend_from_slice(&video.extradata);
            }
            if info.audio_tracks >> MAX_AUDIO_TRACKS != 0 {
                return Err(EncodeError::Invalid("audio track over 6"));
            }
            out.push(info.audio_tracks);
            Ok(TYPE_STREAM_INFO)
        }
        Message::Video(video) => {
            // Check before copying the frame into `out`.
            let has_alpha = !video.alpha.is_empty();
            let alpha_len = if has_alpha { 4 + video.alpha.len() } else { 0 };
            check_size(9 + video.data.len() + alpha_len, TYPE_VIDEO)?;
            out.extend_from_slice(&video.timestamp_ns.to_le_bytes());
            out.push(
                u8::from(video.keyframe) | u8::from(video.catch_up) << 1 | u8::from(has_alpha) << 2,
            );
            if has_alpha {
                let len = u32::try_from(video.data.len())
                    .map_err(|_| EncodeError::Invalid("video over 4 GiB"))?;
                out.extend_from_slice(&len.to_le_bytes());
            }
            out.extend_from_slice(&video.data);
            out.extend_from_slice(&video.alpha);
            Ok(TYPE_VIDEO)
        }
        Message::VideoPart(part) => {
            check_size(11 + part.data.len(), TYPE_VIDEO_PART)?;
            out.extend_from_slice(&part.timestamp_ns.to_le_bytes());
            put_u16(out, part.index);
            put_bool(out, part.last);
            out.extend_from_slice(&part.data);
            Ok(TYPE_VIDEO_PART)
        }
        Message::Audio(audio) => {
            if audio.expected_len() != Some(audio.data.len()) {
                return Err(EncodeError::Invalid(
                    "audio data length is not channels * frames * 4",
                ));
            }
            if audio.track >= MAX_AUDIO_TRACKS {
                return Err(EncodeError::Invalid("audio track over 6"));
            }
            check_size(19 + audio.data.len(), TYPE_AUDIO)?;
            out.extend_from_slice(&audio.timestamp_ns.to_le_bytes());
            out.push(audio.track);
            out.extend_from_slice(&audio.sample_rate.to_le_bytes());
            put_u16(out, audio.channels);
            out.extend_from_slice(&audio.frames.to_le_bytes());
            out.extend_from_slice(&audio.data);
            Ok(TYPE_AUDIO)
        }
        Message::Bye(bye) => {
            put_u16(out, bye.reason.code());
            Ok(TYPE_BYE)
        }
        Message::Ping(ping) => {
            out.extend_from_slice(&ping.t1.to_le_bytes());
            Ok(TYPE_PING)
        }
        Message::Pong(pong) => {
            for t in [pong.t1, pong.t2, pong.t3] {
                out.extend_from_slice(&t.to_le_bytes());
            }
            Ok(TYPE_PONG)
        }
        Message::SenderStats(stats) => {
            out.extend_from_slice(&stats.queued_ms.to_le_bytes());
            out.extend_from_slice(&stats.dropped_frames.to_le_bytes());
            out.extend_from_slice(&stats.encode_us.to_le_bytes());
            Ok(TYPE_SENDER_STATS)
        }
        Message::KeyframeRequest => Ok(TYPE_KEYFRAME_REQUEST),
        Message::Subscribe(subscribe) => {
            if subscribe.tracks >> MAX_AUDIO_TRACKS != 0 {
                return Err(EncodeError::Invalid("audio track over 6"));
            }
            put_bool(out, subscribe.video);
            out.push(subscribe.tracks);
            Ok(TYPE_SUBSCRIBE)
        }
        Message::ReceiverReport(report) => {
            for value in report_fields(report) {
                out.extend_from_slice(&value.to_le_bytes());
            }
            Ok(TYPE_RECEIVER_REPORT)
        }
    }
}

/// A report's fields in wire order.
fn report_fields(report: &ReceiverReport) -> [u32; 8] {
    [
        report.frames,
        report.transit_p50_us,
        report.transit_p90_us,
        report.transit_floor_us,
        report.rtt_us,
        report.rtt_min_us,
        report.dropped,
        report.capacity_kbps,
    ]
}

/// Early rejection of large media payloads, so an oversized frame is never
/// copied. `encode` still checks the final length.
fn check_size(len: usize, message_type: u16) -> Result<(), EncodeError> {
    let limit = max_payload(message_type);
    if len > limit as usize {
        return Err(EncodeError::TooLarge { len, limit });
    }
    Ok(())
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_bool(out: &mut Vec<u8>, value: bool) {
    out.push(u8::from(value));
}

fn put_str(out: &mut Vec<u8>, value: &str) -> Result<(), EncodeError> {
    if value.len() > limits::STRING {
        return Err(EncodeError::Invalid("string longer than limits::STRING"));
    }
    put_u16(out, value.len() as u16);
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

// ---- payload decoding ----

fn decode(message_type: u16, payload: Vec<u8>) -> Result<Message, &'static str> {
    let mut cur = Cursor {
        buf: &payload,
        pos: 0,
    };
    match message_type {
        TYPE_HELLO => {
            let protocol = cur.u16()?;
            let plugin_version = cur.string()?;
            let id = cur.string()?;
            let name = cur.string()?;
            let count = cur.u8()?;
            let codecs = cur
                .take(usize::from(count))?
                .iter()
                .map(|&id| Codec::from_id(id))
                .collect();
            let auth = if cur.bool()? {
                Auth::Paired
            } else {
                Auth::Open
            };
            cur.finish()?;
            Ok(Message::Hello(Hello {
                protocol,
                plugin_version,
                id,
                name,
                codecs,
                auth,
            }))
        }
        TYPE_STREAM_INFO => {
            let codec = Codec::from_id(cur.u8()?);
            let video = if cur.bool()? {
                let width = cur.u32()?;
                let height = cur.u32()?;
                let matrix = cur.f32s()?;
                let range_min = cur.f32s()?;
                let range_max = cur.f32s()?;
                let full_range = cur.bool()?;
                let transfer = match cur.u8()? {
                    0 => Transfer::Sdr,
                    1 => Transfer::Pq,
                    2 => Transfer::Hlg,
                    _ => return Err("unknown transfer function"),
                };
                let len = usize::from(cur.u16()?);
                let extradata = cur.take(len)?.to_vec();
                Some(VideoInfo {
                    width,
                    height,
                    color: ColorInfo {
                        matrix,
                        range_min,
                        range_max,
                        full_range,
                    },
                    transfer,
                    extradata,
                })
            } else {
                None
            };
            let audio_tracks = cur.u8()?;
            if audio_tracks >> MAX_AUDIO_TRACKS != 0 {
                return Err("audio track over 6");
            }
            cur.finish()?;
            Ok(Message::StreamInfo(StreamInfo {
                codec,
                video,
                audio_tracks,
            }))
        }
        TYPE_VIDEO => {
            let timestamp_ns = cur.u64()?;
            let flags = cur.u8()?;
            if flags & !0b111 != 0 {
                return Err("unknown video flags");
            }
            let colour_len = if flags & 4 != 0 {
                let len = cur.u32()? as usize;
                if len >= payload.len() - cur.pos {
                    return Err("video alpha is missing or longer than the payload");
                }
                Some(len)
            } else {
                None
            };
            let prefix = cur.pos;
            let mut data = without_prefix(payload, prefix);
            let alpha = colour_len.map_or_else(Vec::new, |len| data.split_off(len));
            Ok(Message::Video(Video {
                timestamp_ns,
                keyframe: flags & 1 != 0,
                catch_up: flags & 2 != 0,
                data,
                alpha,
            }))
        }
        TYPE_VIDEO_PART => {
            let timestamp_ns = cur.u64()?;
            let index = cur.u16()?;
            let flags = cur.u8()?;
            if flags & !1 != 0 {
                return Err("unknown video part flags");
            }
            let prefix = cur.pos;
            Ok(Message::VideoPart(VideoPart {
                timestamp_ns,
                index,
                last: flags & 1 != 0,
                data: without_prefix(payload, prefix),
            }))
        }
        TYPE_AUDIO => {
            let timestamp_ns = cur.u64()?;
            let track = cur.u8()?;
            if track >= MAX_AUDIO_TRACKS {
                return Err("audio track over 6");
            }
            let sample_rate = cur.u32()?;
            let channels = cur.u16()?;
            let frames = cur.u32()?;
            let prefix = cur.pos;
            let mut audio = Audio {
                timestamp_ns,
                track,
                sample_rate,
                channels,
                frames,
                data: Vec::new(),
            };
            if audio.expected_len() != Some(payload.len() - prefix) {
                return Err("audio data length is not channels * frames * 4");
            }
            audio.data = without_prefix(payload, prefix);
            Ok(Message::Audio(audio))
        }
        TYPE_BYE => {
            let reason = ByeReason::from_code(cur.u16()?);
            cur.finish()?;
            Ok(Message::Bye(Bye { reason }))
        }
        TYPE_PING => {
            let t1 = cur.u64()?;
            cur.finish()?;
            Ok(Message::Ping(Ping { t1 }))
        }
        TYPE_PONG => {
            let (t1, t2, t3) = (cur.u64()?, cur.u64()?, cur.u64()?);
            cur.finish()?;
            Ok(Message::Pong(Pong { t1, t2, t3 }))
        }
        TYPE_SENDER_STATS => {
            let stats = SenderStats {
                queued_ms: cur.u32()?,
                dropped_frames: cur.u64()?,
                encode_us: cur.u32()?,
            };
            cur.finish()?;
            Ok(Message::SenderStats(stats))
        }
        TYPE_KEYFRAME_REQUEST => {
            cur.finish()?;
            Ok(Message::KeyframeRequest)
        }
        TYPE_SUBSCRIBE => {
            let video = cur.bool()?;
            let tracks = cur.u8()?;
            if tracks >> MAX_AUDIO_TRACKS != 0 {
                return Err("audio track over 6");
            }
            cur.finish()?;
            Ok(Message::Subscribe(Subscribe { video, tracks }))
        }
        TYPE_RECEIVER_REPORT => {
            let report = ReceiverReport {
                frames: cur.u32()?,
                transit_p50_us: cur.u32()?,
                transit_p90_us: cur.u32()?,
                transit_floor_us: cur.u32()?,
                rtt_us: cur.u32()?,
                rtt_min_us: cur.u32()?,
                dropped: cur.u32()?,
                capacity_kbps: cur.u32()?,
            };
            cur.finish()?;
            Ok(Message::ReceiverReport(report))
        }
        _ => unreachable!("read_message skips unknown types"),
    }
}

/// Turns a payload into its media data in place, without a second allocation.
fn without_prefix(mut payload: Vec<u8>, prefix: usize) -> Vec<u8> {
    payload.drain(..prefix);
    payload
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.buf.len())
            .ok_or("payload too short")?;
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        Ok(self.take(N)?.try_into().expect("take returns N bytes"))
    }

    fn u8(&mut self) -> Result<u8, &'static str> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, &'static str> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Result<u32, &'static str> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Result<u64, &'static str> {
        self.array().map(u64::from_le_bytes)
    }

    fn f32s<const N: usize>(&mut self) -> Result<[f32; N], &'static str> {
        let mut values = [0f32; N];
        for value in &mut values {
            *value = self.array().map(f32::from_le_bytes)?;
        }
        Ok(values)
    }

    fn bool(&mut self) -> Result<bool, &'static str> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("bool is neither 0 nor 1"),
        }
    }

    fn string(&mut self) -> Result<String, &'static str> {
        let len = usize::from(self.u16()?);
        if len > limits::STRING {
            return Err("string longer than limits::STRING");
        }
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| "string is not UTF-8")
    }

    fn finish(&self) -> Result<(), &'static str> {
        if self.pos == self.buf.len() {
            Ok(())
        } else {
            Err("trailing bytes after payload")
        }
    }
}

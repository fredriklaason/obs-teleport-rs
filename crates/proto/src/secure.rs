//! Encrypted transport (docs/DESIGN.md §4, §10, D5): a Noise
//! `NNpsk0_25519_ChaChaPoly_BLAKE2s` handshake keyed by the pairing code, then
//! the plaintext byte stream cut into Noise transport messages.
//!
//! On the wire every Noise message, handshake or transport, is a `u16`
//! little-endian length followed by that many bytes. Message framing
//! ([`crate::read_message`]) runs above, on the decrypted stream.
//!
//! A responder that cannot authenticate the first handshake message answers
//! with an empty message, so the initiator can say "wrong code".
//!
//! Each direction keeps its own nonce, so the reading and writing halves can
//! live on different threads without sharing mutable state.

use std::fmt;
use std::io::{self, IoSlice, Read, Write};
use std::sync::Arc;

use snow::StatelessTransportState;

use crate::pairing::PairingCode;

const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
/// Largest Noise message.
const MAX_MESSAGE: usize = 65_535;
/// ChaCha20-Poly1305 tag.
const TAG: usize = 16;
/// Plaintext per transport message.
const MAX_CHUNK: usize = MAX_MESSAGE - TAG;
/// The `u16` length in front of every Noise message.
const HEADER: usize = 2;

#[derive(Debug)]
pub enum HandshakeError {
    Io(io::Error),
    /// The peer does not know the pairing code, or the handshake was
    /// tampered with.
    Rejected,
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HandshakeError::Io(e) => write!(f, "handshake failed: {e}"),
            HandshakeError::Rejected => f.write_str("pairing code rejected"),
        }
    }
}

impl std::error::Error for HandshakeError {}

impl From<io::Error> for HandshakeError {
    fn from(e: io::Error) -> Self {
        HandshakeError::Io(e)
    }
}

/// Keys for both directions after a successful handshake.
#[derive(Clone)]
pub struct Session(Arc<StatelessTransportState>);

impl Session {
    /// Runs the initiator (receiver) side. `prologue` must be the same bytes
    /// on both sides; the plaintext Hellos go there, so tampering with them
    /// fails the handshake.
    pub fn initiate<S: Read + Write>(
        stream: &mut S,
        code: &PairingCode,
        prologue: &[u8],
    ) -> Result<Session, HandshakeError> {
        let psk = code.psk();
        let mut noise = builder(&psk, prologue)?
            .build_initiator()
            .map_err(|_| HandshakeError::Rejected)?;
        let mut buf = vec![0u8; MAX_MESSAGE];
        let len = noise
            .write_message(&[], &mut buf)
            .map_err(|_| HandshakeError::Rejected)?;
        write_frame(stream, &buf[..len])?;
        let message = read_frame(stream)?.ok_or(HandshakeError::Io(eof()))?;
        if message.is_empty() {
            return Err(HandshakeError::Rejected);
        }
        noise
            .read_message(&message, &mut buf)
            .map_err(|_| HandshakeError::Rejected)?;
        finish(noise)
    }

    /// Runs the responder (sender) side.
    pub fn respond<S: Read + Write>(
        stream: &mut S,
        code: &PairingCode,
        prologue: &[u8],
    ) -> Result<Session, HandshakeError> {
        let psk = code.psk();
        let mut noise = builder(&psk, prologue)?
            .build_responder()
            .map_err(|_| HandshakeError::Rejected)?;
        let mut buf = vec![0u8; MAX_MESSAGE];
        let message = read_frame(stream)?.ok_or(HandshakeError::Io(eof()))?;
        if noise.read_message(&message, &mut buf).is_err() {
            // An empty Noise message tells the initiator its code was wrong,
            // rather than leaving it to guess from a closed socket.
            let _ = write_frame(stream, &[]);
            return Err(HandshakeError::Rejected);
        }
        let len = noise
            .write_message(&[], &mut buf)
            .map_err(|_| HandshakeError::Rejected)?;
        write_frame(stream, &buf[..len])?;
        finish(noise)
    }

    /// The encrypting half over `inner`.
    pub fn writer<W: Write>(&self, inner: W) -> SecureWriter<W> {
        SecureWriter {
            inner,
            keys: self.0.clone(),
            nonce: 0,
            buf: vec![0u8; HEADER + MAX_MESSAGE],
            gather: Vec::new(),
        }
    }

    /// The decrypting half over `inner`.
    pub fn reader<R: Read>(&self, inner: R) -> SecureReader<R> {
        SecureReader {
            inner,
            keys: self.0.clone(),
            nonce: 0,
            cipher: vec![0u8; MAX_MESSAGE],
            plain: vec![0u8; MAX_MESSAGE],
            pos: 0,
            end: 0,
        }
    }
}

fn builder<'a>(psk: &'a [u8; 32], prologue: &'a [u8]) -> Result<snow::Builder<'a>, HandshakeError> {
    let params = PATTERN.parse().map_err(|_| HandshakeError::Rejected)?;
    snow::Builder::new(params)
        .psk(0, psk)
        .and_then(|b| b.prologue(prologue))
        .map_err(|_| HandshakeError::Rejected)
}

fn finish(noise: snow::HandshakeState) -> Result<Session, HandshakeError> {
    noise
        .into_stateless_transport_mode()
        .map(|keys| Session(Arc::new(keys)))
        .map_err(|_| HandshakeError::Rejected)
}

fn eof() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed during handshake")
}

fn header(len: usize) -> io::Result<[u8; HEADER]> {
    u16::try_from(len)
        .map(u16::to_le_bytes)
        .map_err(|_| io::Error::other("noise message too long"))
}

/// One handshake message. It allocates; the handshake is two messages.
fn write_frame<W: Write + ?Sized>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(HEADER + bytes.len());
    frame.extend_from_slice(&header(bytes.len())?);
    frame.extend_from_slice(bytes);
    writer.write_all(&frame)
}

/// One handshake message, or `None` on a clean end of stream.
fn read_frame<R: Read + ?Sized>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let Some(len) = read_header(reader)? else {
        return Ok(None);
    };
    let mut message = vec![0u8; len];
    reader.read_exact(&mut message)?;
    Ok(Some(message))
}

/// The length of the next Noise message, or `None` on a clean end of stream.
fn read_header<R: Read + ?Sized>(reader: &mut R) -> io::Result<Option<usize>> {
    let mut len = [0u8; HEADER];
    let mut filled = 0;
    while filled < HEADER {
        match reader.read(&mut len[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(eof()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Some(usize::from(u16::from_le_bytes(len))))
}

/// Encrypts everything written to it. Each `write` sends at most one Noise
/// message, so `write_all` of a large message becomes several.
pub struct SecureWriter<W> {
    inner: W,
    keys: Arc<StatelessTransportState>,
    nonce: u64,
    /// One framed message: the length, then the ciphertext encrypted in
    /// place after it, so it goes out in one `write_all`.
    buf: Vec<u8>,
    /// Scratch for gathering multiple vectored slices into one Noise chunk.
    gather: Vec<u8>,
}

impl<W: Write> Write for SecureWriter<W> {
    fn write(&mut self, plain: &[u8]) -> io::Result<usize> {
        let chunk = &plain[..plain.len().min(MAX_CHUNK)];
        let len = self
            .keys
            .write_message(self.nonce, chunk, &mut self.buf[HEADER..])
            .map_err(|e| io::Error::other(format!("encrypt: {e}")))?;
        self.nonce += 1;
        self.buf[..HEADER].copy_from_slice(&header(len)?);
        self.inner.write_all(&self.buf[..HEADER + len])?;
        Ok(chunk.len())
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        let mut non_empty = bufs.iter().filter(|b| !b.is_empty());
        let Some(first) = non_empty.next() else {
            return Ok(0);
        };
        if first.len() >= MAX_CHUNK || non_empty.next().is_none() {
            return self.write(first);
        }
        self.gather.clear();
        for buf in bufs {
            if buf.is_empty() {
                continue;
            }
            let take = buf.len().min(MAX_CHUNK - self.gather.len());
            self.gather.extend_from_slice(&buf[..take]);
            if self.gather.len() == MAX_CHUNK {
                break;
            }
        }
        let len = self
            .keys
            .write_message(self.nonce, &self.gather, &mut self.buf[HEADER..])
            .map_err(|e| io::Error::other(format!("encrypt: {e}")))?;
        self.nonce += 1;
        self.buf[..HEADER].copy_from_slice(&header(len)?);
        self.inner.write_all(&self.buf[..HEADER + len])?;
        Ok(self.gather.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Decrypts the stream; a message that fails authentication is an
/// `InvalidData` error and the connection must close.
pub struct SecureReader<R> {
    inner: R,
    keys: Arc<StatelessTransportState>,
    nonce: u64,
    /// One Noise message as read off the wire.
    cipher: Vec<u8>,
    /// Its plaintext; `plain[pos..end]` is not read yet. As long as the
    /// ciphertext: snow copies it here and decrypts in place, and allocates
    /// a buffer of its own when this one is shorter.
    plain: Vec<u8>,
    pos: usize,
    end: usize,
}

impl<R: Read> Read for SecureReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        // Loop: an empty transport message must not read as end of stream.
        while self.pos == self.end {
            let Some(len) = read_header(&mut self.inner)? else {
                return Ok(0);
            };
            let message = &mut self.cipher[..len];
            self.inner.read_exact(message)?;
            let len = self
                .keys
                .read_message(self.nonce, message, &mut self.plain)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "decrypt failed"))?;
            self.nonce += 1;
            self.pos = 0;
            self.end = len;
        }
        let n = out.len().min(self.end - self.pos);
        out[..n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both ends of a session, handshaken in memory.
    fn pair() -> (Session, Session) {
        let psk = [7u8; 32];
        let mut initiator = builder(&psk, b"").unwrap().build_initiator().unwrap();
        let mut responder = builder(&psk, b"").unwrap().build_responder().unwrap();
        let (mut message, mut payload) = (vec![0u8; MAX_MESSAGE], vec![0u8; MAX_MESSAGE]);
        let len = initiator.write_message(&[], &mut message).unwrap();
        responder
            .read_message(&message[..len], &mut payload)
            .unwrap();
        let len = responder.write_message(&[], &mut message).unwrap();
        initiator
            .read_message(&message[..len], &mut payload)
            .unwrap();
        (finish(initiator).unwrap(), finish(responder).unwrap())
    }

    /// `SecureWriter::write` as it was when it allocated a frame per
    /// message, kept to hold the wire format.
    fn reference_write(
        keys: &StatelessTransportState,
        nonce: u64,
        plain: &[u8],
        out: &mut Vec<u8>,
    ) -> usize {
        let chunk = &plain[..plain.len().min(MAX_CHUNK)];
        let mut buf = vec![0u8; MAX_MESSAGE];
        let len = keys.write_message(nonce, chunk, &mut buf).unwrap();
        let header = u16::try_from(len).unwrap();
        let mut frame = Vec::with_capacity(2 + len);
        frame.extend_from_slice(&header.to_le_bytes());
        frame.extend_from_slice(&buf[..len]);
        out.write_all(&frame).unwrap();
        chunk.len()
    }

    /// Records the bytes and how many `write` calls brought them.
    #[derive(Default)]
    struct Recorder {
        bytes: Vec<u8>,
        calls: usize,
    }

    impl Write for Recorder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Hands out one byte per `read`.
    struct Trickle<'a>(&'a [u8]);

    impl Read for Trickle<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = out.len().min(self.0.len()).min(1);
            out[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn the_bytes_on_the_wire_are_the_old_framings_in_one_write_per_message() {
        let (initiator, _) = pair();
        let mut writer = initiator.writer(Recorder::default());
        let mut expected = Vec::new();
        let mut nonce = 0;
        let sizes = [0, 1, 1000, MAX_CHUNK - 1, MAX_CHUNK, MAX_CHUNK + 1, 200_000];
        for size in sizes {
            let plain = pattern(size);
            let sent = writer.write(&plain).unwrap();
            assert_eq!(
                sent,
                reference_write(&initiator.0, nonce, &plain, &mut expected)
            );
            nonce += 1;
        }
        let plain = pattern(200_000);
        writer.write_all(&plain).unwrap();
        let mut rest = &plain[..];
        while !rest.is_empty() {
            rest = &rest[reference_write(&initiator.0, nonce, rest, &mut expected)..];
            nonce += 1;
        }
        assert!(writer.inner.bytes == expected, "wire bytes differ");
        assert_eq!(writer.inner.calls as u64, nonce);
    }

    #[test]
    fn the_stream_reads_back_whole_through_empty_messages_and_split_reads() {
        let (initiator, responder) = pair();
        let mut writer = initiator.writer(Vec::new());
        let first = pattern(200_000);
        let second = pattern(5);
        assert_eq!(writer.write(&[]).unwrap(), 0);
        writer.write_all(&first).unwrap();
        assert_eq!(writer.write(&[]).unwrap(), 0);
        assert_eq!(writer.write(&[]).unwrap(), 0);
        writer.write_all(&second).unwrap();
        assert_eq!(writer.write(&[]).unwrap(), 0);
        let wire = writer.inner;

        for size in [1, 3, 1000, MAX_MESSAGE + 1] {
            let mut reader = responder.reader(Trickle(&wire));
            let mut read = Vec::new();
            let mut out = vec![0u8; size];
            loop {
                match reader.read(&mut out).unwrap() {
                    0 => break,
                    n => read.extend_from_slice(&out[..n]),
                }
            }
            assert_eq!(read.len(), first.len() + second.len(), "reads of {size}");
            assert!(read[..first.len()] == first[..] && read[first.len()..] == second[..]);
        }
    }

    #[test]
    fn a_truncated_message_is_an_error_not_the_end() {
        let (initiator, responder) = pair();
        let mut writer = initiator.writer(Vec::new());
        writer.write_all(&pattern(100)).unwrap();
        let wire = writer.inner;
        for cut in [1, HEADER, wire.len() - 1] {
            let mut reader = responder.reader(&wire[..cut]);
            let error = reader.read_to_end(&mut Vec::new()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
        }
    }

    #[test]
    fn messages_that_do_not_authenticate_are_invalid_data() {
        let (initiator, responder) = pair();
        let mut writer = initiator.writer(Vec::new());
        writer.write_all(&pattern(100)).unwrap();
        let mut flipped = writer.inner;
        flipped[HEADER + 10] ^= 1;
        let short = [3, 0, 1, 2, 3];
        for wire in [&flipped[..], &short[..]] {
            let mut reader = responder.reader(wire);
            let error = reader.read(&mut [0u8; 8]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn write_vectored_packs_small_slices_into_one_noise_message() {
        let (initiator, responder) = pair();
        let mut writer = initiator.writer(Recorder::default());
        let a = pattern(12_000);
        let b = pattern(15_000);
        let c = pattern(18_000);
        let bufs = [IoSlice::new(&a), IoSlice::new(&b), IoSlice::new(&c)];
        let written = writer.write_vectored(&bufs).unwrap();
        assert_eq!(written, a.len() + b.len() + c.len());
        assert_eq!(writer.inner.calls, 1, "expected one Noise message");

        let mut reader = responder.reader(&writer.inner.bytes[..]);
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        let expected = [a, b, c].concat();
        assert_eq!(out, expected);
    }
}

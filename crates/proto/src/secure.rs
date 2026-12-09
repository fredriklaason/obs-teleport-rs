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
use std::io::{self, Read, Write};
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
            buf: vec![0u8; MAX_MESSAGE],
        }
    }

    /// The decrypting half over `inner`.
    pub fn reader<R: Read>(&self, inner: R) -> SecureReader<R> {
        SecureReader {
            inner,
            keys: self.0.clone(),
            nonce: 0,
            plain: Vec::new(),
            pos: 0,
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

fn write_frame<W: Write + ?Sized>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    let len = u16::try_from(bytes.len()).map_err(|_| io::Error::other("noise message too long"))?;
    let mut frame = Vec::with_capacity(2 + bytes.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(bytes);
    writer.write_all(&frame)
}

/// One length-prefixed Noise message, or `None` on a clean end of stream.
fn read_frame<R: Read + ?Sized>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 2];
    let mut filled = 0;
    while filled < 2 {
        match reader.read(&mut len[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(eof()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let mut message = vec![0u8; usize::from(u16::from_le_bytes(len))];
    reader.read_exact(&mut message)?;
    Ok(Some(message))
}

/// Encrypts everything written to it. Each `write` sends at most one Noise
/// message, so `write_all` of a large message becomes several.
pub struct SecureWriter<W> {
    inner: W,
    keys: Arc<StatelessTransportState>,
    nonce: u64,
    buf: Vec<u8>,
}

impl<W: Write> Write for SecureWriter<W> {
    fn write(&mut self, plain: &[u8]) -> io::Result<usize> {
        let chunk = &plain[..plain.len().min(MAX_CHUNK)];
        let len = self
            .keys
            .write_message(self.nonce, chunk, &mut self.buf)
            .map_err(|e| io::Error::other(format!("encrypt: {e}")))?;
        self.nonce += 1;
        write_frame(&mut self.inner, &self.buf[..len])?;
        Ok(chunk.len())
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
    plain: Vec<u8>,
    pos: usize,
}

impl<R: Read> Read for SecureReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        // Loop: an empty transport message must not read as end of stream.
        while self.pos == self.plain.len() {
            let Some(message) = read_frame(&mut self.inner)? else {
                return Ok(0);
            };
            self.plain.resize(message.len(), 0);
            let len = self
                .keys
                .read_message(self.nonce, &message, &mut self.plain)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "decrypt failed"))?;
            self.nonce += 1;
            self.plain.truncate(len);
            self.pos = 0;
        }
        let n = out.len().min(self.plain.len() - self.pos);
        out[..n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

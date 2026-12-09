//! Pairing codes (docs/DESIGN.md §10): 128 random bits, shown as 26 base32
//! characters in groups. The code is the shared secret of the Noise
//! handshake; it is high-entropy, so no key stretching is needed.

use std::fmt;

use blake2::{Blake2s256, Digest};

/// RFC 4648 base32 alphabet, without padding.
const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const CHARS: usize = 26;
/// Characters per display group.
const GROUP: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PairingCode([u8; 16]);

impl PairingCode {
    /// A new random code from the OS generator.
    pub fn generate() -> Result<PairingCode, getrandom::Error> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)?;
        Ok(PairingCode(bytes))
    }

    pub fn from_bytes(bytes: [u8; 16]) -> PairingCode {
        PairingCode(bytes)
    }

    /// Parses a code as typed: case, spaces and dashes are ignored, and the
    /// look-alikes 0, 1 and 8 are read as O, I and B.
    pub fn parse(text: &str) -> Option<PairingCode> {
        let mut bits: u128 = 0;
        let mut count = 0;
        for c in text.chars() {
            if !c.is_ascii() {
                return None;
            }
            let c = match c.to_ascii_uppercase() {
                ' ' | '-' | '\t' => continue,
                '0' => 'O',
                '1' => 'I',
                '8' => 'B',
                c => c,
            };
            let value = ALPHABET.iter().position(|&a| a == c as u8)?;
            count += 1;
            if count > CHARS {
                return None;
            }
            // 26 × 5 = 130 bits: the first character carries only 3.
            if count == 1 && value >= 8 {
                return None;
            }
            bits = (bits << 5) | value as u128;
        }
        (count == CHARS).then(|| PairingCode(bits.to_be_bytes()))
    }

    /// The Noise pre-shared key: BLAKE2s of a label and the code, so the key
    /// is the full 32 bytes Noise requires.
    pub fn psk(&self) -> [u8; 32] {
        let mut hash = Blake2s256::new();
        hash.update(b"obs-teleport-rs pairing v1");
        hash.update(self.0);
        hash.finalize().into()
    }
}

impl fmt::Display for PairingCode {
    /// `ABCDE-FGHIJ-KLMNO-PQRST-UVWXY-Z`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bits = u128::from_be_bytes(self.0);
        for i in 0..CHARS {
            if i > 0 && i % GROUP == 0 {
                f.write_str("-")?;
            }
            let shift = 5 * (CHARS - 1 - i);
            let value = ((bits >> shift) & 0x1f) as usize;
            write!(f, "{}", ALPHABET[value] as char)?;
        }
        Ok(())
    }
}

impl fmt::Debug for PairingCode {
    /// Never prints the secret.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(..)")
    }
}

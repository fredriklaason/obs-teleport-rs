//! mDNS announce record (docs/DESIGN.md §5): [`Announce`] ↔ TXT key/value pairs.
//!
//! Keys: `id`, `name`, `proto`, `auth=open|paired`, `codecs=jpeg,...`,
//! `video=0|1`, `audio=0|1`, `ver`. Parsing ignores unknown keys and unknown
//! codec names, and uses the first value of a repeated key (RFC 6763 §6.4).

use std::fmt;

use crate::message::Codec;

/// DNS-SD service type the sender registers and the receiver browses.
pub const SERVICE_TYPE: &str = "_obsteleport-rs._tcp.local.";

/// RFC 6763 §6.1: one TXT string, `key=value`, is at most 255 bytes.
const MAX_ENTRY: usize = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Auth {
    Open,
    Paired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announce {
    /// Stable sender id.
    pub id: String,
    /// Display name.
    pub name: String,
    pub protocol: u16,
    pub auth: Auth,
    /// Codecs the sender offers. Codecs this version cannot name are omitted
    /// from the record and dropped when parsing one.
    pub codecs: Vec<Codec>,
    pub has_audio: bool,
    pub has_video: bool,
    /// Plugin version.
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnounceError {
    /// A required key (`id`, `name`, `proto` or `auth`) is absent.
    Missing(&'static str),
    /// A key's value cannot be parsed.
    Invalid(&'static str),
}

impl fmt::Display for AnnounceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AnnounceError::Missing(key) => write!(f, "TXT record lacks `{key}`"),
            AnnounceError::Invalid(key) => write!(f, "TXT record has an invalid `{key}`"),
        }
    }
}

impl std::error::Error for AnnounceError {}

impl Announce {
    /// TXT pairs for registration. Free-text values that would overflow one
    /// TXT string are cut at a character boundary.
    pub fn to_txt(&self) -> Vec<(&'static str, String)> {
        let codecs: Vec<&str> = self
            .codecs
            .iter()
            .filter_map(|codec| codec.name())
            .collect();
        let auth = match self.auth {
            Auth::Open => "open",
            Auth::Paired => "paired",
        };
        [
            ("id", self.id.clone()),
            ("name", self.name.clone()),
            ("proto", self.protocol.to_string()),
            ("auth", auth.to_owned()),
            ("codecs", codecs.join(",")),
            ("video", flag(self.has_video)),
            ("audio", flag(self.has_audio)),
            ("ver", self.version.clone()),
        ]
        .into_iter()
        .map(|(key, value)| (key, fit(key, value)))
        .collect()
    }

    /// Parses TXT pairs as browsed. Absent `codecs`, `video` and `audio` mean
    /// none; absent `ver` is empty.
    pub fn from_txt<I, K, V>(pairs: I) -> Result<Self, AnnounceError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut fields: [Option<String>; 8] = Default::default();
        const KEYS: [&str; 8] = [
            "id", "name", "proto", "auth", "codecs", "video", "audio", "ver",
        ];
        for (key, value) in pairs {
            if let Some(slot) = KEYS.iter().position(|known| *known == key.as_ref()) {
                fields[slot].get_or_insert_with(|| value.as_ref().to_owned());
            }
        }
        let [id, name, proto, auth, codecs, video, audio, ver] = fields;

        let protocol = proto
            .ok_or(AnnounceError::Missing("proto"))?
            .parse()
            .map_err(|_| AnnounceError::Invalid("proto"))?;
        let auth = match auth.as_deref() {
            Some("open") => Auth::Open,
            Some("paired") => Auth::Paired,
            Some(_) => return Err(AnnounceError::Invalid("auth")),
            None => return Err(AnnounceError::Missing("auth")),
        };
        let codecs = codecs
            .as_deref()
            .unwrap_or("")
            .split(',')
            .filter_map(|name| Codec::from_name(name.trim()))
            .collect();
        Ok(Announce {
            id: id.ok_or(AnnounceError::Missing("id"))?,
            name: name.ok_or(AnnounceError::Missing("name"))?,
            protocol,
            auth,
            codecs,
            has_audio: parse_flag(audio, "audio")?,
            has_video: parse_flag(video, "video")?,
            version: ver.unwrap_or_default(),
        })
    }
}

fn flag(value: bool) -> String {
    if value { "1" } else { "0" }.to_owned()
}

fn parse_flag(value: Option<String>, key: &'static str) -> Result<bool, AnnounceError> {
    match value.as_deref() {
        None | Some("0") => Ok(false),
        Some("1") => Ok(true),
        Some(_) => Err(AnnounceError::Invalid(key)),
    }
}

fn fit(key: &str, mut value: String) -> String {
    let max = MAX_ENTRY - key.len() - 1;
    if value.len() > max {
        let mut end = max;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
    }
    value
}

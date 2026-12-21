//! The plugin version the PC at the other end runs, from its Hello.

use std::fmt;

/// A release version. Peers send theirs as free text; only one that reads
/// as a version is kept, so the rest is never shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
}

impl Version {
    /// This plugin's.
    pub fn ours() -> Option<Version> {
        Version::parse(env!("CARGO_PKG_VERSION"))
    }

    /// "1.9.2", or a pre-release or build of it ("2.0.0-rc.1").
    pub fn parse(text: &str) -> Option<Version> {
        let mut parts = text.split(['-', '+']).next()?.split('.').map(str::parse);
        let mut next = || parts.next()?.ok();
        let version = Version {
            major: next()?,
            minor: next()?,
            patch: next()?,
        };
        parts.next().is_none().then_some(version)
    }

    /// Which PC to update, seen from one running `self`, when `peer` at the
    /// other end runs `theirs`. Patch releases work with each other and
    /// often change one end only, so they ask for nothing.
    pub fn update_text(self, peer: &str, theirs: Version) -> Option<String> {
        let release = |v: Version| (v.major, v.minor);
        match release(theirs).cmp(&release(self)) {
            std::cmp::Ordering::Less => Some(format!(
                "Update Teleport RS on '{peer}'. It has {theirs} and this PC has {self}."
            )),
            std::cmp::Ordering::Greater => Some(format!(
                "Update Teleport RS on this PC. It has {self} and '{peer}' has {theirs}."
            )),
            std::cmp::Ordering::Equal => None,
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// " v1.9.2" after a peer's name in the log; nothing when it is not known.
pub(crate) fn suffix(version: Option<Version>) -> String {
    version.map_or(String::new(), |v| format!(" v{v}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn only_versions_are_read() {
        assert_eq!(v("1.10.2").to_string(), "1.10.2");
        assert_eq!(v("2.0.0-rc.1"), v("2.0.0"));
        assert!(v("1.10.0") > v("1.9.9"));
        for text in ["", "future", "1.9", "1.9.2.1", "1.9.x", "1.9.70000", "<b>"] {
            assert_eq!(Version::parse(text), None, "{text}");
        }
        assert!(Version::ours().is_some());
    }

    #[test]
    fn the_older_end_is_the_one_to_update() {
        assert_eq!(
            v("1.10.0").update_text("Gaming PC", v("1.9.2")).as_deref(),
            Some("Update Teleport RS on 'Gaming PC'. It has 1.9.2 and this PC has 1.10.0.")
        );
        assert_eq!(
            v("1.9.2").update_text("Gaming PC", v("1.10.0")).as_deref(),
            Some("Update Teleport RS on this PC. It has 1.9.2 and 'Gaming PC' has 1.10.0.")
        );
        assert_eq!(v("1.9.2").update_text("Gaming PC", v("1.9.1")), None);
    }
}

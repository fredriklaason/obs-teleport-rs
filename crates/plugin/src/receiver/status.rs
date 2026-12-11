//! Connection status and path changes shown in the source properties.

use engine::Status;
use engine::netinfo::{Link, Medium};
use engine::proto::Codec;

/// The status line. `track` is the audio track an audio-track source plays
/// (0..6), with the tracks the sender sends; `None` for the video source.
pub(super) fn describe(status: Option<&Status>, track: Option<(u8, u8)>) -> String {
    match status {
        None => "Not receiving.".into(),
        Some(Status::Searching) => "Looking for the sender…".into(),
        Some(Status::Connecting(addr)) => format!("Connecting to {addr}…"),
        Some(Status::Connected {
            addr,
            link,
            blocked_cable,
            sender,
            codec,
            encrypted,
            unwanted_video,
            failed_over,
            moved_from,
            ..
        }) => {
            let mut how = vec![];
            if track.is_none() {
                how.push(codec_name(codec).to_owned());
            }
            let moved = match (failed_over, moved_from) {
                (Some(lost), _) => format!(" {}", failover_text(*lost, *link)),
                (None, Some(from)) => format!(" {}", moved_up_text(*from, *link)),
                (None, None) => String::new(),
            };
            let link = link.to_string();
            if !link.is_empty() {
                how.push(link);
            }
            how.push(
                if *encrypted {
                    "encrypted"
                } else {
                    "unencrypted"
                }
                .to_owned(),
            );
            let how = how.join(", ");
            let blocked = match blocked_cable {
                Some(_) => format!(
                    " {} {}",
                    engine::receiver::cable_blocked_text(sender),
                    engine::receiver::BLOCKED_HOW
                ),
                None => String::new(),
            };
            let Some((track, sent)) = track else {
                return format!("Receiving '{sender}' from {addr} ({how}).{moved}{blocked}");
            };
            let mut text = format!(
                "Receiving track {} of '{sender}' from {addr} ({how}).{moved}{blocked}",
                track + 1
            );
            if sent & (1 << track) == 0 {
                text += &format!(
                    " It does not send track {}; tick it in the sender's Teleport RS settings.",
                    track + 1
                );
            }
            if *unwanted_video {
                text += " Its Teleport RS is older and sends its video here too: update it to save the bandwidth.";
            }
            text
        }
        Some(Status::PairingRequired {
            sender,
            rejected: false,
        }) => format!(
            "'{sender}' needs a pairing code. Enter the code shown in its Teleport RS settings."
        ),
        Some(Status::PairingRequired {
            sender,
            rejected: true,
        }) => format!(
            "'{sender}' rejected the pairing code. Check it against its Teleport RS settings."
        ),
        Some(Status::Disconnected(reason)) => format!("Disconnected: {reason}. Retrying."),
    }
}

/// "Lost the wired path; now on Wi-Fi 866 Mbit/s.": the connection moved
/// from a path that went quiet to another (docs/DESIGN.md §5).
fn failover_text(lost: Link, now: Link) -> String {
    let lost = match lost.medium {
        Medium::Wired => "Lost the wired path",
        Medium::Wireless => "Lost the Wi-Fi path",
        Medium::Virtual => "Lost the virtual path",
        Medium::Unknown => "Lost the path it was on",
    };
    match now.to_string() {
        now if now.is_empty() => format!("{lost}; now on another."),
        now => format!("{lost}; now on {now}."),
    }
}

/// "Moved from Wi-Fi to wired 1 Gbit/s.": the connection moved to a better
/// path while the one it was on still worked (docs/DESIGN.md §5).
fn moved_up_text(from: Link, now: Link) -> String {
    let from = match from.medium {
        Medium::Wired => "Moved from another wired path",
        Medium::Wireless => "Moved from Wi-Fi",
        Medium::Virtual => "Moved from a virtual path",
        Medium::Unknown => "Moved from the path it was on",
    };
    match now.to_string() {
        now if now.is_empty() => format!("{from} to a better one."),
        now => format!("{from} to {now}."),
    }
}

fn codec_name(codec: &Codec) -> &'static str {
    match codec {
        // A sender names only stream codecs; the capability is JPEG anyway.
        Codec::Jpeg | Codec::JpegStrips | Codec::Subscribe | Codec::Reports | Codec::NoVideo => {
            "JPEG"
        }
        Codec::H264 => "H.264",
        Codec::Hevc => "HEVC",
        Codec::Unknown(_) => "unknown codec",
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;

    fn connected(link: Link, blocked_cable: Option<SocketAddr>) -> Status {
        Status::Connected {
            addr: "[fe80::1%7]:7000".parse().unwrap(),
            link,
            blocked_cable,
            sender: "Studio".into(),
            codec: Codec::Jpeg,
            encrypted: true,
            unwanted_video: false,
            sends_video: true,
            failed_over: None,
            moved_from: None,
        }
    }

    #[test]
    fn the_status_names_the_link_it_receives_over() {
        let wired = Link {
            medium: Medium::Wired,
            mbps: Some(2500),
        };
        assert_eq!(
            describe(Some(&connected(wired, None)), None),
            "Receiving 'Studio' from [fe80::1%7]:7000 (JPEG, wired 2.5 Gbit/s, encrypted)."
        );
        assert_eq!(
            describe(Some(&connected(Link::UNKNOWN, None)), Some((0, 1))),
            "Receiving track 1 of 'Studio' from [fe80::1%7]:7000 (encrypted)."
        );
    }

    #[test]
    fn a_path_that_took_over_says_which_was_lost() {
        let wifi = Link {
            medium: Medium::Wireless,
            mbps: Some(866),
        };
        let wired = Link {
            medium: Medium::Wired,
            mbps: Some(1000),
        };
        let mut status = connected(wifi, None);
        if let Status::Connected { failed_over, .. } = &mut status {
            *failed_over = Some(wired);
        }
        assert_eq!(
            describe(Some(&status), None),
            "Receiving 'Studio' from [fe80::1%7]:7000 (JPEG, Wi-Fi 866 Mbit/s, encrypted). Lost the wired path; now on Wi-Fi 866 Mbit/s."
        );
        assert_eq!(
            failover_text(Link::UNKNOWN, Link::UNKNOWN),
            "Lost the path it was on; now on another."
        );
        let mut status = connected(wired, None);
        if let Status::Connected { moved_from, .. } = &mut status {
            *moved_from = Some(wifi);
        }
        assert_eq!(
            describe(Some(&status), None),
            "Receiving 'Studio' from [fe80::1%7]:7000 (JPEG, wired 1 Gbit/s, encrypted). Moved from Wi-Fi to wired 1 Gbit/s."
        );
    }

    #[test]
    fn a_blocked_cable_says_what_to_do_on_the_sender() {
        let wifi = Link {
            medium: Medium::Wireless,
            mbps: Some(866),
        };
        let text = describe(
            Some(&connected(wifi, Some("169.254.3.9:7000".parse().unwrap()))),
            None,
        );
        assert!(
            text.ends_with(
                "(JPEG, Wi-Fi 866 Mbit/s, encrypted). The direct cable to 'Studio' is blocked. On that PC, set the network to Private, or allow OBS Studio through the firewall on public networks."
            ),
            "{text}"
        );
    }
}

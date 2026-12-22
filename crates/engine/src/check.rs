//! What is wrong with a connection, in plain sentences for the receiver's
//! settings: the problem, then what to do about it.

use proto::Codec;

use crate::netinfo::{Link, Medium};
use crate::receiver::{AudioWanted, Status};
use crate::stats::Stats;
use crate::version::Version;

/// Frames dropped in a minute that make a problem, when they are also 1 %
/// of its frames. Fewer is a hiccup.
const DROPS_MIN: u64 = 10;

/// What is wrong with a connection and what to do about it, worst first, a
/// line each. Empty when nothing is, or not [`Status::Connected`].
pub fn problems(
    status: &Status,
    audio: Option<(AudioWanted, u8)>,
    stats: Option<&Stats>,
    sender_audio_buffering_ms: Option<u32>,
) -> Vec<String> {
    let Status::Connected {
        link,
        blocked_cable,
        sender,
        version,
        codec,
        unwanted_video,
        sends_video,
        ..
    } = status
    else {
        return Vec::new();
    };
    let mut problems = Vec::new();
    // The way out of a slow path, so ahead of what the path causes.
    if blocked_cable.is_some() {
        problems.push(format!(
            "{} {}",
            crate::receiver::cable_blocked_text(sender),
            crate::receiver::BLOCKED_HOW
        ));
    }
    if let Some((wanted @ AudioWanted::Only(n), available)) = audio
        && wanted.playing(available).is_none()
    {
        problems.push(format!(
            "Audio track {} is not sent. Tick it under Separate audio tracks on '{sender}'.",
            n + 1
        ));
    }
    let video = *sends_video && !matches!(audio, Some((AudioWanted::Only(_), _)));
    let jpeg = !matches!(codec, Codec::H264 | Codec::Hevc | Codec::Unknown(_));
    let dropped = stats
        .filter(|s| {
            let frames = s.dropped_last_minute.saturating_add(s.decoded_last_minute);
            s.dropped_last_minute >= DROPS_MIN.max(frames / 100)
        })
        .map(|s| s.dropped_last_minute);
    if video {
        let slow_wire = match link {
            Link {
                medium: Medium::Wired,
                mbps: Some(mbps @ 1..=100),
            } if jpeg => Some(mbps),
            _ => None,
        };
        let wifi = link.medium == Medium::Wireless && jpeg;
        let lost = dropped.map(|n| format!("{n} frames dropped in the last minute. "));
        let cause = if let Some(mbps) = slow_wire {
            Some(format!(
                "This PC's network connection runs at {mbps} Mbit/s, which is slow for JPEG. Check the cable and port, or choose HEVC on '{sender}'."
            ))
        } else if wifi && lost.is_some() {
            Some(format!(
                "Wi-Fi is often too slow for JPEG. Use a cable, or choose HEVC on '{sender}'."
            ))
        } else if wifi {
            Some(format!(
                "JPEG can stutter on Wi-Fi. If it does, use a cable or choose HEVC on '{sender}'."
            ))
        } else if lost.is_some() && jpeg {
            Some(format!(
                "The network or a PC can't keep up. Try Lower quality to avoid drops (under Show Advanced) on '{sender}'."
            ))
        } else if lost.is_some() {
            Some(format!(
                "The network or a PC can't keep up. Try a lower bitrate on '{sender}'."
            ))
        } else {
            None
        };
        if let Some(cause) = cause {
            problems.push(lost.unwrap_or_default() + &cause);
        }
    }
    if let Some(buf_ms) = sender_audio_buffering_ms {
        problems.push(format!(
            "Sender OBS added ~{buf_ms} ms of audio buffering. Restart OBS on the sender to lower delay."
        ));
    }
    let update = Version::ours()
        .zip(*version)
        .and_then(|(ours, theirs)| ours.update_text(sender, theirs));
    if *unwanted_video {
        problems.push("Update Teleport RS on the sender to save bandwidth. It still sends video to this audio track.".into());
    } else if let Some(update) = update {
        problems.push(update);
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected(link: Link) -> Status {
        Status::Connected {
            addr: "[fe80::1%7]:7000".parse().unwrap(),
            link,
            blocked_cable: None,
            sender: "Studio".into(),
            version: Version::ours(),
            codec: Codec::Jpeg,
            first_rtt_ns: Some(550_000),
            encrypted: true,
            unwanted_video: false,
            sends_video: true,
            failed_over: None,
            moved_from: None,
        }
    }

    fn stats(dropped_last_minute: u64) -> Stats {
        Stats {
            latency_p50_ms: 16.,
            latency_p95_ms: 18.,
            transit_ms: 15.,
            receive_ms: 1.,
            decode_ms: 1.,
            encode_ms: None,
            sender_queue_ms: None,
            rtt_ms: None,
            fps_in: 60.,
            fps_out: 60.,
            received_frames: 100_000,
            decoded_frames: 100_000,
            mbit_per_s: 300.,
            dropped_frames: 5_000,
            dropped_last_minute,
            decoded_last_minute: 3_600,
            audio_packets: 500,
            audio_gaps: 0,
            sender_audio_buffering_ms: None,
        }
    }

    fn found(status: &Status, dropped: u64) -> Vec<String> {
        let track = Some((AudioWanted::Track(0), 1));
        problems(status, track, Some(&stats(dropped)), None)
    }

    fn over(medium: Medium, mbps: u64, codec: Codec) -> Status {
        let link = Link {
            medium,
            mbps: Some(mbps),
        };
        let mut status = connected(link);
        if let Status::Connected { codec: sent, .. } = &mut status {
            *sent = codec;
        }
        status
    }

    #[test]
    fn a_healthy_connection_is_good_and_old_drops_do_not_change_that() {
        let status = over(Medium::Wired, 1000, Codec::Jpeg);
        // 5000 frames dropped earlier; 35 beside 3600 decoded is
        // under 1 % of the minute's frames.
        assert_eq!(found(&status, 35), Vec::<String>::new());
    }

    #[test]
    fn a_link_too_slow_for_jpeg_is_named_with_what_to_do() {
        let slow = &found(&over(Medium::Wired, 100, Codec::Jpeg), 0)[..];
        assert_eq!(
            slow,
            [
                "This PC's network connection runs at 100 Mbit/s, which is slow for JPEG. Check the cable and port, or choose HEVC on 'Studio'."
            ]
        );
        assert_eq!(
            found(&over(Medium::Wireless, 866, Codec::Jpeg), 0),
            ["JPEG can stutter on Wi-Fi. If it does, use a cable or choose HEVC on 'Studio'."]
        );
        for medium in [Medium::Wired, Medium::Wireless] {
            assert!(found(&over(medium, 100, Codec::Hevc), 0).is_empty());
        }
        // An audio track does not care.
        let track = Some((AudioWanted::Only(0), 1));
        let wifi = over(Medium::Wireless, 866, Codec::Jpeg);
        assert!(problems(&wifi, track, None, None).is_empty());
    }

    #[test]
    fn dropped_frames_are_one_line_with_their_likely_cause() {
        for (medium, codec, cause) in [
            (Medium::Wireless, Codec::Jpeg, "Wi-Fi is often too slow"),
            (
                Medium::Wired,
                Codec::Jpeg,
                "Try Lower quality to avoid drops (under Show Advanced) on 'Studio'.",
            ),
            (Medium::Wired, Codec::H264, "Try a lower bitrate"),
        ] {
            let found = found(&over(medium, 1000, codec), 240);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0].starts_with("240 frames dropped in the last minute. "),
                "{found:?}"
            );
            assert!(found[0].contains(cause), "{found:?}");
        }
    }

    #[test]
    fn several_problems_are_listed_worst_first() {
        let mut status = over(Medium::Wireless, 866, Codec::Jpeg);
        if let Status::Connected {
            blocked_cable,
            version,
            ..
        } = &mut status
        {
            *blocked_cable = Some("169.254.3.9:7000".parse().unwrap());
            *version = Version::parse("1.0.0");
        }
        let found = found(&status, 0);
        assert_eq!(found.len(), 3, "{found:?}");
        for (problem, start) in found.iter().zip([
            "The direct cable to 'Studio' is blocked.",
            "JPEG can stutter on Wi-Fi.",
            "Update Teleport RS on 'Studio'. It has 1.0.0",
        ]) {
            assert!(problem.starts_with(start), "{problem}");
        }
    }

    #[test]
    fn a_missing_track_and_sender_buffering_are_problems_and_not_connected_is_none() {
        let wired = over(Medium::Wired, 1000, Codec::Jpeg);
        let missing = Some((AudioWanted::Only(1), 1));
        assert_eq!(
            problems(&wired, missing, None, Some(106)),
            [
                "Audio track 2 is not sent. Tick it under Separate audio tracks on 'Studio'.",
                "Sender OBS added ~106 ms of audio buffering. Restart OBS on the sender to lower delay.",
            ]
        );
        assert!(problems(&Status::Searching, missing, None, Some(106)).is_empty());
    }
}

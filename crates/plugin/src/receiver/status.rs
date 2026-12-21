//! Connection status and path changes shown in the source properties.

use engine::netinfo::{Link, Medium};
use engine::pacer::Playback;
use engine::proto::Codec;
use engine::{AudioWanted, Stats, Status};
use obs::InfoTable;

/// Playback timing snapshot shown in the receiver summary.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TimingReadout {
    pub delay_ms: Option<u64>,
    pub base_delay_ms: Option<u64>,
    pub audio_delay_ms: Option<u64>,
    pub sender_audio_buffering_ms: Option<u32>,
}

/// The current connection. `audio` pairs the requested track with the
/// sender's available tracks. It can be absent during a receiver swap.
pub(super) fn describe(
    status: Option<&Status>,
    audio: Option<(AudioWanted, u8)>,
    stats: Option<&Stats>,
    timing: TimingReadout,
) -> InfoTable {
    let mut table = InfoTable::default();
    match status {
        None => table.row("Status", &["Select a stream and click OK to connect."]),
        Some(Status::Searching) => table.row("Status", &["Looking for the sender…"]),
        Some(Status::Connecting(addr)) => table.row("Connecting", &[&addr.to_string()]),
        Some(
            status @ Status::Connected {
                addr,
                link,
                sender,
                version,
                codec,
                encrypted,
                sends_video,
                failed_over,
                moved_from,
                ..
            },
        ) => {
            // First, so it is the one thing to read.
            let buffering = timing
                .sender_audio_buffering_ms
                .or_else(|| stats.and_then(|s| s.sender_audio_buffering_ms));
            let problems = engine::check::problems(status, audio, stats, buffering);
            if problems.is_empty() && stats.is_some() {
                table.row("Check", &["Good. No problems found."]);
            }
            for (i, problem) in problems.iter().enumerate() {
                table.row(if i == 0 { "Check" } else { "" }, &[problem]);
            }
            let version = version.map(|v| format!("v{v}"));
            table.row(
                "Receiving",
                &[
                    sender,
                    &addr.to_string(),
                    version.as_deref().unwrap_or_default(),
                ],
            );
            let security = if *encrypted {
                "Encrypted"
            } else {
                "Unencrypted"
            };
            table.row("Network", &[&link.to_string(), security]);

            let audio_only = matches!(audio, Some((AudioWanted::Only(_), _)));
            if *sends_video && !audio_only {
                let codec = codec_name(codec);
                if let Some(s) = stats {
                    table.row(
                        "Video",
                        &[
                            codec,
                            &format!("{:.0} fps", s.fps_out),
                            &format!("{:.0} Mbit/s", s.mbit_per_s),
                            &format!("{} dropped", s.dropped_frames),
                        ],
                    );
                } else {
                    table.row("Video", &[codec]);
                }
            }
            if let Some((wanted, available)) = audio {
                match (wanted, wanted.playing(available)) {
                    (_, Some(n)) => {
                        let gaps = match stats {
                            None => String::new(),
                            Some(s) if s.audio_packets == 0 => "No audio".into(),
                            Some(s) if s.audio_gaps == 1 => "1 packet gap".into(),
                            Some(s) => format!("{} packet gaps", s.audio_gaps),
                        };
                        table.row("Audio", &[&format!("Track {}", n + 1), &gaps]);
                    }
                    (AudioWanted::Only(n), None) => {
                        table.row("Audio", &[&format!("Track {} unavailable", n + 1)])
                    }
                    (AudioWanted::None, None) => table.row("Audio", &["Off"]),
                    (AudioWanted::Track(_), None) => table.row("Audio", &["No audio"]),
                }
            }
            let latency = stats.map(|s| format!("{:.1} ms latency", s.latency_p50_ms));
            let delay = match (timing.delay_ms, timing.base_delay_ms, timing.audio_delay_ms) {
                (Some(0), _, Some(audio_ms)) if audio_ms > 0 => {
                    Some(format!("Immediate video, {audio_ms} ms audio"))
                }
                (Some(0), _, _) => Some("Immediate playback".into()),
                (Some(ms), _, Some(audio_ms)) if audio_ms > ms => {
                    Some(format!("{ms} ms picture, {audio_ms} ms audio"))
                }
                (Some(ms), Some(base), _) if base > 0 && ms > base => {
                    Some(format!("{ms} ms playback delay (synced to sender audio)"))
                }
                (Some(ms), _, _) => Some(format!("{ms} ms playback delay")),
                (None, _, _) => None,
            };
            table.row(
                "Timing",
                &[
                    latency.as_deref().unwrap_or_default(),
                    delay.as_deref().unwrap_or_default(),
                ],
            );

            if let Some(lost) = failed_over {
                table.row("Route", &[&failover_text(*lost, *link)]);
            } else if let Some(from) = moved_from {
                table.row("Route", &[&moved_up_text(*from, *link)]);
            }
        }
        Some(Status::PairingRequired { sender, rejected }) => {
            let hint = if *rejected {
                format!(
                    "'{sender}' rejected the pairing code. Check it against its Teleport RS settings."
                )
            } else {
                format!(
                    "'{sender}' needs a pairing code. Enter the code shown in its Teleport RS settings."
                )
            };
            table.row("Pairing", &[&hint]);
        }
        Some(Status::Disconnected(reason)) => {
            table.row("Disconnected", &[&format!("{reason}. Retrying.")])
        }
    }
    table
}

/// Connection counters reset on reconnect. Source counters span reconnects.
pub(super) fn details(stats: Option<&Stats>, submitted: u64, playback: Playback) -> String {
    let mut table = InfoTable::default();
    if let Some(s) = stats {
        let rtt = s.rtt_ms.map(|ms| format!("{ms:.2} ms RTT"));
        table.row(
            "Latency",
            &[
                &format!("{:.1} ms median", s.latency_p50_ms),
                &format!("{:.1} ms p95", s.latency_p95_ms),
                rtt.as_deref().unwrap_or_default(),
            ],
        );
        let encode = s.encode_ms.map(|ms| format!("{ms:.1} ms sender encode"));
        table.row(
            "Transit",
            &[
                &format!("{:.1} ms", s.transit_ms),
                encode.as_deref().unwrap_or_default(),
            ],
        );
        table.row(
            "Receive",
            &[
                &format!("{:.1} ms", s.receive_ms),
                &format!("{:.1} ms decode", s.decode_ms),
            ],
        );
        table.row(
            "Frame rate",
            &[
                &format!("{:.0} fps in", s.fps_in),
                &format!("{:.0} fps decoded", s.fps_out),
            ],
        );
        table.row(
            "Connection",
            &[
                &format!("{} frames received", s.received_frames),
                &format!("{} decoded", s.decoded_frames),
            ],
        );
    }
    table.row(
        "Source",
        &[
            &format!("{submitted} frames sent to OBS"),
            &format!("{} paced", playback.queued),
        ],
    );
    table.row(
        "Pacer",
        &[
            &format!("{} waiting", playback.depth),
            &format!("{} dropped", playback.dropped),
        ],
    );
    table.finish()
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
        Codec::Jpeg
        | Codec::JpegStrips
        | Codec::JpegTiles
        | Codec::Subscribe
        | Codec::Reports
        | Codec::NoVideo
        | Codec::AudioTiming
        | Codec::AudioSilence => "JPEG",
        Codec::H264 => "H.264",
        Codec::Hevc => "HEVC",
        Codec::Unknown(_) => "unknown codec",
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use engine::Version;

    use super::*;

    fn connected(link: Link, blocked_cable: Option<SocketAddr>) -> Status {
        Status::Connected {
            addr: "[fe80::1%7]:7000".parse().unwrap(),
            link,
            blocked_cable,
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

    #[test]
    fn the_status_names_the_link_it_receives_over() {
        let wired = Link {
            medium: Medium::Wired,
            mbps: Some(2500),
        };
        let text = describe(
            Some(&connected(wired, None)),
            None,
            None,
            TimingReadout::default(),
        )
        .finish();
        for part in [
            "Studio",
            "[fe80::1%7]:7000",
            "JPEG",
            "wired 2.5 Gbit/s",
            "Encrypted",
        ] {
            assert!(text.contains(part), "{text}");
        }
        let audio = describe(
            Some(&connected(Link::UNKNOWN, None)),
            Some((AudioWanted::Only(0), 1)),
            None,
            TimingReadout {
                delay_ms: Some(40),
                ..TimingReadout::default()
            },
        )
        .finish();
        assert!(audio.contains("Track 1") && audio.contains("40 ms playback delay"));
        assert!(!audio.contains("JPEG") && !audio.contains("fps"));
    }

    #[test]
    fn video_shows_the_actual_mix_and_keeps_diagnostics_in_advanced() {
        let stats = Stats {
            latency_p50_ms: 20.9,
            latency_p95_ms: 22.2,
            transit_ms: 20.7,
            receive_ms: 0.1,
            decode_ms: 0.1,
            encode_ms: Some(0.7),
            sender_queue_ms: None,
            rtt_ms: Some(0.03),
            fps_in: 60.0,
            fps_out: 60.0,
            received_frames: 708,
            decoded_frames: 708,
            mbit_per_s: 68.0,
            dropped_frames: 0,
            dropped_last_minute: 0,
            decoded_last_minute: 708,
            audio_packets: 500,
            audio_gaps: 0,
            sender_audio_buffering_ms: None,
        };
        let status = connected(Link::UNKNOWN, None);
        let text = describe(
            Some(&status),
            Some((AudioWanted::Track(4), 1)),
            Some(&stats),
            TimingReadout {
                delay_ms: Some(40),
                base_delay_ms: Some(40),
                ..TimingReadout::default()
            },
        )
        .finish();
        for part in [
            "Track 1",
            "60 fps",
            "68 Mbit/s",
            "20.9 ms latency",
            "40 ms playback delay",
            "0 packet gaps",
        ] {
            assert!(text.contains(part), "{text}");
        }
        let advanced = details(
            Some(&stats),
            647,
            Playback {
                queued: 648,
                depth: 1,
                dropped: 0,
            },
        );
        for part in [
            "22.2 ms p95",
            "0.03 ms RTT",
            "708 frames received",
            "647 frames sent to OBS",
            "648 paced",
            "1 waiting",
        ] {
            assert!(!text.contains(part));
            assert!(advanced.contains(part), "{advanced}");
        }
    }

    #[test]
    fn the_first_row_is_the_problem_or_good_and_the_peers_version_is_shown() {
        let mut status = connected(Link::UNKNOWN, Some("169.254.3.9:7000".parse().unwrap()));
        if let Status::Connected { version, .. } = &mut status {
            *version = Version::parse("1.0.0");
        }
        let text = describe(Some(&status), None, None, TimingReadout::default()).finish();
        assert!(text.contains("v1.0.0") && !text.contains("Good."), "{text}");
        assert_eq!(text.matches("The direct cable").count(), 1);
        assert!(text.find("The direct cable") < text.find("Receiving"));
        // Nothing is known yet: say nothing.
        let status = connected(Link::UNKNOWN, None);
        let text = describe(Some(&status), None, None, TimingReadout::default()).finish();
        assert!(!text.contains("Check"), "{text}");
    }

    #[test]
    fn missing_tracks_and_senders_with_markup_are_readable() {
        let mut status = connected(Link::UNKNOWN, None);
        if let Status::Connected { sender, .. } = &mut status {
            *sender = "A & <B>".into();
        }
        let text = describe(
            Some(&status),
            Some((AudioWanted::Only(1), 1)),
            None,
            TimingReadout::default(),
        )
        .finish();
        assert!(text.contains("A &amp; &lt;B&gt;"));
        assert!(text.contains("Track 2 unavailable"));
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
        let text = describe(Some(&status), None, None, TimingReadout::default()).finish();
        assert!(text.contains("Lost the wired path; now on Wi-Fi 866 Mbit/s."));
        assert_eq!(
            failover_text(Link::UNKNOWN, Link::UNKNOWN),
            "Lost the path it was on; now on another."
        );
        let mut status = connected(wired, None);
        if let Status::Connected { moved_from, .. } = &mut status {
            *moved_from = Some(wifi);
        }
        let text = describe(Some(&status), None, None, TimingReadout::default()).finish();
        assert!(text.contains("Moved from Wi-Fi to wired 1 Gbit/s."));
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
            None,
            TimingReadout::default(),
        )
        .finish();
        assert!(
            text.contains(
                "The direct cable to 'Studio' is blocked. On that PC, set the network to Private, or allow OBS Studio through the firewall on public networks."
            ),
            "{text}"
        );
    }

    #[test]
    fn sender_audio_buffering_and_av_resync_are_shown_in_status() {
        let status = connected(Link::UNKNOWN, None);
        let synced = describe(
            Some(&status),
            Some((AudioWanted::Track(0), 1)),
            None,
            TimingReadout {
                delay_ms: Some(135),
                base_delay_ms: Some(40),
                audio_delay_ms: None,
                sender_audio_buffering_ms: Some(106),
            },
        )
        .finish();
        assert!(
            synced.contains("135 ms playback delay (synced to sender audio)"),
            "{synced}"
        );
        assert!(
            synced.contains("Sender OBS added ~106 ms of audio buffering"),
            "{synced}"
        );

        let capped = describe(
            Some(&status),
            Some((AudioWanted::Track(0), 1)),
            None,
            TimingReadout {
                delay_ms: Some(250),
                base_delay_ms: Some(40),
                audio_delay_ms: Some(380),
                sender_audio_buffering_ms: Some(350),
            },
        )
        .finish();
        assert!(capped.contains("250 ms picture, 380 ms audio"), "{capped}");
    }
}

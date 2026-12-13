//! Bursts of related faults, without waiting for recovery between actions.
//! The live clock keeps the encoder, audio capture and network active.
use crate::chaos::Rng;
use crate::live::{Live, Picture};
use engine::media::PixelFormat;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub const NAMES: &[&str] = &[
    "game-switch",
    "bad-wifi",
    "overloaded-streamer",
    "overloaded-gaming-pc",
    "double-reconnect",
    "failover-under-load",
    "scene-switch-storm",
    "device-recovery",
    "track-desync",
    "codec-switch",
    "shutdown-storm",
    "overnight-stream",
    "display-change",
    "path-flapping",
    "asymmetric",
    "idle-to-motion",
    "multi-receiver",
    "audio-buffer-staircase",
    "router-restart",
    "sleep-wake",
    "alt-tab",
    "recording-pressure",
];

fn tick(live: &mut Live, ms: u64) {
    live.tick(Instant::now() + Duration::from_millis(ms))
}

pub fn burst(live: &mut Live, name: &str, rng: &mut Rng) -> Result<String, String> {
    let link = live.faults.clone().expect("chaos link");
    let own = live.picture;
    let ms = Duration::from_millis;
    let name = if matches!(name, "overlap" | "overnight-stream") {
        let options: Vec<_> = NAMES
            .iter()
            .copied()
            .filter(|n| {
                !matches!(
                    *n,
                    "overnight-stream"
                        | "codec-switch"
                        | "idle-to-motion"
                        | "sleep-wake"
                        | "device-recovery"
                        | "audio-buffer-staircase"
                ) && (live.paths().len() > 1
                    || !matches!(*n, "failover-under-load" | "path-flapping"))
            })
            .collect();
        rng.pick(&options)
    } else {
        name
    };
    match name {
        "game-switch" | "overloaded-gaming-pc" => {
            live.audio_delay = ms(85);
            tick(live, 300);
            live.pause_video = true;
            link.stall(ms(180));
            tick(live, 120);
            live.audio_delay = ms(149);
            tick(live, 250);
            live.pause_video = false;
            live.video_offset_ns = -2_000_000_000;
            tick(live, 500);
            if name == "overloaded-gaming-pc" {
                // Block the capture loop itself: overdue video is skipped,
                // overdue audio arrives in one burst when the CPU returns.
                for d in [50, 120, 500, 1000] {
                    std::thread::sleep(ms(d));
                    tick(live, 250)
                }
            }
        }
        "audio-buffer-staircase" => {
            for (delay, seconds) in [
                (0, 5),
                (21, 3),
                (64, 4),
                (149, 5),
                (213, 5),
                (213, 8),
                (0, 2),
                (85, 8),
                (42, 5),
                (0, 15),
            ] {
                live.audio_delay = ms(delay);
                if seconds == 8 && delay == 213 {
                    for _ in 0..8 {
                        link.stall(ms(100));
                        tick(live, 1000)
                    }
                } else {
                    tick(live, seconds * 1000)
                }
            }
        }
        "bad-wifi" | "asymmetric" => {
            for path in live.paths() {
                path.set_upstream_silent(true)
            }
            if name == "asymmetric" {
                tick(live, 1600)
            } else {
                for i in 0..32 {
                    link.set_rate_share(if i % 8 < 3 { 0.11 } else { 1.0 });
                    link.stall(ms(rng.pick(&[5, 10, 20, 30, 50, 100])));
                    tick(live, 125);
                    if i == 12 {
                        live.revive_paths()
                    }
                }
            }
        }
        "overloaded-streamer" | "recording-pressure" => {
            let _load = crate::Load::start(if name == "recording-pressure" { 2 } else { 0 });
            for delay in [50, 100, 250, 0, 500, 20] {
                live.sink.slow_ms.store(delay, Ordering::Relaxed);
                live.jitter_ns = 2_000_000;
                tick(live, 520)
            }
        }
        "double-reconnect" | "shutdown-storm" => {
            for _ in 0..if name == "shutdown-storm" { 8 } else { 2 } {
                link.cut();
                tick(live, 50);
                live.restart_sender()?;
                live.restart_receiver()?;
                tick(live, 120)
            }
        }
        "failover-under-load" | "path-flapping" => {
            if live.paths().len() < 2 {
                return Err("profile requires a discovered standby path".into());
            }
            for _ in 0..if name == "path-flapping" { 3 } else { 1 } {
                link.set_rate_share(0.65);
                live.audio_delay = ms(85);
                let port = live.silence_path_in_use().ok_or("no path to interrupt")?;
                live.sink.watch(live.now_ns());
                tick(live, 1700);
                if live.sink.watched().is_none()
                    || live.path_in_use().is_none_or(|p| p.port() == port)
                {
                    return Err("standby did not deliver fresh media during the outage".into());
                }
                live.revive_paths();
                tick(live, 500);
            }
        }
        "sleep-wake" => {
            live.stop_sender();
            live.pause_video = true;
            tick(live, 4600);
            if live.sink.cleared_in_window() != 0 {
                return Err("picture cleared before the five-second hold expired".into());
            }
            tick(live, 1900);
            if live.sink.cleared_in_window() != 1 {
                return Err("expected one clear before the sender returned".into());
            }
            live.restart_sender()?;
        }
        "router-restart" => {
            for path in live.paths() {
                path.set_silent(true)
            }
            tick(live, 1400);
            live.restart_sender()?;
            tick(live, 200);
        }
        "scene-switch-storm" | "alt-tab" | "display-change" => {
            for (i, fps) in [30., 59.94, 60., 144., 30., 60.].into_iter().enumerate() {
                live.set_video_fps(fps);
                live.pause_video = true;
                tick(live, 60);
                live.pause_video = false;
                live.full_range = i % 2 == 0;
                live.set_picture(if i % 2 == 1 {
                    own
                } else {
                    Picture {
                        width: 1280,
                        height: 720,
                        format: if live.scenario.encoder.is_some() {
                            PixelFormat::Nv12
                        } else if i == 2 {
                            PixelFormat::Bgra
                        } else {
                            PixelFormat::I420
                        },
                    }
                })?;
                if name == "scene-switch-storm" {
                    live.restart_receiver()?
                }
                if name == "alt-tab" {
                    live.video_offset_ns = if i % 2 == 0 { -1_000_000_000 } else { 0 }
                }
                tick(live, 350)
            }
        }
        "device-recovery" => {
            for gap in [50, 500, 5000, 30000] {
                live.mute_audio = true;
                tick(live, gap);
                live.mute_audio = false;
                live.audio_offset_ns = -1_000_000_000;
                tick(live, 350);
                live.audio_offset_ns = 500_000_000;
                live.pause_video = true;
                tick(live, 500);
                live.pause_video = false;
                live.audio_offset_ns = 0;
                tick(live, 500)
            }
        }
        "track-desync" | "multi-receiver" => {
            crate::fanout::exercise(live, name == "multi-receiver")?
        }
        "codec-switch" => {
            let original = live.scenario.encoder;
            for codec in ["h264", "hevc", "jpeg"] {
                live.scenario.encoder = if codec == "jpeg" {
                    None
                } else {
                    Some(
                        crate::scenario::all()
                            .into_iter()
                            .filter_map(|s| s.encoder)
                            .find(|e| e.name.starts_with(codec))
                            .ok_or_else(|| format!("no {codec} encoder on this host"))?,
                    )
                };
                link.cut();
                live.restart_sender()?;
                tick(live, 2500);
                live.sink.watch(live.now_ns());
                tick(live, 1000);
                if live.sink.watched().is_none() {
                    return Err(format!("no fresh media after switching to {codec}"));
                }
            }
            live.scenario.encoder = original;
            live.restart_sender()?;
        }
        _ => return Err(format!("unknown profile {name}")),
    }
    live.pause_video = false;
    live.mute_audio = false;
    live.sink.slow_ms.store(0, Ordering::Relaxed);
    live.full_range = false;
    live.audio_delay = Duration::ZERO;
    live.video_offset_ns = 0;
    live.audio_offset_ns = 0;
    live.jitter_ns = 0;
    live.set_picture(own)?;
    live.set_video_fps(live.scenario.fps.into());
    live.revive_paths();
    link.set_rate_share(1.);
    Ok(name.into())
}

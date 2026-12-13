//! Keep five independent audio subscriptions alongside the picture, with a
//! sixth peer that cannot keep up. No signal may cross into another bus.
use crate::live::Live;
use engine::media::FrameRef;
use engine::proto::{ColorInfo, Transfer};
use engine::{AudioFrame, AudioWanted, FrameSink, Receiver, ReceiverConfig, Status, Target};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn marker(track: u8, n: u64) -> f32 {
    (u64::from(track) * 65536 + n % 65536) as f32 / 524288.
}
#[derive(Default)]
struct Counts {
    audio: usize,
    video: usize,
    invalid: usize,
    last: Option<u64>,
    missing: u64,
}
struct Monitor {
    track: u8,
    counts: Mutex<Counts>,
}
impl FrameSink for Monitor {
    fn video(&self, _: &FrameRef<'_>, _: u64, _: &ColorInfo, _: Transfer) {
        self.counts.lock().unwrap().video += 1;
    }
    fn audio(&self, a: &AudioFrame<'_>) {
        let mut c = self.counts.lock().unwrap();
        c.audio += 1;
        if a.sample_rate != 48000 || a.channels != 2 || a.frames != 1024 || a.data.len() != 8192 {
            c.invalid += 1;
            return;
        }
        let id = (f32::from_le_bytes(a.data[..4].try_into().unwrap()) * 524288.) as u64 % 65536;
        let value = marker(self.track, id);
        if a.data
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .any(|(i, x)| *x != if i < 1024 { value } else { -value }.to_le_bytes())
        {
            c.invalid += 1;
        }
        if let Some(last) = c.last.replace(id) {
            c.missing += (id + 65536 - last - 1) % 65536;
        }
    }
    fn clear(&self) {}
    fn status(&self, _: &Status) {}
}
fn attach(live: &Live, port: u16, monitor: &Arc<Monitor>) -> Result<Receiver, String> {
    let track = monitor.track;
    let id = format!("observer-{track}");
    Receiver::start(
        ReceiverConfig {
            id: id.clone(),
            name: id,
            target: Target::Manual(format!("127.0.0.1:{port}")),
            bind: None,
            pairing: None,
            video: track == 0,
            audio: if track == 0 {
                AudioWanted::None
            } else {
                AudioWanted::Only(track)
            },
            hold: Duration::ZERO,
        },
        monitor.clone(),
        live.discovery.clone(),
    )
    .map_err(|e| e.to_string())
}
pub fn exercise(live: &mut Live, slow: bool) -> Result<(), String> {
    live.fanout = true;
    live.restart_sender()?;
    let port = live.sender_port();
    let monitors: Vec<_> = (0..6)
        .map(|track| {
            Arc::new(Monitor {
                track,
                counts: Mutex::default(),
            })
        })
        .collect();
    let mut tracks = monitors[1..]
        .iter()
        .map(|m| attach(live, port, m))
        .collect::<Result<Vec<_>, _>>()?;
    let link =
        crate::link::Link::start(([127, 0, 0, 1], port).into(), 100.).map_err(|e| e.to_string())?;
    let mut peer = if slow {
        Some(attach(live, link.port(), &monitors[0])?)
    } else {
        None
    };
    let tick = |live: &mut Live, ms| live.tick(Instant::now() + Duration::from_millis(ms));
    tick(live, 1500);
    for _ in 0..3 {
        if slow {
            live.sink.watch_with_age(live.now_ns(), 150_000_000);
            link.set_silent(true);
            tick(live, 350);
            link.set_silent(false);
            if live.sink.watched().is_none() {
                return Err("healthy peer stalled behind a slow receiver".into());
            }
            drop(peer.take());
            peer = Some(attach(live, link.port(), &monitors[0])?);
        } else {
            drop(tracks.pop());
            tick(live, 350);
            monitors[5].counts.lock().unwrap().last = None;
            tracks.push(attach(live, port, &monitors[5])?);
            live.restart_receiver()?;
        }
        tick(live, 700);
    }
    if slow {
        let c = monitors[0].counts.lock().unwrap();
        if c.video == 0 || c.audio != 0 {
            return Err(format!(
                "video-only peer: {} frames, {} audio packets",
                c.video, c.audio
            ));
        }
    }
    for m in &monitors[1..] {
        let c = m.counts.lock().unwrap();
        if c.audio < if m.track == 5 { 100 } else { 185 }
            || c.invalid + c.video != 0
            || c.missing != 0
        {
            return Err(format!(
                "track {}: {} received, {} damaged, {} missing or repeated, {} video",
                m.track, c.audio, c.invalid, c.missing, c.video
            ));
        }
    }
    drop(peer);
    drop(tracks);
    drop(link);
    live.fanout = false;
    tick(live, 500);
    if live.sender_receivers() != 1 {
        return Err(format!(
            "{} peers left after teardown",
            live.sender_receivers()
        ));
    }
    Ok(())
}

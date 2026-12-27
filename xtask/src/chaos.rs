//! Opt-in tests in the isolated smoke child, using private OBS sources.
use super::{Api, func};
use engine::{Sender, SenderConfig, proto::Codec};
use libloading::Library;
use std::ffi::{CStr, CString, c_void};
use std::thread::sleep;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Options {
    cycles: usize,
    duration: Duration,
    pub camera: bool,
    pub multitrack: bool,
    /// Only the Any Source filter's picture check.
    pub any_source: bool,
}
impl Options {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut o = Self::default();
        for (i, key) in args.iter().enumerate() {
            let value = || {
                args.get(i + 1)
                    .ok_or_else(|| format!("{key} needs a value"))
            };
            match key.as_str() {
                "--lifecycle" => {
                    o.cycles = value()?
                        .parse()
                        .ok()
                        .filter(|n| (1..=100_000).contains(n))
                        .ok_or("expected 1..100000 cycles")?
                }
                "--camera-chaos" => o.camera = true,
                "--multitrack" => o.multitrack = true,
                "--any-source" => o.any_source = true,
                "--chaos" => {
                    let s = value()?;
                    let (n, factor) = if let Some(n) = s.strip_suffix('m') {
                        (n, 60)
                    } else if let Some(n) = s.strip_suffix('h') {
                        (n, 3600)
                    } else {
                        (s.trim_end_matches('s'), 1)
                    };
                    let seconds = n
                        .parse::<u64>()
                        .ok()
                        .and_then(|n| n.checked_mul(factor))
                        .filter(|n| (1..=86400).contains(n))
                        .ok_or("expected 1s to 24h")?;
                    o.duration = Duration::from_secs(seconds);
                    o.camera = cfg!(target_os = "macos");
                    o.multitrack = o.camera;
                }
                _ => {}
            }
        }
        if o.enabled() && args.iter().any(|a| a == "--drift") {
            return Err("run --drift separately".into());
        }
        if (o.camera || o.multitrack || o.any_source) && !cfg!(target_os = "macos") {
            return Err("camera and mixer smoke require macOS graphics".into());
        }
        Ok(o)
    }
    pub fn enabled(&self) -> bool {
        self.cycles > 0
            || !self.duration.is_zero()
            || self.camera
            || self.multitrack
            || self.any_source
    }
    pub fn timeout(&self) -> Duration {
        self.duration + Duration::from_secs(120 + self.cycles as u64 * 2)
    }
}

struct Source<'a> {
    api: &'a Api,
    raw: *mut c_void,
}
impl Drop for Source<'_> {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns one source reference.
        unsafe { (self.api.source_release)(self.raw) }
    }
}
impl<'a> Source<'a> {
    fn new(api: &'a Api, id: &CStr, address: &CStr, track: i64) -> Result<Self, String> {
        // SAFETY: smoke keeps libobs loaded, and settings are copied on create.
        let raw = unsafe {
            let data = (api.data_create)();
            (api.data_set_string)(data, c"manual-address".as_ptr(), address.as_ptr());
            (api.data_set_int)(data, c"audio-track".as_ptr(), track);
            let name = CString::new(format!("chaos-{track}")).unwrap();
            let raw = (api.create_private)(id.as_ptr(), name.as_ptr(), data);
            (api.data_release)(data);
            raw
        };
        if raw.is_null() {
            return Err(format!("could not create {id:?}"));
        }
        Ok(Self { api, raw })
    }
    fn edit(&self, write: impl FnOnce(*mut c_void)) {
        // SAFETY: this reference keeps the source alive for the update.
        unsafe {
            let data = (self.api.data_create)();
            write(data);
            (self.api.source_update)(self.raw, data);
            (self.api.data_release)(data);
        }
    }
}

fn sender() -> Result<Sender, String> {
    Sender::listen(
        SenderConfig {
            id: "chaos-smoke".into(),
            name: "chaos smoke".into(),
            port: 0,
            bind: Some("127.0.0.1".parse().unwrap()),
            pairing: None,
            codec: Codec::Jpeg,
            quality: 90,
            adaptive_quality: false,
            has_video: true,
            audio_tracks: 0x3f,
            tile_tolerance: Default::default(),
        },
        |_| {},
    )
    .map_err(|e| e.to_string())
}

fn push(sender: &Sender, index: usize) {
    use engine::media::{FrameRef, PixelFormat, Plane};
    let now = engine::clock::now();
    let y = [(30 + (index % 36) * 5) as u8; 320 * 180];
    let uv = [128; 320 * 90];
    let frame = FrameRef::new(
        PixelFormat::Nv12,
        320,
        180,
        &[
            Plane {
                data: &y,
                linesize: 320,
            },
            Plane {
                data: &uv,
                linesize: 320,
            },
        ],
    )
    .unwrap();
    sender.push_video(
        &frame,
        now,
        &engine::proto::ColorInfo {
            matrix: [
                1.1644, 0., 1.7927, -0.9729, 1.1644, -0.2132, -0.5329, 0.3015, 1.1644, 2.1124, 0.,
                -1.1334, 0., 0., 0., 1.,
            ],
            range_min: [0.0627; 3],
            range_max: [0.9216, 0.9412, 0.9412],
            full_range: false,
        },
    );
}

fn resources() -> Option<(usize, usize)> {
    #[cfg(target_os = "macos")]
    {
        let fds = std::fs::read_dir("/dev/fd").ok()?.count();
        let ps = std::process::Command::new("ps")
            .args(["-M", "-p", &std::process::id().to_string()])
            .output()
            .ok()?;
        ps.status.success().then(|| {
            (
                fds,
                ps.stdout
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    .saturating_sub(1),
            )
        })
    }
    #[cfg(target_os = "linux")]
    {
        Some((
            std::fs::read_dir("/proc/self/fd").ok()?.count(),
            std::fs::read_dir("/proc/self/task").ok()?.count(),
        ))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

pub(super) unsafe fn exercise(api: &Api, lib: &Library, o: Options) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    #[cfg(target_os = "macos")]
    if o.multitrack {
        // SAFETY: the smoke child has started OBS video and audio.
        lines.push(unsafe { multitrack(api, lib) }?);
    }
    if o.cycles == 0 && o.duration.is_zero() {
        return Ok(lines);
    }
    // SAFETY: signatures from obs.h, and libobs remains loaded throughout.
    let drain: unsafe extern "C" fn() -> bool =
        unsafe { func(lib, b"obs_wait_for_destroy_queue")? };
    let sender = sender()?;
    let addr = CString::new(format!("127.0.0.1:{}", sender.port())).unwrap();
    let mut i = 0;
    let start = Instant::now();
    let mut baseline = None;
    let mut worst = Duration::ZERO;
    let mut active = 0;
    while i < o.cycles || start.elapsed() < o.duration {
        let id = if i % 2 == 0 {
            c"obs-teleport-rs-audio-source"
        } else {
            c"obs-teleport-rs-source"
        };
        let source = Source::new(api, id, &addr, 1)?;
        // SAFETY: private sources and properties are owned until released.
        let props = unsafe { (api.source_properties)(source.raw) };
        if props.is_null() {
            return Err("chaos receiver has no properties".into());
        }
        for edit in 0..6 {
            source.edit(|data| unsafe {
                (api.data_set_bool)(data, c"unbuffered".as_ptr(), edit % 2 == 0);
                (api.data_set_bool)(data, c"monitor-only".as_ptr(), edit % 2 == 0);
                (api.data_set_int)(data, c"audio-track".as_ptr(), 1 + edit);
                (api.data_set_string)(
                    data,
                    c"pairing-code".as_ptr(),
                    if edit == 1 {
                        c"invalid".as_ptr()
                    } else {
                        c"".as_ptr()
                    },
                );
            });
        }
        if i % 10 == 0 || i == 1 {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !sender.receivers().iter().any(|r| r.tracks & (1 << 5) != 0) {
                if Instant::now() > deadline {
                    unsafe { (api.properties_destroy)(props) };
                    return Err(format!("cycle {i}: last track selection never connected"));
                }
                sleep(Duration::from_millis(5))
            }
            active += 1;
        }
        push(&sender, i);
        sender.push_audio(
            5,
            &[&[0.2; 1024], &[-0.2; 1024]],
            1024,
            48000,
            engine::clock::now(),
        );
        if i < 3 {
            let filter = Source::new(api, c"obs-teleport-rs-audio-filter", c"", 1)?;
            unsafe { (api.filter_add)(source.raw, filter.raw) };
            filter.edit(|data| unsafe {
                (api.data_set_string)(data, c"identifier".as_ptr(), c"rename pending".as_ptr())
            });
            sleep(Duration::from_millis(499 + i as u64));
            unsafe {
                (api.set_enabled)(filter.raw, false);
                (api.filter_remove)(source.raw, filter.raw)
            }
        }
        let release = Instant::now();
        drop(source);
        // Keep properties alive across the last external source release.
        unsafe {
            (api.properties_destroy)(props);
            drain();
        }
        while sender.receiver_count() != 0 && release.elapsed() < Duration::from_secs(3) {
            sleep(Duration::from_millis(5))
        }
        worst = worst.max(release.elapsed());
        if sender.receiver_count() != 0 || worst > Duration::from_secs(3) {
            return Err(format!("cycle {i}: receiver still active after teardown"));
        }
        i += 1;
        if i == 3 {
            baseline = resources()
        }
    }
    sleep(Duration::from_millis(250));
    let after = resources();
    if let Some(((fd, threads), (end, workers))) = baseline.zip(after)
        && (end > fd + 4 || workers > threads + 4)
    {
        return Err(format!(
            "resources grew across {i} cycles: {baseline:?} -> {after:?}"
        ));
    }
    lines.push(format!("  {i} source lifecycles, {active} settled edits, worst teardown {worst:?}, (FDs, threads) {baseline:?} -> {after:?}"));
    Ok(lines)
}

#[cfg(target_os = "macos")]
unsafe fn multitrack(api: &Api, lib: &Library) -> Result<String, String> {
    use obs_sys::audio_data;
    use std::sync::Mutex;
    type Callback = unsafe extern "C" fn(*mut c_void, usize, *mut audio_data);
    type Add = unsafe extern "C" fn(usize, *const c_void, Callback, *mut c_void);
    type Remove = unsafe extern "C" fn(usize, Callback, *mut c_void);
    type Output = unsafe extern "C" fn(u32, *mut c_void);
    // SAFETY: ABI from libobs/obs.h. The callbacks are removed before the
    // recorded state goes out of scope.
    let (add, remove, output): (Add, Remove, Output) = unsafe {
        (
            func(lib, b"obs_add_raw_audio_callback")?,
            func(lib, b"obs_remove_raw_audio_callback")?,
            func(lib, b"obs_set_output_source")?,
        )
    };
    #[derive(Default)]
    struct Bus {
        samples: usize,
        wrong: usize,
        quiet: usize,
        longest: usize,
        changes: usize,
        last: f32,
        at: Vec<(u64, u32)>,
    }
    type Buses = Mutex<[Bus; 4]>;
    unsafe extern "C" fn heard(param: *mut c_void, index: usize, a: *mut audio_data) {
        // SAFETY: the four registered taps receive 48 kHz stereo float planes.
        let (a, taps) = unsafe { (&*a, &*param.cast::<Buses>()) };
        if a.data[0].is_null() || a.data[1].is_null() {
            return;
        }
        let mut buses = taps.lock().unwrap();
        let b = &mut buses[index];
        let base = (index + 1) as f32 * 0.15;
        for i in 0..a.frames as usize {
            let (left, right) = unsafe {
                (
                    *a.data[0].cast::<f32>().add(i),
                    *a.data[1].cast::<f32>().add(i),
                )
            };
            if left.abs() < 0.0001 && right.abs() < 0.0001 {
                b.quiet += 1;
                b.longest = b.longest.max(b.quiet);
                continue;
            }
            b.quiet = 0;
            if !(base - 0.001..=base + 0.065).contains(&left) || (left + right).abs() > 0.0001 {
                b.wrong += 1
            }
            if (left - b.last).abs() > 0.001 {
                b.changes += 1;
                b.last = left;
                b.at.push((
                    a.timestamp + i as u64 * 1_000_000_000 / 48000,
                    ((left - base) * 1000.).round() as u32,
                ));
            }
            b.samples += 1;
        }
    }
    let sender = sender()?;
    let addr = CString::new(format!("127.0.0.1:{}", sender.port())).unwrap();
    let picture = Source::new(api, c"obs-teleport-rs-source", &addr, 0)?;
    let mut tracks = (1..=4)
        .map(|t| Source::new(api, c"obs-teleport-rs-audio-source", &addr, t))
        .collect::<Result<Vec<_>, _>>()?;
    let taps = Buses::default();
    let param = std::ptr::from_ref(&taps).cast_mut().cast::<c_void>();
    let logs = super::obslog::len();
    unsafe {
        output(0, picture.raw);
        for (i, s) in tracks.iter().enumerate() {
            (api.set_mixers)(s.raw, 1 << i);
            output(i as u32 + 1, s.raw);
            add(i, std::ptr::null(), heard, param);
        }
    }
    let result = (|| -> Result<(), String> {
        let start = Instant::now();
        let epoch = engine::clock::now();
        let mut next = [0; 4];
        let mut before_hold = 0;
        const STABLE: u64 = 20 * 60;
        for n in 0..STABLE + 600 {
            sleep(
                (start + Duration::from_nanos(n * 1_000_000_000 / 60))
                    .saturating_duration_since(Instant::now()),
            );
            if n == 150 || n == 390 {
                picture.edit(|data| unsafe {
                    (api.data_set_bool)(data, c"unbuffered".as_ptr(), n == 150)
                });
            }
            if n == 210 {
                let replacement = Source::new(api, c"obs-teleport-rs-audio-source", &addr, 4)?;
                unsafe {
                    (api.set_mixers)(replacement.raw, 8);
                    output(4, replacement.raw)
                }
                tracks[3] = replacement;
            }
            if n == 540 {
                before_hold = super::obslog::len();
            }
            if n == STABLE {
                // The video-only source must have followed the sender's
                // sustained buffering through its separate audio tracks.
                // It should have released the extra delay once it cleared.
                let delays: Vec<u64> = super::obslog::since(before_hold)
                    .iter()
                    .filter_map(|(_, line)| {
                        line.split_once("'chaos-0' plays ")?
                            .1
                            .split_once(" ms")?
                            .0
                            .parse()
                            .ok()
                    })
                    .collect();
                if !delays.iter().any(|&ms| ms >= 100) || delays.last().is_none_or(|&ms| ms >= 100)
                {
                    return Err(format!(
                        "picture did not follow and release the audio hold: {delays:?}"
                    ));
                }
                *taps.lock().unwrap() = Default::default()
            }
            push(&sender, n as usize);
            // Hold one bus back first. Then hold all four back by 100 ms
            // so the sender reports extra OBS buffering with video live.
            for (t, next) in next.iter_mut().enumerate() {
                let held = (t == 0 && (180..360).contains(&n)) || (540..780).contains(&n);
                let due = if held { n - 6 } else { n };
                if t == 0 && (240..360).contains(&n) && n % 20 < 6 {
                    continue;
                }
                while *next <= due {
                    let packet = *next;
                    let v = (t + 1) as f32 * 0.15 + (packet % 32) as f32 * 0.002;
                    sender.push_audio(
                        t as u8,
                        &[&[v; 800], &[-v; 800]],
                        800,
                        48000,
                        epoch + packet * 1_000_000_000 / 60,
                    );
                    *next += 1;
                }
            }
        }
        Ok(())
    })();
    unsafe {
        for i in 0..4 {
            remove(i, heard, param);
            output(i as u32 + 1, std::ptr::null_mut())
        }
        output(0, std::ptr::null_mut());
    }
    result?;
    let buses = taps.into_inner().unwrap();
    let mut skew = 0;
    for (i, b) in buses.iter().enumerate() {
        if b.samples < 470_000 || b.wrong != 0 || b.longest > 0 || b.changes < 590 {
            return Err(format!(
                "bus {}: {} samples, {} wrong, {} silent in a row, {} markers",
                i + 1,
                b.samples,
                b.wrong,
                b.longest,
                b.changes
            ));
        }
        // The first observed packet can start part-way through a mix.
        // Every subsequent marker must advance exactly one packet.
        if b.at.windows(2).any(|w| w[1].1 != (w[0].1 + 2) % 64) {
            return Err(format!("bus {} skipped or repeated a packet", i + 1));
        }
        let mut matched = 0;
        for &(at, value) in b.at.iter().skip(1) {
            if let Some(distance) = buses[0]
                .at
                .iter()
                .skip(1)
                .filter(|(_, v)| *v == value)
                .map(|(ts, _)| ts.abs_diff(at))
                .min()
                && distance < 200_000_000
            {
                matched += 1;
                skew = skew.max(distance)
            }
        }
        if matched + 2 < b.at.len() {
            return Err(format!("bus {} matched only {matched} markers", i + 1));
        }
    }
    if skew > 5_000_000 {
        return Err(format!("tracks diverged by {skew} ns"));
    }
    if super::obslog::since(logs)
        .iter()
        .any(|(_, line)| line.contains("milliseconds of audio buffering"))
    {
        return Err("receiver added OBS-wide buffering".into());
    }
    Ok(format!(
        "  four stereo mixes, ten seconds continuous after edits, stalls and a 100 ms hold, worst skew {skew} ns"
    ))
}

#[cfg(target_os = "macos")]
pub(super) unsafe fn camera(
    lib: &Library,
    source: *mut c_void,
    mut push: impl FnMut(),
) -> Result<String, String> {
    use obs_sys::{obs_source_frame, video_data};
    use std::sync::Mutex;
    type Callback = unsafe extern "C" fn(*mut c_void, *mut video_data);
    type Add = unsafe extern "C" fn(*const c_void, Callback, *mut c_void);
    type Remove = unsafe extern "C" fn(Callback, *mut c_void);
    type Output = unsafe extern "C" fn(u32, *mut c_void);
    type SendFrame = unsafe extern "C" fn(*mut c_void, *const obs_source_frame);
    // SAFETY: signatures from obs.h, and the caller owns the source.
    let (add, remove, output, send): (Add, Remove, Output, SendFrame) = unsafe {
        (
            func(lib, b"obs_add_raw_video_callback")?,
            func(lib, b"obs_remove_raw_video_callback")?,
            func(lib, b"obs_set_output_source")?,
            func(lib, b"obs_source_output_video")?,
        )
    };
    type Count = unsafe extern "C" fn() -> u32;
    // SAFETY: signatures from obs.h.
    let (ticks, lagged): (Count, Count) = unsafe {
        (
            func(lib, b"obs_get_total_frames")?,
            func(lib, b"obs_get_lagged_frames")?,
        )
    };
    type Records = Mutex<Vec<(Instant, u8)>>;
    unsafe extern "C" fn shown(param: *mut c_void, data: *mut video_data) {
        // SAFETY: NV12 output at 320x180, which the camera fills.
        unsafe {
            let d = &*data;
            let y = *d.data[0].add(40 * d.linesize[0] as usize + 40);
            (&*param.cast::<Records>())
                .lock()
                .unwrap()
                .push((Instant::now(), y));
        }
    }
    let records = Records::default();
    let param = std::ptr::from_ref(&records).cast_mut().cast::<c_void>();
    let mut bytes = vec![0u8; 320 * 180 * 4];
    let mut frame = obs_source_frame {
        width: 320,
        height: 180,
        format: obs_sys::VIDEO_FORMAT_BGRA,
        full_range: true,
        ..Default::default()
    };
    frame.linesize[0] = 320 * 4;
    frame.data[0] = bytes.as_mut_ptr();
    unsafe {
        output(0, source);
        add(std::ptr::null(), shown, param)
    }
    // SAFETY: video is running.
    let before = unsafe { (ticks(), lagged()) };
    let start = Instant::now();
    // Keep pushing long enough to cover even the receiver's 10 s path
    // for a lasting delay increase on a jittery machine.
    for i in 0..720 {
        sleep(
            (start + Duration::from_nanos(i * 1_000_000_000 / 60))
                .saturating_duration_since(Instant::now()),
        );
        push();
        if (300..312).contains(&i) {
            continue;
        }
        let level = 40 + (i % 12) as u8 * 16;
        bytes
            .as_chunks_mut::<4>()
            .0
            .fill([level, level, level, 255]);
        let now = engine::clock::now();
        frame.timestamp = match i {
            75 => now.saturating_sub(16_000_000),
            105 => now.saturating_sub(100_000_000),
            135 => now.saturating_sub(2_000_000_000),
            165 => now + 100_000_000,
            195 => now + 1_000_000_000,
            225 => now + 10_000_000_000,
            240..=246 => frame.timestamp,
            270 => 1,
            _ => now,
        };
        // SAFETY: OBS copies this packed BGRA frame before returning.
        unsafe { send(source, &frame) }
    }
    unsafe {
        remove(shown, param);
        output(0, std::ptr::null_mut())
    }
    let ended = Instant::now();
    // SAFETY: as above.
    let (ticks, lagged) = unsafe {
        (
            ticks().wrapping_sub(before.0),
            lagged().wrapping_sub(before.1),
        )
    };
    let mut changes = Vec::new();
    let mut previous = 0u8;
    for (at, y) in records.into_inner().unwrap() {
        // Even our darkest camera frame is well above black. An empty
        // Render Delay queue exposes the background for just a few ticks,
        // too briefly for the gap check below to catch.
        if previous != 0 && y < 30 {
            return Err(format!(
                "camera disappeared at {:?} (Y={y})",
                at.duration_since(start)
            ));
        }
        if y.abs_diff(previous) > 5 && at.duration_since(start) > Duration::from_secs(1) {
            changes.push(at);
            previous = y;
        }
    }
    let mut worst = [Duration::ZERO; 2];
    for pair in changes.windows(2) {
        let elapsed = pair[0].duration_since(start).as_millis();
        let stall = usize::from((4900..=5300).contains(&elapsed));
        worst[stall] = worst[stall].max(pair[1].duration_since(pair[0]));
    }
    let report = format!(
        "camera {} changes, worst gap {:?}, including injected 200 ms pause {:?}; OBS lagged {lagged} of {ticks} frames",
        changes.len(),
        worst[0],
        worst[1]
    );
    // The pause, the last fault, ends well before the end: a camera that
    // stays frozen after a fault fails at any speed.
    let running = |within: u64| {
        changes
            .last()
            .is_some_and(|t| ended.duration_since(*t) <= Duration::from_millis(within))
    };
    if lagged > ticks / 10 {
        return if running(1000) {
            Ok(format!(", {report}, so its timing is not checked"))
        } else {
            Err(format!("{report}; it stopped"))
        };
    }
    // 648 pictures are sent after the first second. The camera and OBS each
    // run at 60 Hz on a clock of their own: while a picture lands next to a
    // tick, as many as every other one is replaced before it is drawn.
    if changes.len() < 280
        || worst[0] > Duration::from_millis(100)
        || worst[1] > Duration::from_millis(300)
        || worst[1] < Duration::from_millis(150)
        || !running(100)
    {
        return Err(report);
    }
    Ok(format!(", {report}"))
}

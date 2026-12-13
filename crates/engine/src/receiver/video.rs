//! H.264 and HEVC worker lifecycle, stream changes and keyframe recovery.

use super::*;
use media::video::{VideoCodec, VideoDecoder};

/// Paces keyframe requests after decode errors. A receiver that cannot decode
/// a stream would otherwise ask every ping, and each answer resends a whole
/// group of pictures. The first request goes at once, later ones at doubling
/// intervals up to [`KeyframeAsk::MAX`]; a good decode resets the pace.
struct KeyframeAsk {
    next: Option<Instant>,
    interval: Duration,
}

impl KeyframeAsk {
    const FIRST: Duration = Duration::from_secs(1);
    const MAX: Duration = Duration::from_secs(30);

    fn new() -> Self {
        KeyframeAsk {
            next: None,
            interval: Self::FIRST,
        }
    }

    /// A decode failed at `now`: whether to ask the sender for a keyframe.
    fn failed(&mut self, now: Instant) -> bool {
        if self.next.is_some_and(|next| now < next) {
            return false;
        }
        self.next = Some(now + self.interval);
        self.interval = (self.interval * 2).min(Self::MAX);
        true
    }

    fn decoded(&mut self) {
        *self = Self::new();
    }
}

/// The open H.264/HEVC decoder and what it was opened for.
struct OpenDecoder {
    generation: u64,
    codec: Codec,
    extradata: Arc<Vec<u8>>,
    decoder: VideoDecoder,
    reported_hardware: Option<bool>,
}

/// Decodes H.264/HEVC packets in order with one decoder per stream. After an
/// error it drops packets until a keyframe and asks the sender for the
/// current group of pictures.
/// Decodes H.264/HEVC packets in order and shows each picture as soon as it
/// is out.
/// Asks the H.264/HEVC decoder to open for the stream as described, before
/// its first packet: a hardware decoder can take a few hundred milliseconds
/// to open (about 230 ms for NVDEC through VA-API).
pub(super) fn warm_up_decoder(shared: &Shared, decoders: &Decoders, generation: u64) {
    // A full queue means the decoder is already busy with this stream.
    if let Some(job) = stream_control(shared, generation, Work::WarmUp) {
        let _ = decoders.stream.try_send(job);
    }
}

/// Releases the H.264/HEVC decoder of a connection that ended. Without this
/// an idle receiver keeps it, and a hardware decoder's GPU surfaces, until
/// the next H.264/HEVC stream.
pub(super) fn close_decoder(shared: &Shared, decoders: &Decoders) {
    if !shared.config.video {
        return;
    }
    let generation = shared.generation.load(Ordering::Acquire);
    // Waits behind the ended stream's queued packets, which the decoder
    // skips; it is gone only if the receiver is stopping.
    if let Some(job) = stream_control(shared, generation, Work::Close) {
        let _ = send_unless_stopped(shared, &decoders.stream, job);
    }
}

/// Waits for room in a decoder's queue, but gives up once the receiver is
/// stopping: OBS's thread is then waiting to join this one.
pub(super) fn send_unless_stopped(
    shared: &Shared,
    decoder: &Tx<Job>,
    mut job: Job,
) -> Result<(), Job> {
    loop {
        match decoder.send_timeout(job, Duration::from_millis(50)) {
            Ok(()) => return Ok(()),
            Err(crossbeam_channel::SendTimeoutError::Timeout(back)) => {
                if shared.stop.load(Ordering::Acquire) {
                    return Err(back);
                }
                job = back;
            }
            Err(crossbeam_channel::SendTimeoutError::Disconnected(back)) => return Err(back),
        }
    }
}

/// A job without a picture for the H.264/HEVC decoder; `None` when the
/// stream is not H.264/HEVC.
fn stream_control(shared: &Shared, generation: u64, work: Work) -> Option<Job> {
    let (codec, extradata, colour) = {
        let stream = lock(&shared.stream);
        (
            stream.codec,
            stream.extradata.clone(),
            stream.colour.clone(),
        )
    };
    matches!(codec, Codec::H264 | Codec::Hevc).then(|| Job {
        colour,
        generation,
        timestamp_ns: 0,
        arrived: clock::now(),
        codec,
        extradata,
        keyframe: false,
        catch_up: true,
        data: Vec::new(),
        alpha: Vec::new(),
        work,
    })
}

pub(super) fn stream_decode_worker(shared: &Shared, jobs: &Rx<Job>) {
    let mut open: Option<OpenDecoder> = None;
    let mut awaiting_keyframe = true;
    let mut ask = KeyframeAsk::new();
    // The stream a decoder last failed to open for: retried on its next
    // keyframe, not on every packet.
    let mut failed_open: Option<(u64, Codec, Arc<Vec<u8>>)> = None;
    for job in jobs.iter() {
        if job.work == Work::Close {
            open = None;
            failed_open = None;
            awaiting_keyframe = true;
            continue;
        }
        let mut presented = false;
        // Decoded, but the decoder holds the picture back for now (opening,
        // or a packet with no picture): neither shown nor dropped.
        let mut held = false;
        let mut decode_ns = 0;
        // Jobs from an older connection are neither shown nor counted.
        let current = job.generation == shared.generation.load(Ordering::Acquire);
        if current {
            let reusable = open.as_ref().is_some_and(|o| {
                o.generation == job.generation
                    && o.codec == job.codec
                    && o.extradata == job.extradata
            });
            if job.work == Work::WarmUp {
                if !reusable {
                    // Close the old decoder before opening the next.
                    drop(open.take());
                    awaiting_keyframe = true;
                    open = open_decoder(shared, &job);
                    failed_open = open
                        .is_none()
                        .then(|| (job.generation, job.codec, job.extradata.clone()));
                }
                continue;
            }
            if !reusable {
                open = None;
                awaiting_keyframe = true;
                let stream = (job.generation, job.codec, job.extradata.clone());
                if job.keyframe || failed_open.as_ref() != Some(&stream) {
                    open = open_decoder(shared, &job);
                    failed_open = open.is_none().then_some(stream);
                }
            }
            if let Some(o) = open.as_mut()
                && (job.keyframe || !awaiting_keyframe)
            {
                awaiting_keyframe = false;
                let started = Instant::now();
                let mut out = false;
                let mut in_sink = false;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut on_frame = |decoded: &FrameRef<'_>| {
                        if job.catch_up {
                            return;
                        }
                        out = true;
                        // Later packets reference this one, so it is always
                        // decoded; when it is late it is just not shown (nor
                        // copied).
                        if !shared.skip_late(&job, jobs) {
                            let elapsed = started.elapsed().as_nanos() as u64;
                            in_sink = true;
                            shared.present_ref(job.meta(), elapsed, decoded);
                            in_sink = false;
                        }
                    };
                    if job.keyframe {
                        o.decoder.decode_keyframe(&job.data, &mut on_frame)
                    } else {
                        o.decoder.decode(&job.data, &mut on_frame)
                    }
                }));
                decode_ns = started.elapsed().as_nanos() as u64;
                match result {
                    Ok(Ok(count)) => {
                        let hardware = o.decoder.is_hardware();
                        if count > 0 && o.reported_hardware != Some(hardware) {
                            o.reported_hardware = Some(hardware);
                            let how = if hardware { "hardware" } else { "software" };
                            log::info!(
                                "{}: decoding {codec:?} in {how}",
                                shared.config.name,
                                codec = o.codec
                            );
                        }
                        if jobs.is_empty() {
                            shared
                                .stream_started
                                .store(job.generation, Ordering::Release);
                        }
                        shared.decode_errors.clear(&shared.config.name);
                        ask.decoded();
                        presented = out;
                        held = !out;
                    }
                    Ok(Err(e)) => {
                        shared
                            .decode_errors
                            .hit(format_args!("{}: {e}", shared.config.name));
                        o.decoder.flush();
                        awaiting_keyframe = true;
                        presented = out;
                        if ask.failed(Instant::now()) {
                            shared.keyframe_wanted.store(true, Ordering::Relaxed);
                        }
                    }
                    Err(payload) => {
                        if in_sink {
                            std::panic::resume_unwind(payload);
                        }
                        log::error!("{}: video decoder panicked", shared.config.name);
                        open = None;
                        presented = out;
                        if ask.failed(Instant::now()) {
                            shared.keyframe_wanted.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        if current && !presented && !held && !shared.skip_late(&job, jobs) {
            shared.present(job.meta(), decode_ns, None);
        }
    }
}

fn open_decoder(shared: &Shared, job: &Job) -> Option<OpenDecoder> {
    let codec = match job.codec {
        Codec::H264 => VideoCodec::H264,
        Codec::Hevc => VideoCodec::Hevc,
        _ => return None,
    };
    match VideoDecoder::new(codec, &job.extradata, true) {
        Ok(decoder) => Some(OpenDecoder {
            reported_hardware: None,
            generation: job.generation,
            codec: job.codec,
            extradata: job.extradata.clone(),
            decoder,
        }),
        Err(e) => {
            shared
                .decode_errors
                .hit(format_args!("{}: {e}", shared.config.name));
            None
        }
    }
}

#[cfg(test)]
mod keyframe_ask_tests {
    use super::*;

    #[test]
    fn repeated_decode_errors_ask_for_keyframes_ever_more_rarely() {
        let start = Instant::now();
        let mut ask = KeyframeAsk::new();
        // Errors every 100 ms for two minutes.
        let asked: Vec<u64> = (0..1200u64)
            .filter(|i| ask.failed(start + Duration::from_millis(i * 100)))
            .map(|i| i / 10)
            .collect();
        // Seconds 0, 1, 3, 7, 15, 31, then every 30.
        assert_eq!(asked, [0, 1, 3, 7, 15, 31, 61, 91]);
    }

    #[test]
    fn a_good_decode_lets_the_next_error_ask_at_once() {
        let start = Instant::now();
        let mut ask = KeyframeAsk::new();
        assert!(ask.failed(start));
        assert!(!ask.failed(start + Duration::from_millis(500)));
        ask.decoded();
        assert!(ask.failed(start + Duration::from_millis(600)));
    }
}

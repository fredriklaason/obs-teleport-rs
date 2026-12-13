//! Whole JPEG frames and incremental strip decoding.

use super::*;
use media::jpeg::{Canceller, PartDecoder, PartedFrame};

/// Decodes JPEG frames in arrival order and shows each as soon as it is done.
pub(super) fn decode_worker(shared: &Shared, jobs: &Rx<Job>) {
    let mut decoder = match media::jpeg::Decoder::new() {
        Ok(decoder) => decoder,
        Err(e) => {
            log::error!("JPEG decoder unavailable: {e}");
            return;
        }
    };
    // The sink returns a reusable buffer after each handoff.
    let mut frame = OwnedFrame::new();
    for job in jobs.iter() {
        if job.generation != shared.generation.load(Ordering::Acquire)
            || shared.skip_late(&job, jobs)
        {
            continue;
        }
        let started = Instant::now();
        // A panic costs the frame, not the receiver (docs/DESIGN.md D7).
        let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decoder.decode(&job.data, &mut frame)?;
            // Bad alpha costs the transparency, not the frame.
            if !job.alpha.is_empty()
                && let Err(e) = decoder.decode_alpha(&job.alpha, &mut frame)
            {
                shared
                    .decode_errors
                    .hit(format_args!("{}: alpha: {e}", shared.config.name));
                decoder.decode(&job.data, &mut frame)?;
            }
            Ok(())
        }))
        .unwrap_or_else(|_| {
            if let Ok(fresh) = media::jpeg::Decoder::new() {
                decoder = fresh;
            }
            Err(media::jpeg::Error::Codec("decoder panicked".into()))
        });
        let decode_ns = started.elapsed().as_nanos() as u64;
        match decoded {
            Ok(()) => {
                shared.decode_errors.clear(&shared.config.name);
                shared.present_jpeg(job.meta(), decode_ns, &mut frame);
            }
            Err(e) => {
                shared
                    .decode_errors
                    .hit(format_args!("{}: {e}", shared.config.name));
                shared.present(job.meta(), decode_ns, None);
            }
        }
    }
}

/// Frame buffers for JPEG frames in parts: one can finish decoding while
/// the next arrives. A frame that starts while both decode is dropped.
const PART_FRAMES: usize = 2;

/// JPEG frames arriving in parts, on the connection thread: each part goes
/// to its strip's decoder at once, and the decode thread that finishes a
/// frame shows it.
pub(super) struct Parts {
    decoder: Option<PartDecoder>,
    pool: BufferPool,
    /// Frame buffers not decoding.
    free: (Tx<OwnedFrame>, Rx<OwnedFrame>),
    /// The frame whose parts are arriving.
    current: Option<Incoming>,
    /// The last frame whose parts all arrived, by timestamp, while it may
    /// still be decoding: given up if it is late once the next one has
    /// arrived too, as a late whole frame is when a newer one waits.
    previous: Option<(u64, Canceller)>,
    /// The frame whose bytes are being counted.
    tally: Option<Tally>,
    generation: u64,
}

/// A frame arriving in parts, for the stats.
struct Tally {
    timestamp_ns: u64,
    /// Bytes of its first part and of every part since.
    first_bytes: usize,
    bytes: usize,
    /// When its first part arrived.
    first_at: u64,
}

struct Incoming {
    timestamp_ns: u64,
    frame: PartedFrame,
    /// When its last part arrived, for the stats.
    arrived: Arc<AtomicU64>,
}

impl Parts {
    pub(super) fn new(shared: &Shared, generation: u64, pool: BufferPool) -> Parts {
        let recycler = pool.clone();
        let decoder = PartDecoder::with_recycler(move |buf| recycler.put(buf))
            .inspect_err(|e| {
                log::error!(
                    "{}: JPEG decoder for parts unavailable: {e}",
                    shared.config.name
                )
            })
            .ok();
        let free = bounded(PART_FRAMES);
        for _ in 0..PART_FRAMES {
            let _ = free.0.try_send(OwnedFrame::new());
        }
        Parts {
            decoder,
            pool,
            free,
            current: None,
            previous: None,
            tally: None,
            generation,
        }
    }

    pub(super) fn add(&mut self, shared: &Arc<Shared>, part: VideoPart) {
        let now = clock::now();
        match &mut self.tally {
            Some(tally) if tally.timestamp_ns == part.timestamp_ns => {
                tally.bytes += part.data.len();
            }
            tally => {
                *tally = Some(Tally {
                    timestamp_ns: part.timestamp_ns,
                    first_bytes: part.data.len(),
                    bytes: part.data.len(),
                    first_at: now,
                });
                shared.first_part(now, part.timestamp_ns);
            }
        }
        if part.last
            && let Some(tally) = self.tally.take()
        {
            lock(&shared.stats).arrived(now, tally.bytes);
            lock(&shared.stats).train(
                now,
                tally.bytes - tally.first_bytes,
                now.saturating_sub(tally.first_at),
            );
        }
        if part.index == 0 {
            self.start(shared, part, now);
            return;
        }
        // Its frame was dropped at its first part, already counted.
        let Some(incoming) = self.current.as_mut() else {
            self.pool.put(part.data);
            return;
        };
        if incoming.timestamp_ns != part.timestamp_ns {
            self.pool.put(part.data);
            self.abandon(shared, "a part of another frame arrived before the last");
            return;
        }
        let timestamp_ns = incoming.timestamp_ns;
        if part.last {
            incoming.arrived.store(now, Ordering::Relaxed);
        }
        if let Err(e) = incoming.frame.add(part.index, part.last, part.data) {
            self.abandon(shared, &e.to_string());
            return;
        }
        if part.last {
            let incoming = self.current.take().expect("checked above");
            self.arrived(shared, timestamp_ns, incoming.frame.canceller());
        }
    }

    /// A frame's last part was added: the frame before it, if late and
    /// still decoding, gives way to it.
    fn arrived(&mut self, shared: &Shared, timestamp_ns: u64, frame: Canceller) {
        if let Some((before, canceller)) = self.previous.replace((timestamp_ns, frame))
            && shared.late(before, Codec::Jpeg)
            && canceller.cancel()
        {
            shared.dropped_behind(before);
        }
    }

    fn start(&mut self, shared: &Arc<Shared>, part: VideoPart, now: u64) {
        if self.current.is_some() {
            self.abandon(shared, "a frame ended without its last part");
        }
        let (Some(decoder), Ok(frame)) = (self.decoder.as_mut(), self.free.1.try_recv()) else {
            // Both frame buffers are decoding: never wait (docs/DESIGN.md §8).
            self.pool.put(part.data);
            shared.dropped_behind(part.timestamp_ns);
            return;
        };
        let meta = Meta {
            colour: lock(&shared.stream).colour.clone(),
            generation: self.generation,
            timestamp_ns: part.timestamp_ns,
            arrived: now,
            catch_up: false,
        };
        let arrived = Arc::new(AtomicU64::new(now));
        let done = {
            let (shared, free, arrived) = (shared.clone(), self.free.0.clone(), arrived.clone());
            move |mut frame: OwnedFrame, result: Result<Duration, media::jpeg::Error>| {
                let meta = Meta {
                    arrived: arrived.load(Ordering::Relaxed),
                    ..meta
                };
                // A panic costs the frame, not its buffer (docs/DESIGN.md D7).
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match result {
                    // Counted where it was given up.
                    Err(media::jpeg::Error::Abandoned) => {}
                    Err(e) => {
                        shared
                            .decode_errors
                            .hit(format_args!("{}: {e}", shared.config.name));
                        shared.present(meta, 0, None);
                    }
                    Ok(decode) => {
                        shared.decode_errors.clear(&shared.config.name);
                        shared.present_jpeg(meta, decode.as_nanos() as u64, &mut frame);
                    }
                }));
                let _ = free.try_send(frame);
            }
        };
        let Some(frame) = decoder.start(part.data, part.last, frame, done) else {
            return;
        };
        if part.last {
            self.arrived(shared, part.timestamp_ns, frame.canceller());
        } else {
            self.current = Some(Incoming {
                timestamp_ns: part.timestamp_ns,
                frame,
                arrived,
            });
        }
    }

    /// Gives up the frame whose parts are arriving, and counts it dropped.
    fn abandon(&mut self, shared: &Shared, why: &str) {
        if self.current.take().is_some() {
            lock(&shared.stats).dropped();
            shared.decode_errors.hit(format_args!(
                "{}: incomplete frame: {why}",
                shared.config.name
            ));
        }
    }

    /// Gives up the frame still arriving and waits until no frame is
    /// decoding, so none is shown after the session ends.
    pub(super) fn finish(mut self, shared: &Shared) {
        self.current = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        for _ in 0..PART_FRAMES {
            let left = deadline.saturating_duration_since(Instant::now());
            if self.free.1.recv_timeout(left).is_err() {
                log::warn!(
                    "{}: a frame in parts never finished decoding",
                    shared.config.name
                );
                return;
            }
        }
    }
}

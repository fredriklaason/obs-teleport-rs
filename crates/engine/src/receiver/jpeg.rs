//! Whole JPEG frames and incremental strip decoding.

use super::*;
use media::jpeg::{Canceller, PartDecoder, PartedFrame, TileCanceller, TileDecoder, TileFrame};
use std::sync::atomic::AtomicUsize;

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

/// Frames in tiles decoding at once on one connection: the two that can be
/// shown and two that only update the reference. A frame that starts while
/// this many decode is dropped, as a frame in strips is when both frame
/// buffers decode, so a receiver that cannot keep up stays current instead
/// of queueing decode work without end. Dropping one costs a resync (every
/// tile coded again), hence the two frames of slack for a brief burst.
const TILE_FRAMES: usize = 4;

/// JPEG frames arriving in parts, on the connection thread: each part goes
/// to its strip's decoder at once, and the decode thread that finishes a
/// frame shows it.
pub(super) struct Parts {
    decoder: Option<PartDecoder>,
    /// For frames in tiles: holds this connection's reference picture.
    tile_decoder: Option<TileDecoder>,
    /// Frames in tiles started and not yet done.
    tiles_in_flight: Arc<AtomicUsize>,
    /// A frame in tiles was dropped and the reference reset: frames that
    /// skip tiles are dropped undecoded until one codes every tile.
    tiles_lost: bool,
    pool: BufferPool,
    /// Frame buffers not decoding.
    free: (Tx<OwnedFrame>, Rx<OwnedFrame>),
    /// The frame whose parts are arriving.
    current: Option<Incoming>,
    /// The last frame whose parts all arrived, by timestamp, while it may
    /// still be decoding: given up if it is late once the next one has
    /// arrived too, as a late whole frame is when a newer one waits.
    previous: Option<(u64, Cancel)>,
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
    /// Whether this frame travels in tiles, and tile counts accumulated across
    /// its parts so sparse frames do not skew link-capacity dispersion.
    tiled: bool,
    tiles: usize,
    coded_tiles: usize,
}

impl Tally {
    /// Whether this frame's part-to-part spread reflects link capacity.
    /// Non-tiled strips always do; tiled frames only do when at least 3/4 of
    /// their tiles were coded, so empty-strip scanning gaps on mostly still
    /// scenes do not understate the link rate.
    fn full_train(&self) -> bool {
        !self.tiled
            || (self.tiles > 0
                && self.coded_tiles.saturating_mul(4) >= self.tiles.saturating_mul(3))
    }
}

struct Incoming {
    timestamp_ns: u64,
    frame: Frame,
    /// When its last part arrived, for the stats.
    arrived: Arc<AtomicU64>,
}

/// A frame arriving in parts: strips of a JPEG, or a frame in tiles.
enum Frame {
    Strips(PartedFrame),
    Tiles(TileFrame),
}

impl Frame {
    fn add(&mut self, index: u16, last: bool, data: Vec<u8>) -> Result<(), media::jpeg::Error> {
        match self {
            Frame::Strips(frame) => frame.add(index, last, data),
            Frame::Tiles(frame) => frame.add(index, last, data),
        }
    }

    fn canceller(&self) -> Cancel {
        match self {
            Frame::Strips(frame) => Cancel::Strips(frame.canceller()),
            Frame::Tiles(frame) => Cancel::Tiles(frame.canceller()),
        }
    }
}

/// Stops a frame from being shown. A frame in tiles still updates the
/// reference.
enum Cancel {
    Strips(Canceller),
    Tiles(TileCanceller),
}

impl Cancel {
    fn cancel(&self) -> bool {
        match self {
            Cancel::Strips(c) => c.cancel(),
            Cancel::Tiles(c) => c.cancel(),
        }
    }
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
        let recycler = pool.clone();
        let tile_decoder = TileDecoder::with_recycler(move |buf| recycler.put(buf))
            .inspect_err(|e| {
                log::error!(
                    "{}: JPEG decoder for tiles unavailable: {e}",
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
            tile_decoder,
            tiles_in_flight: Arc::new(AtomicUsize::new(0)),
            tiles_lost: false,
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
        let part_tiles = part
            .tiles
            .then(|| media::jpeg::tile_part_counts(&part.data))
            .flatten();
        match &mut self.tally {
            Some(tally) if tally.timestamp_ns == part.timestamp_ns => {
                tally.bytes += part.data.len();
                if part.tiles {
                    tally.tiled = true;
                    if let Some((tiles, coded)) = part_tiles {
                        tally.tiles += tiles;
                        tally.coded_tiles += coded;
                    }
                }
            }
            tally => {
                let (tiles, coded_tiles) = part_tiles.unwrap_or((0, 0));
                *tally = Some(Tally {
                    timestamp_ns: part.timestamp_ns,
                    first_bytes: part.data.len(),
                    bytes: part.data.len(),
                    first_at: now,
                    tiled: part.tiles,
                    tiles,
                    coded_tiles,
                });
                shared.first_part(now, part.timestamp_ns);
            }
        }
        if part.last
            && let Some(tally) = self.tally.take()
        {
            lock(&shared.stats).arrived(now, tally.bytes);
            if tally.full_train() {
                lock(&shared.stats).train(
                    now,
                    tally.bytes - tally.first_bytes,
                    now.saturating_sub(tally.first_at),
                );
            }
        }
        if part.index == 0 {
            if part.tiles {
                self.start_tiles(shared, part, now);
            } else {
                self.start(shared, part, now);
            }
            return;
        }
        // Its frame was dropped at its first part, already counted.
        let Some(incoming) = self.current.as_mut() else {
            self.pool.put(part.data);
            return;
        };
        if incoming.timestamp_ns != part.timestamp_ns
            || part.tiles != matches!(incoming.frame, Frame::Tiles(_))
        {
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
    fn arrived(&mut self, shared: &Shared, timestamp_ns: u64, frame: Cancel) {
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
        self.started(
            shared,
            part.timestamp_ns,
            part.last,
            Frame::Strips(frame),
            arrived,
        );
    }

    fn started(
        &mut self,
        shared: &Shared,
        timestamp_ns: u64,
        last: bool,
        frame: Frame,
        arrived: Arc<AtomicU64>,
    ) {
        if last {
            self.arrived(shared, timestamp_ns, frame.canceller());
        } else {
            self.current = Some(Incoming {
                timestamp_ns,
                frame,
                arrived,
            });
        }
    }

    /// Starts a frame in tiles. Without a free frame buffer it still
    /// updates the reference, only it is not shown, so later frames that
    /// skip its tiles stay right. Only when [`TILE_FRAMES`] decode already
    /// is it dropped whole; the reference then starts again from a frame
    /// that codes every tile.
    fn start_tiles(&mut self, shared: &Arc<Shared>, part: VideoPart, now: u64) {
        if self.current.is_some() {
            self.abandon(shared, "a frame ended without its last part");
        }
        let Some(decoder) = self.tile_decoder.as_mut() else {
            self.pool.put(part.data);
            shared.dropped_behind(part.timestamp_ns);
            return;
        };
        let whole = media::jpeg::codes_every_tile(&part.data);
        let busy = self.tiles_in_flight.load(Ordering::Acquire) >= TILE_FRAMES;
        if busy || (self.tiles_lost && !whole) {
            // Never wait (docs/DESIGN.md §8). The dropped frame's tiles are
            // unknown, so the reference is no use; ask again if the frame
            // dropped was the answer to the last request.
            if busy && (whole || !self.tiles_lost) {
                decoder.reset();
                shared.want_tile_resync();
                self.tiles_lost = true;
            }
            self.pool.put(part.data);
            shared.dropped_behind(part.timestamp_ns);
            return;
        }
        self.tiles_lost = false;
        let buffer = self.free.1.try_recv().ok();
        if buffer.is_none() {
            // Both frame buffers are showing frames: never wait (docs/DESIGN.md §8).
            shared.dropped_behind(part.timestamp_ns);
        }
        let meta = Meta {
            colour: lock(&shared.stream).colour.clone(),
            generation: self.generation,
            timestamp_ns: part.timestamp_ns,
            arrived: now,
            catch_up: false,
        };
        let arrived = Arc::new(AtomicU64::new(now));
        self.tiles_in_flight.fetch_add(1, Ordering::AcqRel);
        let done = {
            let (shared, free, arrived) = (shared.clone(), self.free.0.clone(), arrived.clone());
            let in_flight = self.tiles_in_flight.clone();
            move |mut frame: Option<OwnedFrame>, result: Result<Duration, media::jpeg::Error>| {
                let meta = Meta {
                    arrived: arrived.load(Ordering::Relaxed),
                    ..meta
                };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match result {
                    // Counted where it was given up or found no buffer.
                    Err(media::jpeg::Error::Abandoned) => {}
                    Err(media::jpeg::Error::Stale) => {
                        lock(&shared.stats).dropped(clock::now());
                        shared.want_tile_resync();
                    }
                    Err(e) => {
                        shared
                            .decode_errors
                            .hit(format_args!("{}: {e}", shared.config.name));
                        shared.want_tile_resync();
                        shared.present(meta, 0, None);
                    }
                    Ok(decode) => {
                        shared.decode_errors.clear(&shared.config.name);
                        if let Some(frame) = frame.as_mut() {
                            shared.present_jpeg(meta, decode.as_nanos() as u64, frame);
                        }
                    }
                }));
                if let Some(frame) = frame {
                    let _ = free.try_send(frame);
                }
                in_flight.fetch_sub(1, Ordering::AcqRel);
            }
        };
        let Some(frame) = decoder.start(part.data, part.last, buffer, done) else {
            return;
        };
        self.started(
            shared,
            part.timestamp_ns,
            part.last,
            Frame::Tiles(frame),
            arrived,
        );
    }

    /// Gives up the frame whose parts are arriving, and counts it dropped.
    fn abandon(&mut self, shared: &Shared, why: &str) {
        if let Some(incoming) = self.current.take() {
            // Its missing strips' tiles are unknown now.
            if matches!(incoming.frame, Frame::Tiles(_)) {
                shared.want_tile_resync();
            }
            lock(&shared.stats).dropped(clock::now());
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
        // Frames in tiles without a frame buffer may still be decoding.
        while self.tiles_in_flight.load(Ordering::Acquire) > 0 {
            if Instant::now() >= deadline {
                log::warn!(
                    "{}: a frame in tiles never finished decoding",
                    shared.config.name
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Tally;

    fn tally(tiled: bool, tiles: usize, coded_tiles: usize) -> Tally {
        Tally {
            timestamp_ns: 0,
            first_bytes: 1_000,
            bytes: 100_000,
            first_at: 0,
            tiled,
            tiles,
            coded_tiles,
        }
    }

    #[test]
    fn sparse_tiled_frames_do_not_feed_link_capacity_train() {
        assert!(tally(false, 0, 0).full_train());
        assert!(tally(true, 100, 100).full_train());
        assert!(tally(true, 100, 75).full_train());
        assert!(!tally(true, 100, 74).full_train());
        assert!(!tally(true, 100, 10).full_train());
        assert!(!tally(true, 0, 0).full_train());
    }
}

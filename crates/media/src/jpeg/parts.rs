//! Incremental decoding and cancellation of JPEG frames arriving in strips.

use super::*;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Called once when a frame that arrived in parts is done: with the frame,
/// and the time its decoding took after its last part was added, or why it
/// was not decoded ([`Error::Abandoned`] when it was given up).
pub type Done = Box<dyn FnOnce(OwnedFrame, Result<Duration, Error>) + Send>;

type Recycler = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// Starts frames that arrive in parts (see [`Encoder::encode_parts`]).
/// Keep one per receiving connection; its handle is reused.
pub struct PartDecoder {
    /// Reads and checks headers.
    decompressor: Decompressor,
    /// Optional callback that receives finished part buffers for reuse.
    recycle: Option<Recycler>,
}

impl fmt::Debug for PartDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PartDecoder").finish_non_exhaustive()
    }
}

impl PartDecoder {
    pub fn new() -> Result<PartDecoder, Error> {
        Ok(PartDecoder {
            decompressor: Decompressor::new()?,
            recycle: None,
        })
    }

    /// Like [`new`](Self::new), returning finished strip buffers to `recycle`
    /// so callers can pool `Vec<u8>` allocations across frames.
    pub fn with_recycler(
        recycle: impl Fn(Vec<u8>) + Send + Sync + 'static,
    ) -> Result<PartDecoder, Error> {
        Ok(PartDecoder {
            decompressor: Decompressor::new()?,
            recycle: Some(Arc::new(recycle)),
        })
    }

    fn recycle_buf(&self, buf: Vec<u8>) {
        if let Some(recycle) = &self.recycle {
            recycle(buf);
        }
    }

    /// Starts decoding a frame into `frame` from its first part, checking
    /// its header as [`Decoder::decode`] does, and decodes the first strip
    /// at once on the decode threads. Add the rest with
    /// [`PartedFrame::add`]. `done` is called exactly once, on whichever
    /// thread finishes the frame; when the part is refused it is called
    /// here, and this returns None.
    pub fn start(
        &mut self,
        part: Vec<u8>,
        last: bool,
        frame: OwnedFrame,
        done: impl FnOnce(OwnedFrame, Result<Duration, Error>) + Send + 'static,
    ) -> Option<PartedFrame> {
        let header = match self.decompressor.read_header(&part) {
            Ok(header) => header,
            Err(e) => {
                // A failed read can leave the handle mid-header.
                if let Ok(fresh) = Decompressor::new() {
                    self.decompressor = fresh;
                }
                self.recycle_buf(part);
                done(frame, Err(e.into()));
                return None;
            }
        };
        let Some(head) =
            strips::Head::read(&part).filter(|head| head.data(&part, 0, last).is_some())
        else {
            self.recycle_buf(part);
            done(frame, Err(Error::BadPart));
            return None;
        };
        let inner = Arc::new(Inner {
            remaining: AtomicUsize::new(head.strips.len()),
            head,
            first: part,
            frame: Mutex::new(Some(frame)),
            cancelled: AtomicBool::new(false),
            recycle: self.recycle.clone(),
            state: Mutex::new(State {
                done: Some(Box::new(done)),
                error: None,
                last_added: None,
            }),
        });
        let prepared = {
            let mut frame = lock(&inner.frame);
            let frame = frame.as_mut().expect("the frame is in place until done");
            prepare(&header, frame).map(|(shape, pixels)| {
                // SAFETY: the pixels stay where they are, alive, until the
                // frame leaves `inner`, which happens only once every target
                // made from them is gone (see `Inner::remaining`). Targets
                // cover disjoint rows, and nothing else touches the frame
                // meanwhile.
                let pixels: &'static mut [u8] = unsafe { &mut *std::ptr::from_mut(pixels) };
                targets(&shape, pixels, &inner.head.strips)
            })
        };
        let targets = match prepared {
            Ok(targets) => targets,
            Err(e) => {
                lock(&inner.state).error = Some(e);
                inner.finished(inner.head.strips.len());
                return None;
            }
        };
        let mut parted = PartedFrame {
            targets: targets.into_iter().map(Some).collect(),
            inner,
            next: 0,
        };
        parted.submit(0, last, None).ok()?;
        Some(parted)
    }
}

/// A frame decoding as its parts arrive. Dropping it before its last part
/// was added gives it up ([`Error::Abandoned`]).
pub struct PartedFrame {
    inner: Arc<Inner>,
    /// Each strip's rows until its part is added.
    targets: Vec<Option<Target<'static>>>,
    /// The part expected next.
    next: usize,
}

impl fmt::Debug for PartedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PartedFrame")
            .field("next", &self.next)
            .field("parts", &self.targets.len())
            .finish_non_exhaustive()
    }
}

impl PartedFrame {
    /// Adds the next part, and decodes its strip on the decode threads. A
    /// part out of order, or not framed as this part of the frame, gives
    /// the frame up and returns [`Error::BadPart`].
    pub fn add(&mut self, index: u16, last: bool, part: Vec<u8>) -> Result<(), Error> {
        if usize::from(index) != self.next || self.next == 0 {
            if let Some(recycle) = &self.inner.recycle {
                recycle(part);
            }
            self.give_up();
            return Err(Error::BadPart);
        }
        self.submit(self.next, last, Some(part))
    }

    /// Whether every part was added.
    pub fn is_complete(&self) -> bool {
        self.next == self.targets.len()
    }

    /// A handle that can give this frame up from elsewhere.
    pub fn canceller(&self) -> Canceller {
        Canceller(self.inner.clone())
    }

    /// Queues strip `k`, from `part` (None: the first part).
    fn submit(&mut self, k: usize, last: bool, part: Option<Vec<u8>>) -> Result<(), Error> {
        let bytes = part.as_deref().unwrap_or(&self.inner.first);
        let range = self.inner.head.data(bytes, k, last).map(|data| {
            let start = data.as_ptr() as usize - bytes.as_ptr() as usize;
            start..start + data.len()
        });
        let target = range
            .is_some()
            .then(|| self.targets.get_mut(k).and_then(Option::take))
            .flatten();
        let (Some(target), Some(range)) = (target, range) else {
            if let (Some(part), Some(recycle)) = (part, &self.inner.recycle) {
                recycle(part);
            }
            self.give_up();
            return Err(Error::BadPart);
        };
        self.next = k + 1;
        if last {
            lock(&self.inner.state).last_added = Some(Instant::now());
        }
        DecodeThreads::submit_job(Job::Strip(Task {
            frame: self.inner.clone(),
            k,
            part,
            range,
            target,
        }));
        Ok(())
    }

    /// Gives up the strips whose parts were not added.
    fn give_up(&mut self) {
        self.inner.cancel();
        let left = self.targets.iter_mut().filter_map(Option::take).count();
        self.next = self.targets.len();
        self.inner.finished(left);
    }
}

impl Drop for PartedFrame {
    fn drop(&mut self) {
        if !self.is_complete() {
            self.give_up();
        }
    }
}

/// Gives a [`PartedFrame`] up after its last part was added, e.g. because
/// it is late and a newer frame has started.
#[derive(Clone)]
pub struct Canceller(Arc<Inner>);

impl fmt::Debug for Canceller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Canceller").finish_non_exhaustive()
    }
}

impl Canceller {
    /// Gives the frame up: strips not yet decoded are skipped and `done`
    /// gets [`Error::Abandoned`]. False when the frame was already done.
    pub fn cancel(&self) -> bool {
        self.0.cancel()
    }
}

/// What a frame's strips share while they decode.
struct Inner {
    head: strips::Head,
    /// The first part: the header and strip 0.
    first: Vec<u8>,
    /// The frame, taken out once to hand to `done`. The strips write into
    /// its pixels through their targets meanwhile, without this lock.
    frame: Mutex<Option<OwnedFrame>>,
    /// Strips not yet decoded or given up. The one that brings it to zero
    /// finishes the frame; every target is dropped before it counts down.
    remaining: AtomicUsize,
    /// Skip what is left: set with `state` locked.
    cancelled: AtomicBool,
    recycle: Option<Recycler>,
    state: Mutex<State>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(recycle) = self.recycle.take() {
            let first = std::mem::take(&mut self.first);
            if !first.is_empty() {
                recycle(first);
            }
        }
    }
}

struct State {
    /// Taken once, when the frame is done.
    done: Option<Done>,
    /// The first decode error.
    error: Option<Error>,
    last_added: Option<Instant>,
}

impl Inner {
    fn cancel(&self) -> bool {
        let state = lock(&self.state);
        if state.done.is_none() {
            return false;
        }
        self.cancelled.store(true, Ordering::Relaxed);
        true
    }

    /// Counts `strips` as finished, and finishes the frame after the last.
    fn finished(&self, strips: usize) {
        if strips == 0 || self.remaining.fetch_sub(strips, Ordering::AcqRel) != strips {
            return;
        }
        let (done, result) = {
            let mut state = lock(&self.state);
            let Some(done) = state.done.take() else {
                return;
            };
            let result = match state.error.take() {
                Some(e) => Err(e),
                None if self.cancelled.load(Ordering::Relaxed) => Err(Error::Abandoned),
                None => Ok(state.last_added.map_or(Duration::ZERO, |at| at.elapsed())),
            };
            (done, result)
        };
        let frame = lock(&self.frame).take().unwrap_or_default();
        done(frame, result);
    }
}

/// One strip to decode.
pub(super) struct Task {
    frame: Arc<Inner>,
    k: usize,
    /// The strip's part; None for the first, kept in `frame`.
    part: Option<Vec<u8>>,
    /// The strip's entropy-coded data in its part.
    range: std::ops::Range<usize>,
    target: Target<'static>,
}

impl Task {
    fn run(self, lane: &mut Option<DecodeLane>) {
        let frame = self.frame.clone();
        // The target ends inside `decode`, before the strip counts down.
        let result = self.decode(lane);
        if let Err(e) = result {
            {
                let mut state = lock(&frame.state);
                state.error.get_or_insert(e);
            }
            frame.cancelled.store(true, Ordering::Relaxed);
        }
        frame.finished(1);
    }

    /// Decodes the strip into its target, unless the frame was given up.
    fn decode(self, lane: &mut Option<DecodeLane>) -> Result<(), Error> {
        let Task {
            frame,
            k,
            part,
            range,
            target,
        } = self;
        if frame.cancelled.load(Ordering::Relaxed) {
            if let (Some(part), Some(recycle)) = (part, &frame.recycle) {
                recycle(part);
            }
            return Ok(());
        }
        let result = match lane {
            Some(lane) => {
                let data = &part.as_deref().unwrap_or(&frame.first)[range];
                catch_unwind(AssertUnwindSafe(|| {
                    lane.decode_strip(&frame.head, &frame.first, k, data, target)
                }))
                .unwrap_or_else(|_| Err(Error::Codec("strip decoder panicked".into())))
            }
            None => Err(Error::Codec("no decoder".into())),
        };
        if let (Some(part), Some(recycle)) = (part, &frame.recycle) {
            recycle(part);
        }
        if result.is_err() {
            // A failed decode can leave a handle mid-header.
            *lane = DecodeLane::new().ok();
        }
        result
    }
}

/// Work for the decode threads.
pub(super) enum Job {
    Strip(Task),
    Tile(super::tiles::TileTask),
}

impl Job {
    fn run(self, lane: &mut Option<DecodeLane>) {
        match self {
            Job::Strip(task) => task.run(lane),
            Job::Tile(task) => task.run(lane),
        }
    }
}

/// Strip decoders shared by every [`PartDecoder`] in the process. Parts
/// arrive at network pace, so these threads wait on a queue of their own
/// rather than on the encoder's crew, whose threads must never wait on the
/// network.
pub(super) struct DecodeThreads {
    stopping: AtomicBool,
    queue: Mutex<VecDeque<Job>>,
    ready: Condvar,
}

static DECODERS: Mutex<Option<Pool<DecodeThreads>>> = Mutex::new(None);

/// Called after all senders and receivers stop. Drain any outstanding
/// completions and join both pools before the module can be unmapped.
pub fn shutdown() {
    let pool = lock(&DECODERS).take();
    if let Some(pool) = pool {
        {
            let _queue = lock(&pool.shared.queue);
            pool.shared.stopping.store(true, Ordering::Relaxed);
            pool.shared.ready.notify_all();
        }
        pool.join();
    }
    Crew::shutdown();
}

impl DecodeThreads {
    fn get() -> Option<Arc<DecodeThreads>> {
        let mut slot = lock(&DECODERS);
        let pool = slot.get_or_insert_with(|| {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
            let count = if cores < 2 { 0 } else { cores.min(MAX_STRIPS) };
            let state = DecodeThreads {
                queue: Mutex::new(VecDeque::new()),
                ready: Condvar::new(),
                stopping: AtomicBool::new(false),
            };
            Pool::start(state, "teleport-jpeg-part", count, DecodeThreads::serve)
        });
        (pool.count() > 0).then(|| pool.shared.clone())
    }

    /// Runs `task` on a decode thread, or here on a one-core machine. Jobs
    /// start in the order they were submitted.
    pub(super) fn submit_job(task: Job) {
        match DecodeThreads::get() {
            Some(threads) => {
                let mut queue = lock(&threads.queue);
                // Always wake a worker for an empty queue or actual JPEG
                // work. For a burst of unchanged strips one awake worker
                // can drain the copies without waking the whole pool.
                let wake = queue.is_empty() || !matches!(&task, Job::Tile(t) if t.reused());
                queue.push_back(task);
                drop(queue);
                if wake {
                    threads.ready.notify_one();
                }
            }
            None => {
                thread_local! {
                    static LANE: std::cell::RefCell<Option<DecodeLane>> =
                        std::cell::RefCell::new(DecodeLane::new().ok());
                }
                LANE.with_borrow_mut(|lane| task.run(lane));
            }
        }
    }

    fn serve(&self) {
        let mut lane = DecodeLane::new().ok();
        loop {
            let task = {
                let mut queue = lock(&self.queue);
                loop {
                    if let Some(task) = queue.pop_front() {
                        break task;
                    }
                    if self.stopping.load(Ordering::Relaxed) {
                        return;
                    }
                    queue = self
                        .ready
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            task.run(&mut lane);
        }
    }
}

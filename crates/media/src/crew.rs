//! Threads that code the strips of one frame at the same time.
//!
//! A general pool does not fit: it wakes helpers one at a time as work
//! appears and spins idle threads before they sleep, which costs latency and
//! CPU at 60 frames a second. Here a call wakes as many threads as it has
//! strips, all at once; the caller codes strips too; idle threads block.
//!
//! [`Crew::for_each_in_order`] also hands each finished index back to the
//! caller in order, so a frame's strips can leave while later ones are coded.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// One call's work: `count` indices, each claimed once.
struct Batch {
    next: AtomicUsize,
    count: usize,
    /// The caller's closure. Valid while an index is unclaimed: the caller
    /// waits for every index to finish before returning.
    work: *const (dyn Fn(usize) + Sync + 'static),
    /// Indices finished so far (updated lock-free by workers).
    finished_count: AtomicUsize,
    /// True once any worker has stored a panic in `wait_lock`.
    panicked: AtomicBool,
    /// Index the caller is currently blocked waiting on in `for_each_in_order`,
    /// or `usize::MAX` when the caller is not waiting on a specific index.
    waiting: AtomicUsize,
    /// Protects `wake` and stores the first panic. Only acquired on panic,
    /// when waking a blocked caller, or when all indices have finished.
    wait_lock: Mutex<Option<Box<dyn Any + Send>>>,
    wake: Condvar,
    /// Which indices have finished, for a caller that takes them in order;
    /// empty otherwise.
    done: Vec<AtomicBool>,
}

// SAFETY: `work` points to a `Sync` closure that outlives every call made
// through it (see the field); everything else is Send and Sync.
unsafe impl Send for Batch {}
unsafe impl Sync for Batch {}

impl Batch {
    fn new(count: usize, work: *const (dyn Fn(usize) + Sync + 'static), ordered: bool) -> Batch {
        Batch {
            next: AtomicUsize::new(0),
            count,
            work,
            finished_count: AtomicUsize::new(0),
            panicked: AtomicBool::new(false),
            waiting: AtomicUsize::new(usize::MAX),
            wait_lock: Mutex::new(None),
            wake: Condvar::new(),
            done: if ordered {
                (0..count).map(|_| AtomicBool::new(false)).collect()
            } else {
                Vec::new()
            },
        }
    }

    /// Runs indices until none are left to claim.
    fn help(&self) {
        while self.help_one() {}
    }

    /// Claims and runs one index; false when none was left.
    fn help_one(&self) -> bool {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        if index >= self.count {
            return false;
        }
        // SAFETY: this index was unclaimed, so the caller is still
        // waiting and the closure is alive.
        let work = unsafe { &*self.work };
        let result = catch_unwind(AssertUnwindSafe(|| work(index)));
        if let Err(panic) = result {
            lock(&self.wait_lock).get_or_insert(panic);
            self.panicked.store(true, Ordering::Release);
        }
        if let Some(done) = self.done.get(index) {
            done.store(true, Ordering::SeqCst);
        }
        let prev = self.finished_count.fetch_add(1, Ordering::SeqCst);
        let all_done = prev + 1 == self.count;
        if all_done || self.waiting.load(Ordering::SeqCst) == index {
            let _guard = lock(&self.wait_lock);
            self.wake.notify_one();
        }
        true
    }

    /// Waits until every index has finished, and returns the first panic.
    fn wait(&self) -> Option<Box<dyn Any + Send>> {
        if self.finished_count.load(Ordering::Acquire) < self.count {
            let mut guard = lock(&self.wait_lock);
            while self.finished_count.load(Ordering::Acquire) < self.count {
                guard = self
                    .wake
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        if self.panicked.load(Ordering::Acquire) {
            lock(&self.wait_lock).take()
        } else {
            None
        }
    }

    fn claimed(&self) -> bool {
        self.next.load(Ordering::Relaxed) >= self.count
    }
}

/// Workers share the queue, while the module owns their join handles.
/// The owner signals shutdown under the queue lock before joining.
pub(crate) struct Pool<T> {
    pub shared: Arc<T>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl<T: Send + Sync + 'static> Pool<T> {
    pub fn start(state: T, prefix: &str, count: usize, serve: fn(&T)) -> Self {
        let shared = Arc::new(state);
        let handles = (0..count)
            .filter_map(|i| {
                let state = shared.clone();
                std::thread::Builder::new()
                    .name(format!("{prefix}-{i}"))
                    .spawn(move || serve(&state))
                    .ok()
            })
            .collect();
        Self { shared, handles }
    }

    pub fn count(&self) -> usize {
        self.handles.len()
    }

    pub fn join(self) {
        for handle in self.handles {
            let _ = handle.join();
        }
    }
}

static CREW: Mutex<Option<Pool<Crew>>> = Mutex::new(None);

pub(crate) struct Crew {
    stopping: AtomicBool,
    queue: Mutex<VecDeque<Arc<Batch>>>,
    work_ready: Condvar,
    helpers: AtomicUsize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Crew {
    /// The process's crew of `helpers` threads, started on first use. None
    /// when no thread could start.
    pub(crate) fn get(helpers: usize) -> Option<Arc<Crew>> {
        let mut slot = lock(&CREW);
        let pool = slot.get_or_insert_with(|| {
            let crew = Crew {
                queue: Mutex::new(VecDeque::new()),
                work_ready: Condvar::new(),
                helpers: AtomicUsize::new(0),
                stopping: AtomicBool::new(false),
            };
            let pool = Pool::start(crew, "teleport-jpeg", helpers, Crew::serve);
            pool.shared.helpers.store(pool.count(), Ordering::Relaxed);
            pool
        });
        (pool.count() > 0).then(|| pool.shared.clone())
    }

    pub(crate) fn shutdown() {
        let pool = lock(&CREW).take();
        if let Some(pool) = pool {
            {
                let _queue = lock(&pool.shared.queue);
                pool.shared.stopping.store(true, Ordering::Relaxed);
                pool.shared.work_ready.notify_all();
            }
            pool.join();
        }
    }

    /// Threads besides a caller.
    pub(crate) fn helpers(&self) -> usize {
        self.helpers.load(Ordering::Relaxed)
    }

    fn serve(&self) {
        loop {
            let batch = {
                let mut queue = lock(&self.queue);
                loop {
                    // Drop batches whose indices are all claimed.
                    while queue.front().is_some_and(|b| b.claimed()) {
                        queue.pop_front();
                    }
                    if let Some(batch) = queue.front() {
                        break batch.clone();
                    }
                    if self.stopping.load(Ordering::Relaxed) {
                        return;
                    }
                    queue = self
                        .work_ready
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            batch.help();
        }
    }

    /// Calls `work(i)` for every `i` in `0..count`, on this thread and up to
    /// `count - 1` helpers at once, and returns when all have finished. A
    /// panic in `work` is resumed here after the rest finish.
    pub(crate) fn for_each(&self, count: usize, work: &(dyn Fn(usize) + Sync)) {
        if count == 0 {
            return;
        }
        let batch = self.start(count, usize::MAX, work, false);
        batch.help();
        if let Some(panic) = batch.wait() {
            resume_unwind(panic);
        }
    }

    /// Like [`for_each`](Self::for_each), and calls `ready(i)` on this thread
    /// for `i` = 0, 1, 2… as soon as `work(i)` and every index before it have
    /// finished. Between calls this thread runs indices too, so `ready` can
    /// wait up to one index's work. Once `work` has panicked, `ready` is not
    /// called again; the panic is resumed here after every index finishes.
    #[cfg(test)]
    pub(crate) fn for_each_in_order(
        &self,
        count: usize,
        work: &(dyn Fn(usize) + Sync),
        ready: &mut dyn FnMut(usize),
    ) {
        self.for_each_in_order_waking(count, usize::MAX, work, ready);
    }

    /// Like [`for_each_in_order`](Self::for_each_in_order), waking at most
    /// `wake` helpers: enough to keep ahead of whatever takes the indices
    /// away, without waking cores that would only idle afterwards.
    pub(crate) fn for_each_in_order_waking(
        &self,
        count: usize,
        wake: usize,
        work: &(dyn Fn(usize) + Sync),
        ready: &mut dyn FnMut(usize),
    ) {
        if count == 0 {
            return;
        }
        let batch = self.start(count, wake, work, true);
        // Whatever happens below, `work` must not outlive this call.
        let finish = Finish(&batch);
        let mut next = 0;
        while next < count {
            if batch.done[next].load(Ordering::Acquire) {
                if batch.panicked.load(Ordering::Acquire) {
                    break;
                }
                ready(next);
                next += 1;
            } else if !batch.help_one() {
                let mut guard = lock(&batch.wait_lock);
                batch.waiting.store(next, Ordering::SeqCst);
                while !batch.done[next].load(Ordering::SeqCst) {
                    guard = batch
                        .wake
                        .wait(guard)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                batch.waiting.store(usize::MAX, Ordering::Relaxed);
            }
        }
        drop(finish);
        if let Some(panic) = batch.wait() {
            resume_unwind(panic);
        }
    }

    /// Also used partway through a batch when the first strips reveal
    /// more work than the previous frame predicted.
    pub(crate) fn wake_helpers(&self, count: usize, limit: usize) {
        for _ in 0..wakes(count, self.helpers(), limit) {
            self.work_ready.notify_one();
        }
    }

    /// Queues a batch and wakes up to `wake` helpers for it.
    fn start(
        &self,
        count: usize,
        wake: usize,
        work: &(dyn Fn(usize) + Sync),
        ordered: bool,
    ) -> Arc<Batch> {
        // SAFETY: only the lifetime is erased. The caller does not return
        // until every index has finished, and no index can be claimed after
        // that (see `Batch::work`).
        let work: &(dyn Fn(usize) + Sync + 'static) = unsafe { std::mem::transmute(work) };
        let batch = Arc::new(Batch::new(count, work, ordered));
        if count > 1 {
            lock(&self.queue).push_back(batch.clone());
            self.wake_helpers(count, wake);
        }
        batch
    }
}

/// Helpers to wake for `count` indices: the caller takes one, and no more
/// than `wake` or the crew has.
fn wakes(count: usize, helpers: usize, wake: usize) -> usize {
    count.saturating_sub(1).min(helpers).min(wake)
}

/// Runs a batch's remaining indices and waits for all of them when dropped,
/// also while unwinding, so its closure is never used after its caller
/// returns.
struct Finish<'a>(&'a Batch);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        self.0.help();
        // Kept for the caller to resume; dropped if it is unwinding already.
        if let Some(panic) = self.0.wait() {
            *lock(&self.0.wait_lock) = Some(panic);
            self.0.panicked.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_index_runs_once_even_with_more_indices_than_threads() {
        let crew = Crew::get(3).unwrap();
        let hits: Vec<AtomicUsize> = (0..50).map(|_| AtomicUsize::new(0)).collect();
        crew.for_each(hits.len(), &|i| {
            hits[i].fetch_add(1, Ordering::Relaxed);
        });
        assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
    }

    #[test]
    fn calls_from_several_threads_do_not_mix_up_their_work() {
        let crew = Crew::get(3).unwrap();
        std::thread::scope(|scope| {
            for t in 0..4 {
                let crew = crew.clone();
                scope.spawn(move || {
                    for _ in 0..200 {
                        let sum = AtomicUsize::new(0);
                        crew.for_each(8, &|i| {
                            sum.fetch_add(i + t, Ordering::Relaxed);
                        });
                        assert_eq!(sum.load(Ordering::Relaxed), 28 + 8 * t);
                    }
                });
            }
        });
    }

    #[test]
    fn a_panic_reaches_the_caller_after_the_rest_finish() {
        let crew = Crew::get(3).unwrap();
        let done = AtomicUsize::new(0);
        let result = catch_unwind(AssertUnwindSafe(|| {
            crew.for_each(8, &|i| {
                assert_ne!(i, 3, "strip 3 fails");
                done.fetch_add(1, Ordering::Relaxed);
            });
        }));
        assert!(result.is_err());
        assert_eq!(done.load(Ordering::Relaxed), 7);
        // The crew still works afterwards.
        let after = AtomicUsize::new(0);
        crew.for_each(4, &|_| {
            after.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(after.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn a_batch_wakes_no_more_helpers_than_asked_needed_or_available() {
        assert_eq!(wakes(45, 15, usize::MAX), 15);
        assert_eq!(wakes(45, 15, 1), 1);
        assert_eq!(wakes(3, 15, usize::MAX), 2);
        assert_eq!(wakes(1, 15, 4), 0);
        assert_eq!(wakes(0, 15, 4), 0);
    }

    #[test]
    fn in_order_waking_few_helpers_still_runs_every_index_in_order() {
        let crew = Crew::get(3).unwrap();
        for wake in [0, 1] {
            let worked: Vec<AtomicUsize> = (0..40).map(|_| AtomicUsize::new(0)).collect();
            let mut seen = Vec::new();
            crew.for_each_in_order_waking(
                worked.len(),
                wake,
                &|i| {
                    worked[i].fetch_add(1, Ordering::Relaxed);
                },
                &mut |i| seen.push(i),
            );
            assert_eq!(seen, (0..40).collect::<Vec<_>>());
            assert!(worked.iter().all(|w| w.load(Ordering::Relaxed) == 1));
        }
    }

    #[test]
    fn in_order_hands_each_index_back_in_order_after_its_work() {
        let crew = Crew::get(3).unwrap();
        let worked: Vec<AtomicBool> = (0..50).map(|_| AtomicBool::new(false)).collect();
        let mut seen = Vec::new();
        crew.for_each_in_order(
            worked.len(),
            &|i| {
                // Later indices finish first.
                std::thread::sleep(std::time::Duration::from_micros(50 * (50 - i as u64)));
                worked[i].store(true, Ordering::Relaxed);
            },
            &mut |i| {
                assert!(
                    worked[i].load(Ordering::Relaxed),
                    "{i} handed back before its work"
                );
                seen.push(i);
            },
        );
        assert_eq!(seen, (0..50).collect::<Vec<_>>());
    }

    #[test]
    fn in_order_stops_at_a_panic_and_resumes_it_after_the_rest_finish() {
        let crew = Crew::get(3).unwrap();
        let done = AtomicUsize::new(0);
        let mut seen = Vec::new();
        let result = catch_unwind(AssertUnwindSafe(|| {
            crew.for_each_in_order(
                8,
                &|i| {
                    assert_ne!(i, 3, "strip 3 fails");
                    done.fetch_add(1, Ordering::Relaxed);
                },
                &mut |i| seen.push(i),
            );
        }));
        assert!(result.is_err());
        assert_eq!(done.load(Ordering::Relaxed), 7);
        assert!(seen.len() <= 3 && seen.iter().copied().eq(0..seen.len()));
    }

    #[test]
    fn in_order_stops_at_a_panic_near_the_end_of_many_indices() {
        let crew = Crew::get(3).unwrap();
        for _ in 0..20 {
            let done = AtomicUsize::new(0);
            let mut seen = Vec::new();
            let result = catch_unwind(AssertUnwindSafe(|| {
                crew.for_each_in_order(
                    64,
                    &|i| {
                        std::thread::sleep(std::time::Duration::from_micros(20));
                        assert_ne!(i, 60, "strip 60 fails");
                        done.fetch_add(1, Ordering::Relaxed);
                    },
                    &mut |i| seen.push(i),
                );
            }));
            assert!(result.is_err());
            assert_eq!(done.load(Ordering::Relaxed), 63);
            assert!(seen.len() <= 60 && seen.iter().copied().eq(0..seen.len()));
        }
    }

    #[test]
    fn in_order_finishes_every_index_before_a_panic_in_ready_leaves() {
        let crew = Crew::get(3).unwrap();
        let done = AtomicUsize::new(0);
        let result = catch_unwind(AssertUnwindSafe(|| {
            crew.for_each_in_order(
                32,
                &|_| {
                    std::thread::sleep(std::time::Duration::from_micros(50));
                    done.fetch_add(1, Ordering::Relaxed);
                },
                &mut |i| assert_ne!(i, 2, "ready fails at 2"),
            );
        }));
        assert!(result.is_err());
        assert_eq!(done.load(Ordering::Relaxed), 32);
    }

    #[test]
    fn in_order_calls_from_several_threads_each_get_their_own_indices_in_order() {
        let crew = Crew::get(3).unwrap();
        std::thread::scope(|scope| {
            for t in 0..4 {
                let crew = crew.clone();
                scope.spawn(move || {
                    for round in 0..100 {
                        let worked: Vec<AtomicUsize> =
                            (0..64).map(|_| AtomicUsize::new(0)).collect();
                        let mut seen = Vec::new();
                        crew.for_each_in_order(
                            worked.len(),
                            &|i| {
                                if (i + t + round) % 7 == 0 {
                                    std::thread::sleep(std::time::Duration::from_micros(30));
                                }
                                worked[i].fetch_add(1, Ordering::Relaxed);
                            },
                            &mut |i| {
                                assert_eq!(worked[i].load(Ordering::Relaxed), 1);
                                seen.push(i);
                            },
                        );
                        assert_eq!(seen, (0..64).collect::<Vec<_>>());
                        assert!(worked.iter().all(|w| w.load(Ordering::Relaxed) == 1));
                    }
                });
            }
        });
    }
}

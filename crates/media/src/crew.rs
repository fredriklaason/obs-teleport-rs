//! Threads that code the strips of one frame at the same time.
//!
//! A general pool does not fit: it wakes helpers one at a time as work
//! appears and spins idle threads before they sleep, which costs latency and
//! CPU at 60 frames a second. Here a call wakes as many threads as it has
//! strips, all at once; the caller codes strips too; idle threads block.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

/// One call's work: `count` indices, each claimed once.
struct Batch {
    next: AtomicUsize,
    count: usize,
    /// The caller's closure. Valid while an index is unclaimed: the caller
    /// waits for every index to finish before returning.
    work: *const (dyn Fn(usize) + Sync + 'static),
    /// Indices finished, and the first panic.
    finished: Mutex<(usize, Option<Box<dyn Any + Send>>)>,
    all_finished: Condvar,
}

// SAFETY: `work` points to a `Sync` closure that outlives every call made
// through it (see the field); everything else is Send and Sync.
unsafe impl Send for Batch {}
unsafe impl Sync for Batch {}

impl Batch {
    /// Runs indices until none are left to claim.
    fn help(&self) {
        loop {
            let index = self.next.fetch_add(1, Ordering::Relaxed);
            if index >= self.count {
                return;
            }
            // SAFETY: this index was unclaimed, so the caller is still
            // waiting and the closure is alive.
            let work = unsafe { &*self.work };
            let result = catch_unwind(AssertUnwindSafe(|| work(index)));
            let mut finished = lock(&self.finished);
            finished.0 += 1;
            if let Err(panic) = result {
                finished.1.get_or_insert(panic);
            }
            if finished.0 == self.count {
                self.all_finished.notify_all();
            }
        }
    }

    fn claimed(&self) -> bool {
        self.next.load(Ordering::Relaxed) >= self.count
    }
}

pub(crate) struct Crew {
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
    pub(crate) fn get(helpers: usize) -> Option<&'static Crew> {
        static CREW: OnceLock<Option<&'static Crew>> = OnceLock::new();
        *CREW.get_or_init(|| {
            let crew: &'static Crew = Box::leak(Box::new(Crew {
                queue: Mutex::new(VecDeque::new()),
                work_ready: Condvar::new(),
                helpers: AtomicUsize::new(0),
            }));
            for i in 0..helpers {
                let spawned = std::thread::Builder::new()
                    .name(format!("teleport-jpeg-{i}"))
                    .spawn(move || crew.serve());
                if spawned.is_ok() {
                    crew.helpers.fetch_add(1, Ordering::Relaxed);
                }
            }
            (crew.helpers.load(Ordering::Relaxed) > 0).then_some(crew)
        })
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
        // SAFETY: only the lifetime is erased. This function does not return
        // until every index has finished, and no index can be claimed after
        // that (see `Batch::work`).
        let work: &(dyn Fn(usize) + Sync + 'static) = unsafe { std::mem::transmute(work) };
        let batch = Arc::new(Batch {
            next: AtomicUsize::new(0),
            count,
            work,
            finished: Mutex::new((0, None)),
            all_finished: Condvar::new(),
        });
        if count > 1 {
            lock(&self.queue).push_back(batch.clone());
            for _ in 1..count.min(self.helpers() + 1) {
                self.work_ready.notify_one();
            }
        }
        batch.help();
        let mut finished = lock(&batch.finished);
        while finished.0 < count {
            finished = batch
                .all_finished
                .wait(finished)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if let Some(panic) = finished.1.take() {
            drop(finished);
            resume_unwind(panic);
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
}

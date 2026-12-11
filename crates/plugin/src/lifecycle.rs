//! A per-instance thread that starts and stops engines.
//!
//! OBS calls `update` of sources with video on its graphics thread, where a
//! join (up to a second while a receiver is connecting) or a port bind would
//! drop frames. Instances hand those swaps to this thread instead; dropping
//! it finishes the queued swaps and joins (docs/DESIGN.md §9).

use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

type Task = Box<dyn FnOnce() + Send>;

/// How long `run_latest` waits for edits to stop: OBS's own pause before it
/// records a property change.
const SETTLE: Duration = Duration::from_millis(500);

/// The task `run_latest` will run once edits settle.
struct Latest {
    task: Option<Task>,
    changed: Instant,
    closing: bool,
}

pub struct Lifecycle {
    tasks: Option<mpsc::Sender<Task>>,
    thread: Option<JoinHandle<()>>,
    latest: Arc<(Mutex<Latest>, Condvar)>,
}

impl Lifecycle {
    pub fn new() -> Lifecycle {
        let latest = Arc::new((
            Mutex::new(Latest {
                task: None,
                changed: Instant::now(),
                closing: false,
            }),
            Condvar::new(),
        ));
        let (tasks, queue) = mpsc::channel::<Task>();
        let thread = std::thread::Builder::new()
            .name("teleport-lifecycle".into())
            .spawn(move || {
                for task in queue {
                    // A panicking task must not end the thread: later tasks
                    // would then run inline, on OBS's graphics thread.
                    obs::guard("lifecycle task", (), task);
                }
            });
        match thread {
            Ok(thread) => Lifecycle {
                tasks: Some(tasks),
                thread: Some(thread),
                latest,
            },
            Err(e) => {
                log::warn!("no lifecycle thread ({e}); starting engines inline");
                Lifecycle {
                    tasks: None,
                    thread: None,
                    latest,
                }
            }
        }
    }

    /// Runs `task` after every task queued before it.
    pub fn run(&self, task: impl FnOnce() + Send + 'static) {
        match &self.tasks {
            Some(tasks) => {
                if let Err(mpsc::SendError(task)) = tasks.send(Box::new(task)) {
                    obs::guard("lifecycle task", (), task);
                }
            }
            None => obs::guard("lifecycle task", (), task),
        }
    }

    /// Runs `task` once no newer `run_latest` has come for `SETTLE`, and
    /// drops it if a newer one comes first. A filter's properties apply on
    /// every keystroke and slider step; this restarts its sender once.
    /// Dropping the lifecycle drops a task still waiting.
    pub fn run_latest(&self, task: impl FnOnce() + Send + 'static) {
        if self.tasks.is_none() {
            // Waiting inline would stall OBS's graphics thread.
            return obs::guard("lifecycle task", (), task);
        }
        let (lock, wake) = &*self.latest;
        let mut latest = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let waiting = latest.task.replace(Box::new(task)).is_some();
        latest.changed = Instant::now();
        drop(latest);
        wake.notify_all();
        if waiting {
            // The queued wait below runs the task just stored.
            return;
        }
        let shared = self.latest.clone();
        self.run(move || {
            let (lock, wake) = &*shared;
            let mut latest = lock.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if latest.closing {
                    latest.task = None;
                    return;
                }
                let settled = latest.changed + SETTLE;
                let now = Instant::now();
                if now >= settled {
                    break;
                }
                latest = wake
                    .wait_timeout(latest, settled - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            let task = latest.task.take();
            drop(latest);
            if let Some(task) = task {
                task();
            }
        });
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        let (lock, wake) = &*self.latest;
        lock.lock().unwrap_or_else(PoisonError::into_inner).closing = true;
        wake.notify_all();
        self.tasks.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_burst_of_edits_runs_only_the_last_once_they_settle() {
        let lifecycle = Lifecycle::new();
        let runs = Arc::new(Mutex::new(Vec::new()));
        for n in 0..5 {
            let runs = runs.clone();
            lifecycle.run_latest(move || runs.lock().unwrap().push(n));
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(SETTLE * 2);
        assert_eq!(*runs.lock().unwrap(), [4]);

        let more = runs.clone();
        lifecycle.run_latest(move || more.lock().unwrap().push(5));
        drop(lifecycle);
        assert_eq!(*runs.lock().unwrap(), [4], "dropping skips a waiting edit");
    }

    #[test]
    fn dropping_does_not_wait_out_the_pause() {
        let lifecycle = Lifecycle::new();
        let ran = Arc::new(AtomicUsize::new(0));
        let counted = ran.clone();
        lifecycle.run_latest(move || {
            counted.fetch_add(1, Ordering::Relaxed);
        });
        let started = Instant::now();
        drop(lifecycle);
        assert!(started.elapsed() < SETTLE / 2);
        assert_eq!(ran.load(Ordering::Relaxed), 0);
    }
}

//! A per-instance thread that starts and stops engines.
//!
//! OBS calls `update` of sources with video on its graphics thread, where a
//! join (up to a second while a receiver is connecting) or a port bind would
//! drop frames. Instances hand those swaps to this thread instead; dropping
//! it finishes the queued swaps and joins (docs/DESIGN.md §9).

use std::sync::mpsc;
use std::thread::JoinHandle;

type Task = Box<dyn FnOnce() + Send>;

pub struct Lifecycle {
    tasks: Option<mpsc::Sender<Task>>,
    thread: Option<JoinHandle<()>>,
}

impl Lifecycle {
    pub fn new() -> Lifecycle {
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
            },
            Err(e) => {
                log::warn!("no lifecycle thread ({e}); starting engines inline");
                Lifecycle {
                    tasks: None,
                    thread: None,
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
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        self.tasks.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

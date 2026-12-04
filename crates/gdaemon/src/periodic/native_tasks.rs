//! A lease's native group tasks, each run on the blocking pool of a multi-thread runtime so
//! neither its poll nor its drop can hold a runtime worker (B3, T1). A task is cancelled cooperatively: its blocking thread
//! drops the future there, and the task's own completion handle stays owned until that thread
//! returns, so a join proves the future's poll and drop both finished.

use std::future::Future;

use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::watch;
use tokio::task::JoinHandle;

struct NativeTask {
    /// The task's group name, for the stop's warn line.
    name: String,
    /// The blocking thread that polls the task's future and drops it.
    handle: JoinHandle<()>,
}

/// The native tasks of one lease. Dropping the set cancels every task.
pub(super) struct NativeTasks {
    cancel: watch::Sender<bool>,
    tasks: Vec<NativeTask>,
}

impl NativeTasks {
    pub(super) fn new() -> Self {
        Self {
            cancel: watch::channel(false).0,
            tasks: Vec::new(),
        }
    }

    /// Runs `task` for the group `name` on the blocking pool, inside this runtime's context.
    ///
    /// A current-thread runtime runs it as an ordinary task instead, with the same cancellation
    /// and completion handle. The T1 guarantee that a stuck poll or drop holds no runtime worker
    /// therefore rests on the daemon's runtime being multi-thread. The current-thread flavor is
    /// the one a paused test clock needs, and that clock never advances while a blocking-pool
    /// task runs, so a native waiting on a timer there would freeze it.
    pub(super) fn spawn(&mut self, name: String, task: impl Future<Output = ()> + Send + 'static) {
        let runtime = Handle::current();
        let mut cancel = self.cancel.subscribe();
        // A dropped set cancels as well. The guard `wait_for` returns holds the watch's read
        // lock, so it is dropped here, before the select drops `task`: a drop that blocks must
        // not hold that lock, or the set's next cancel blocks its caller's thread with it.
        let cancelled = async move {
            let _ = cancel.wait_for(|cancelled| *cancelled).await;
        };
        let run = async move {
            tokio::select! {
                () = task => {}
                () = cancelled => {}
            }
        };
        let handle = match runtime.runtime_flavor() {
            RuntimeFlavor::CurrentThread => tokio::spawn(run),
            _ => tokio::task::spawn_blocking(move || runtime.block_on(run)),
        };
        self.tasks.push(NativeTask { name, handle });
    }

    /// Joins every task until each has finished. Cancellation-safe: a task not yet finished
    /// stays owned when the join is dropped.
    pub(super) async fn join(&mut self) {
        while let Some(task) = self.tasks.last_mut() {
            let _ = (&mut task.handle).await;
            self.tasks.pop();
        }
    }

    /// The names of the tasks still running, sorted.
    pub(super) fn running(&mut self) -> Vec<String> {
        self.tasks.retain(|task| !task.handle.is_finished());
        let mut names: Vec<String> = self.tasks.iter().map(|task| task.name.clone()).collect();
        names.sort_unstable();
        names
    }

    /// Tells every task's thread to drop its future.
    pub(super) fn cancel(&self) {
        self.cancel.send_replace(true);
    }
}

impl Drop for NativeTasks {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
    use std::time::Duration;

    /// A gate a drop blocks its thread on until the test opens it.
    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        opened: Condvar,
    }

    impl Gate {
        fn block(&self) {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            while !*open {
                open = self
                    .opened
                    .wait(open)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }

        fn open(&self) {
            *self.open.lock().unwrap_or_else(PoisonError::into_inner) = true;
            self.opened.notify_all();
        }
    }

    /// Reports that its drop started, then blocks it on the gate.
    struct BlockingDrop {
        entered: mpsc::Sender<()>,
        gate: Arc<Gate>,
    }

    impl Drop for BlockingDrop {
        fn drop(&mut self) {
            let _ = self.entered.send(());
            self.gate.block();
        }
    }

    /// Opens the gate when the test ends, however it ends.
    struct OpenOnDrop(Arc<Gate>);

    impl Drop for OpenOnDrop {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_task_whose_drop_blocks_does_not_block_a_later_cancel() {
        let gate = Arc::new(Gate::default());
        let _open = OpenOnDrop(Arc::clone(&gate));
        let (entered, drop_started) = mpsc::channel();
        let held = BlockingDrop {
            entered,
            gate: Arc::clone(&gate),
        };
        let mut tasks = NativeTasks::new();
        tasks.spawn("held".to_owned(), async move {
            let _held = held;
            std::future::pending::<()>().await;
        });
        tasks.cancel();
        drop_started
            .recv_timeout(Duration::from_secs(5))
            .expect("the cancelled task's drop started");
        // The set's drop cancels again while that drop is held: it must return.
        let (dropped, set_dropped) = mpsc::channel();
        std::thread::spawn(move || {
            drop(tasks);
            let _ = dropped.send(());
        });
        let returned = set_dropped.recv_timeout(Duration::from_secs(2)).is_ok();
        gate.open();
        assert!(
            returned,
            "dropping the set while a cancelled task's drop is held returns at once"
        );
    }
}

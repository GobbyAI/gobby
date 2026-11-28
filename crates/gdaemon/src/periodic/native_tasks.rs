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
        let run = async move {
            tokio::select! {
                () = task => {}
                // A dropped set cancels as well.
                _ = cancel.wait_for(|cancelled| *cancelled) => {}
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

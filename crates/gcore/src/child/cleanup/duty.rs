//! Own the launched child tree and keep the stop and reap duty until it is settled.

use std::process::ExitStatus;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::oneshot;

use crate::child::platform::OneShot;
use crate::child::run::{Cleanup, StopLadder};

/// The owned tree of a launched run. Until it is released or stopped, dropping it moves the
/// stop ladder to a detached thread that keeps the reap duty past any budget.
pub(in crate::child) struct Duty {
    tree: Option<OneShot>,
    ladder: StopLadder,
}

impl Duty {
    pub(in crate::child) fn new(tree: OneShot, ladder: StopLadder) -> Self {
        Self {
            tree: Some(tree),
            ladder,
        }
    }

    /// Resolves when the leader exits; the leader stays waitable.
    pub(in crate::child) fn exit_watch(&self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        if let Some(waiter) = self.tree.as_ref().map(OneShot::exit_waiter) {
            let _ = std::thread::Builder::new()
                .name("child-exit".into())
                .spawn(move || {
                    if waiter.wait() {
                        let _ = sender.send(());
                    }
                });
        }
        receiver
    }

    /// Settle the exited leader and report its status. A `leader_only` return reaps the leader
    /// and leaves its tree unsignalled. Otherwise the ladder stops whatever of the tree outlived
    /// the leader, before the reap, so the leader still holds its group.
    pub(in crate::child) async fn settle(
        &mut self,
        leader_only: bool,
    ) -> (Option<ExitStatus>, Cleanup) {
        if !leader_only {
            return self.halt().await;
        }
        let Some(mut tree) = self.tree.take() else {
            return (None, Cleanup::Unconfirmed);
        };
        (tree.reap(), Cleanup::LeaderOnly)
    }

    /// Run the ladder on its own thread. A dropped caller leaves that thread running.
    pub(in crate::child) async fn stop(&mut self) -> Cleanup {
        self.halt().await.1
    }

    #[cfg(unix)]
    pub(in crate::child) async fn terminate_and_wait(&mut self) -> (Option<ExitStatus>, Cleanup) {
        let Some(tree) = self.tree.take() else {
            return (None, Cleanup::Unconfirmed);
        };
        match tokio::task::spawn_blocking(move || tree.terminate_and_wait()).await {
            Ok(Some(status)) => (Some(status), Cleanup::LeaderOnly),
            _ => (None, Cleanup::Unconfirmed),
        }
    }

    async fn halt(&mut self) -> (Option<ExitStatus>, Cleanup) {
        let Some(tree) = self.tree.take() else {
            return (None, Cleanup::Unconfirmed);
        };
        let (sender, receiver) = oneshot::channel();
        dispose(tree, self.ladder, Some(sender));
        receiver.await.unwrap_or((None, Cleanup::Unconfirmed))
    }
}

impl Drop for Duty {
    fn drop(&mut self) {
        if let Some(tree) = self.tree.take() {
            dispose(tree, self.ladder, None);
        }
    }
}

/// What a stop reports: the leader's status once reaped, and whether the budget confirmed it.
type Stopped = (Option<ExitStatus>, Cleanup);

/// Stop `tree` on a detached thread, report the leader's status and whether the budget confirmed
/// the stop, and keep reaping after an overrun. If no thread can start, the caller's thread does
/// the work.
fn dispose(tree: OneShot, ladder: StopLadder, report: Option<oneshot::Sender<Stopped>>) {
    let slot = Arc::new(Mutex::new(Some((tree, report))));
    let worker = Arc::clone(&slot);
    let started = std::thread::Builder::new()
        .name("child-cleanup".into())
        .spawn(move || dispose_now(&worker, ladder));
    if started.is_err() {
        dispose_now(&slot, ladder);
    }
}

type Pending = Mutex<Option<(OneShot, Option<oneshot::Sender<Stopped>>)>>;

fn dispose_now(slot: &Pending, ladder: StopLadder) {
    let taken = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some((mut tree, report)) = taken else {
        return;
    };
    let confirmed = tree.stop(ladder);
    if let Some(report) = report {
        let cleanup = if confirmed {
            Cleanup::Confirmed
        } else {
            Cleanup::Unconfirmed
        };
        let _ = report.send((tree.reap(), cleanup));
    }
    if !confirmed {
        tree.finish();
    }
}

//! Test support: a gate that parks an edit settlement at one point, so a test can change what
//! the settlement reads next with nothing of it in flight.
//!
//! Only code on the task that [`while_parked`] runs, at the armed point, takes the gate, and
//! only once. The gate never waits on a test that is gone: its end releases the gate.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::oneshot;

/// Where a settlement parks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Point {
    /// A file mutation, before reading Git history for attribution.
    HistoryRead,
    /// A shell scan, after Git status and before scheduling fingerprints.
    #[cfg(unix)]
    ShellStatusScanned,
    /// A shell settlement, after its scan of the checkout and before its transaction.
    Scanned,
    /// After a settlement whose claim budget ran out has rolled back, before its rerun.
    Rerun,
}

struct Permit {
    parked: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

#[derive(Clone)]
struct Gate {
    point: Point,
    permit: Arc<Mutex<Option<Permit>>>,
}

tokio::task_local! {
    static GATE: Gate;
}

/// Parks once at `point` when this task's gate is armed for it.
pub(crate) async fn at(point: Point) {
    let permit = GATE
        .try_with(|gate| {
            (gate.point == point).then(|| {
                gate.permit
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
            })
        })
        .ok()
        .flatten()
        .flatten();
    if let Some(Permit { parked, release }) = permit {
        let _ = parked.send(());
        let _ = release.await;
    }
}

/// Runs `body` with a gate armed at `point`, and runs `during` while `body` is parked there.
/// Answers whether `body` parked, and its output. `during` runs only if it did.
pub(crate) async fn while_parked<T>(
    point: Point,
    body: impl Future<Output = T>,
    during: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<(bool, T)> {
    let (parked_tx, parked) = oneshot::channel();
    let (release, release_rx) = oneshot::channel::<()>();
    let gate = Gate {
        point,
        permit: Arc::new(Mutex::new(Some(Permit {
            parked: parked_tx,
            release: release_rx,
        }))),
    };
    let drive = async {
        let reached = parked.await.is_ok();
        let done = if reached { during.await } else { Ok(()) };
        drop(release);
        done.map(|()| reached)
    };
    let (output, reached) = tokio::join!(GATE.scope(gate, body), drive);
    Ok((reached?, output))
}

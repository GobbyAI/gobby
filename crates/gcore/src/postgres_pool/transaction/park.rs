//! Test support: a gate that parks a [`BoundedScope`](super::BoundedScope) query after one of its
//! round trips, so a test can spend the scope's deadline at that point with nothing in flight.
//!
//! A test arms a gate and runs the code under test inside [`scope`]. Only a query on that task,
//! at the armed phase, can take the gate, and only once. The gate never waits on a dropped test:
//! a dropped [`Handle`] releases it.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::oneshot;

/// The round trip after which a query parks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The read of the timeouts in force, sent before a scope's first query.
    Save,
    /// The bounds and `Parse` sent ahead of each query.
    Prepare,
}

struct Permit {
    parked: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// The armed side, lent to the code under test through [`scope`].
#[derive(Clone)]
pub struct Gate {
    phase: Phase,
    permit: Arc<Mutex<Option<Permit>>>,
}

/// The test's side of a gate.
pub struct Handle {
    /// Resolves once a query has parked at the gate.
    pub parked: oneshot::Receiver<()>,
    /// Sending, or dropping, lets the parked query go on.
    pub release: oneshot::Sender<()>,
}

/// A gate for one query at `phase`, and the test's handle on it.
pub fn arm(phase: Phase) -> (Gate, Handle) {
    let (parked_tx, parked) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let permit = Permit {
        parked: parked_tx,
        release: release_rx,
    };
    (
        Gate {
            phase,
            permit: Arc::new(Mutex::new(Some(permit))),
        },
        Handle { parked, release },
    )
}

tokio::task_local! {
    static GATE: Gate;
}

/// Runs `body` with `gate` armed for the queries it makes on this task.
pub async fn scope<F: Future>(gate: Gate, body: F) -> F::Output {
    GATE.scope(gate, body).await
}

/// Parks once at `phase` when this task's gate is armed for it.
pub(super) async fn at(phase: Phase) {
    let permit = GATE
        .try_with(|gate| {
            (gate.phase == phase).then(|| {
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

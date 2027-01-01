//! Test rendezvous for observing a clone merge immediately before write admission.

use std::cell::RefCell;
use std::future::Future;
use std::time::Duration;
use tokio::sync::oneshot;

const WAIT: Duration = Duration::from_secs(15);

pub use gobby_core::git_child::inherit_mutation_locks;

pub async fn hold_target_lock(
    home: &std::path::Path,
    checkout: &std::path::Path,
) -> anyhow::Result<std::fs::File> {
    let checkout = gobby_source::checkout_guard::GuardedCheckout::open(checkout, WAIT)
        .await
        .map_err(|error| anyhow::anyhow!("test checkout: {error:?}"))?;
    let identity = checkout
        .repository_id()
        .await
        .map_err(|error| anyhow::anyhow!("test repository identity: {error:?}"))?;
    crate::checkout_locks::target(home, identity)?
        .ok_or_else(|| anyhow::anyhow!("test target lock is already held"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    Fetch,
    Merge,
    ImportSyncedSource,
    Restore,
    DeleteTemporaryRef,
    Settle,
    WorktreeMerge,
    WorktreeBeforeFastForward,
}

pub struct Gate {
    effect: Effect,
    admitted: Option<oneshot::Sender<()>>,
    reached: oneshot::Sender<Effect>,
    release: oneshot::Receiver<()>,
}

pub struct Observer {
    pub admitted: oneshot::Receiver<()>,
    pub reached: oneshot::Receiver<Effect>,
    pub release: oneshot::Sender<()>,
}

tokio::task_local! {
    static GATE: RefCell<Option<Gate>>;
}

pub fn arm(effect: Effect) -> (Gate, Observer) {
    let (admitted, admission) = oneshot::channel();
    let (reached, observed) = oneshot::channel();
    let (release, released) = oneshot::channel();
    (
        Gate {
            effect,
            admitted: Some(admitted),
            reached,
            release: released,
        },
        Observer {
            admitted: admission,
            reached: observed,
            release,
        },
    )
}

impl Gate {
    pub async fn scope<F: Future>(self, work: F) -> F::Output {
        GATE.scope(RefCell::new(Some(self)), work).await
    }
}

/// Report completion of the operation's initial, real persisted-authority check.
pub fn admitted() {
    let signal = GATE
        .try_with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .and_then(|gate| gate.admitted.take())
        })
        .ok()
        .flatten();
    if let Some(signal) = signal {
        signal
            .send(())
            .expect("observe initial clone merge admission");
    }
}

/// Called directly before the corresponding real authority check.
pub async fn before(effect: Effect) {
    let gate = GATE
        .try_with(|slot| {
            let mut gate = slot.borrow_mut();
            if gate.as_ref().is_some_and(|gate| gate.effect == effect) {
                gate.take()
            } else {
                None
            }
        })
        .ok()
        .flatten();
    if let Some(gate) = gate {
        assert!(
            gate.admitted.is_none(),
            "effect entered before initial admission"
        );
        gate.reached
            .send(effect)
            .expect("observe clone merge boundary");
        tokio::time::timeout(WAIT, gate.release)
            .await
            .expect("release clone merge boundary before timeout")
            .expect("release clone merge boundary explicitly");
    }
}

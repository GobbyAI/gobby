//! Test rendezvous for observing a clone merge immediately before write admission.

use std::cell::RefCell;
use std::future::Future;
use std::time::Duration;
use tokio::sync::oneshot;

const WAIT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    Fetch,
    Merge,
    DeleteTemporaryRef,
    Settle,
}

pub struct Gate {
    effect: Effect,
    reached: oneshot::Sender<Effect>,
    release: oneshot::Receiver<()>,
}

pub struct Observer {
    pub reached: oneshot::Receiver<Effect>,
    pub release: oneshot::Sender<()>,
}

tokio::task_local! {
    static GATE: RefCell<Option<Gate>>;
}

pub fn arm(effect: Effect) -> (Gate, Observer) {
    let (reached, observed) = oneshot::channel();
    let (release, released) = oneshot::channel();
    (
        Gate {
            effect,
            reached,
            release: released,
        },
        Observer {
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
        gate.reached
            .send(effect)
            .expect("observe clone merge boundary");
        tokio::time::timeout(WAIT, gate.release)
            .await
            .expect("release clone merge boundary before timeout")
            .expect("release clone merge boundary explicitly");
    }
}

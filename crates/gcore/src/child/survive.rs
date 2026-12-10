//! A survivable owned child: the provider runs in this process's own containment (on Unix its
//! own session, on Windows a job without kill-on-close) with no watchdog, so it outlives its
//! owner's death. While armed, a duty thread settles the tree when the provider exits, when it is
//! asked to stop, or when its handle is dropped. Detaching hands the tree over: from then on the
//! duty only reaps the direct child when it exits, for as long as this process lives.

use std::process::ExitStatus;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use tokio::sync::watch;

use super::owned::Pipes;
use super::platform::OneShot;
use super::run::{ChildError, ChildSpec, StopLadder};

/// How often an armed duty checks whether the provider has exited.
const SURVEY: Duration = Duration::from_secs(1);

/// What the handle asks of its duty.
enum Ask {
    Stop(StopLadder),
    Detach,
}

/// The tree's state, published by its duty.
#[derive(Clone, Copy)]
enum State {
    Running,
    /// The stop could not confirm the tree gone within its budgets; the duty keeps forcing it.
    Unconfirmed,
    /// The tree is gone: the provider's status when it was reaped, and whether the stop that
    /// settled it was confirmed within its budgets.
    Settled {
        status: Option<ExitStatus>,
        confirmed: bool,
    },
}

/// An armed survivable tree: the line to its duty and the state the duty publishes.
pub(super) struct Survivable {
    asks: mpsc::Sender<Ask>,
    state: watch::Receiver<State>,
    provider: Option<u32>,
    asked: bool,
}

impl Survivable {
    pub(super) fn launch(spec: ChildSpec<'_>) -> Result<(Self, Pipes), ChildError> {
        let ladder = spec.ladder;
        let (tree, pipes) = OneShot::survivable(spec)?;
        let provider = u32::try_from(tree.pid()).ok();
        let (asks, inbox) = mpsc::channel();
        let (publish, state) = watch::channel(State::Running);
        let (hand, handed) = mpsc::channel::<OneShot>();
        let duty = move || {
            if let Ok(tree) = handed.recv() {
                serve(tree, ladder, &inbox, &publish);
            }
        };
        if std::thread::Builder::new()
            .name("child-reap".into())
            .spawn(duty)
            .is_err()
        {
            // No duty can own the tree, so it is settled here and the launch fails.
            let mut tree = tree;
            if !tree.stop(StopLadder::immediate_force(SURVEY)) {
                tree.finish();
            }
            return Err(ChildError::LaunchFailed);
        }
        // The thread holds the receiver until it takes the tree, so this send cannot fail.
        let _ = hand.send(tree);
        let survivable = Self {
            asks,
            state,
            provider,
            asked: false,
        };
        Ok((survivable, pipes))
    }

    pub(super) fn provider(&self) -> Option<u32> {
        self.provider
    }

    pub(super) fn try_wait(&self) -> Result<Option<ExitStatus>, ChildError> {
        match *self.state.borrow() {
            State::Settled {
                status: Some(status),
                ..
            } => Ok(Some(status)),
            State::Settled { status: None, .. } => Err(ChildError::IoFailed),
            State::Running | State::Unconfirmed => Ok(None),
        }
    }

    pub(super) async fn wait(&mut self) -> Result<ExitStatus, ChildError> {
        let settled = self
            .state
            .wait_for(|state| matches!(state, State::Settled { .. }))
            .await
            .map(|state| *state);
        match settled {
            Ok(State::Settled {
                status: Some(status),
                ..
            }) => Ok(status),
            _ => Err(ChildError::IoFailed),
        }
    }

    /// Cancel-safe: the request goes to the duty once, and every call awaits its outcome; its
    /// ladder is the first call's.
    pub(super) async fn stop(&mut self, ladder: StopLadder) -> Result<(), ChildError> {
        if !self.asked {
            self.asked = true;
            // A duty that has already settled the tree has dropped its inbox.
            let _ = self.asks.send(Ask::Stop(ladder));
        }
        let outcome = self
            .state
            .wait_for(|state| !matches!(state, State::Running))
            .await
            .map(|state| *state);
        match outcome {
            Ok(State::Settled {
                confirmed: true, ..
            }) => Ok(()),
            Ok(State::Unconfirmed | State::Settled { .. }) => Err(ChildError::CleanupFailed),
            _ => Err(ChildError::IoFailed),
        }
    }

    /// Hands the tree over: it outlives this handle, and the duty only reaps the direct child.
    /// Refused with [`ChildError::InvalidSpec`] once a stop has been asked, even by a call that
    /// was dropped, because the duty acts on that stop before it could read the hand-over.
    pub(super) fn detach(self) -> Result<(), ChildError> {
        if self.asked {
            return Err(ChildError::InvalidSpec);
        }
        let _ = self.asks.send(Ask::Detach);
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use crate::child::{ChildError, ChildSpec, OwnedChild, OwnerLoss, StopLadder};

    #[tokio::test]
    async fn detach_after_a_cancelled_stop_is_refused() {
        let cwd = std::env::temp_dir();
        let spec = ChildSpec::new("/bin/sleep", &cwd).args(["30"]);
        let mut child = OwnedChild::spawn(spec, OwnerLoss::Survive)
            .await
            .expect("a survivable sleep launches");
        let ladder = StopLadder::immediate_force(Duration::from_secs(1));
        // One poll queues the stop; the timeout then drops the call.
        let _ = tokio::time::timeout(Duration::ZERO, child.stop(ladder)).await;
        assert_eq!(
            child.detach(),
            Err(ChildError::InvalidSpec),
            "a detach after a cancelled stop reported a hand-over the duty never makes"
        );
    }
}

/// The duty: survey the armed tree until it exits, is asked to stop or is detached, or its
/// handle goes away; then settle it with the ladder in force and publish the outcome.
fn serve(
    mut tree: OneShot,
    mut ladder: StopLadder,
    inbox: &mpsc::Receiver<Ask>,
    publish: &watch::Sender<State>,
) {
    loop {
        match inbox.recv_timeout(SURVEY) {
            Ok(Ask::Stop(asked)) => {
                ladder = asked;
                break;
            }
            Ok(Ask::Detach) => {
                tree.release();
                return;
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) if tree.survey() => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    let confirmed = tree.stop(ladder);
    let status = if confirmed {
        tree.reap()
    } else {
        publish.send_replace(State::Unconfirmed);
        tree.finish()
    };
    publish.send_replace(State::Settled { status, confirmed });
}

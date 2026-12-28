use std::future::Future;

use tokio::sync::watch;
use tokio::task::JoinHandle;

/// A permanent cancellation signal for a provider session. Stop can signal it
/// before taking the state lock held by the operation that owns a new child.
#[derive(Clone)]
pub(super) struct ConnectCancel(watch::Sender<bool>);

impl ConnectCancel {
    pub(super) fn new() -> Self {
        Self(watch::channel(false).0)
    }

    pub(super) fn cancel(&self) {
        self.0.send_replace(true);
    }

    pub(super) fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    pub(super) async fn cancelled(&self) {
        let _ = self.0.subscribe().wait_for(|cancelled| *cancelled).await;
    }
}

/// The provider keeps the join handle in its session slot. Dropping a wait on
/// `join` leaves the original task in place for Stop to join or retry.
#[derive(Default)]
pub(super) enum ConnectTask<T> {
    #[default]
    Vacant,
    Running(JoinHandle<T>),
    Unconfirmed,
}

impl<T: Send + 'static> ConnectTask<T> {
    pub(super) fn is_vacant(&self) -> bool {
        matches!(self, Self::Vacant)
    }

    pub(super) fn spawn(&mut self, future: impl Future<Output = T> + Send + 'static) -> bool {
        if !self.is_vacant() {
            return false;
        }
        *self = Self::Running(tokio::spawn(future));
        true
    }

    pub(super) async fn join(&mut self) -> Result<Option<T>, ()> {
        let task = match self {
            Self::Vacant => return Ok(None),
            Self::Unconfirmed => return Err(()),
            Self::Running(task) => task,
        };
        match task.await {
            Ok(value) => {
                *self = Self::Vacant;
                Ok(Some(value))
            }
            Err(_) => {
                *self = Self::Unconfirmed;
                Err(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    #[tokio::test]
    async fn cancel_wakes_the_owned_task_and_join_confirms_completion() -> anyhow::Result<()> {
        let cancel = ConnectCancel::new();
        let observer = cancel.clone();
        let (watching, ready) = oneshot::channel();
        let mut task = ConnectTask::default();
        assert!(task.spawn(async move {
            let _ = watching.send(());
            observer.cancelled().await;
            observer.is_cancelled()
        }));
        assert!(!task.spawn(async { false }));
        timeout(Duration::from_secs(2), ready).await??;
        cancel.cancel();
        assert_eq!(
            timeout(Duration::from_secs(2), task.join()).await?,
            Ok(Some(true))
        );
        assert_eq!(task.join().await, Ok(None));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_join_retains_the_task_and_its_late_success() {
        let (release, waiting) = oneshot::channel();
        let mut task = ConnectTask::default();
        assert!(task.spawn(async move { waiting.await.expect("release late success") }));
        assert!(timeout(Duration::from_secs(1), task.join()).await.is_err());
        assert!(!task.spawn(async { 2 }));
        assert!(release.send(1).is_ok());
        assert_eq!(task.join().await, Ok(Some(1)));
    }

    #[tokio::test]
    async fn a_panicked_connect_remains_unconfirmed() {
        let mut task = ConnectTask::<()>::default();
        assert!(task.spawn(async { panic!("fixture connect panic") }));
        assert_eq!(task.join().await, Err(()));
        assert_eq!(task.join().await, Err(()));
        assert!(!task.spawn(async {}));
    }
}

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as Snapshot, PoisonError};
use std::time::Duration;

use futures_util::{StreamExt, stream};
use gobby_core::route_family::BoxFut;
use tokio::sync::{Mutex, Notify, OwnedRwLockReadGuard, RwLock};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{EngineError, SpeechEngine, SpeechStream};

// Python's first failure waits 30 × 2 seconds, with a 600-second ceiling.
pub(crate) const FIRST_RETRY: Duration = Duration::from_secs(60);
pub(crate) const MAX_RETRY: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Default)]
enum Readiness {
    #[default]
    Unchecked,
    Ready,
    Failed {
        error: EngineError,
        retry_at: Instant,
        next_delay: Duration,
    },
}

/// Leases the selected engine through data delivery, including non-web replies.
pub(crate) struct SharedSpeech {
    engine: Arc<dyn SpeechEngine>,
    activity: Arc<RwLock<()>>,
    released: Arc<Notify>,
    transition: Mutex<()>,
    ready_check: Mutex<()>,
    readiness: Snapshot<Readiness>,
    closed: AtomicBool,
}

struct SpeechLease {
    guard: Option<OwnedRwLockReadGuard<()>>,
    released: Arc<Notify>,
}

impl Drop for SpeechLease {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.released.notify_waiters();
    }
}

impl SharedSpeech {
    pub(crate) fn new(engine: Arc<dyn SpeechEngine>) -> Self {
        Self {
            engine,
            activity: Arc::default(),
            released: Arc::default(),
            transition: Mutex::default(),
            ready_check: Mutex::default(),
            readiness: Snapshot::default(),
            closed: AtomicBool::default(),
        }
    }

    async fn lease(&self) -> Result<SpeechLease, EngineError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(EngineError::Unavailable);
        }
        let lease = SpeechLease {
            guard: Some(Arc::clone(&self.activity).read_owned().await),
            released: Arc::clone(&self.released),
        };
        if self.closed.load(Ordering::Acquire) {
            return Err(EngineError::Unavailable);
        }
        Ok(lease)
    }

    fn readiness(&self) -> Readiness {
        *self
            .readiness
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn set_readiness(&self, value: Readiness) {
        *self
            .readiness
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = value;
    }
}

impl SpeechEngine for SharedSpeech {
    fn started_on_demand(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && self.engine.started_on_demand()
    }

    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async {
            let _lease = self.lease().await?;
            let _check = self.ready_check.lock().await;
            if self.closed.load(Ordering::Acquire) {
                return Err(EngineError::Unavailable);
            }
            if self.engine.started_on_demand() {
                self.set_readiness(Readiness::Ready);
                return Ok(());
            }
            let delay = match self.readiness() {
                Readiness::Ready => return Ok(()),
                Readiness::Failed {
                    error, retry_at, ..
                } if Instant::now() < retry_at => return Err(error),
                Readiness::Failed { next_delay, .. } => next_delay,
                Readiness::Unchecked => FIRST_RETRY,
            };
            let result = self.engine.ready().await;
            self.set_readiness(match result {
                Ok(()) => Readiness::Ready,
                Err(error) => Readiness::Failed {
                    error,
                    retry_at: Instant::now() + delay,
                    next_delay: (delay * 2).min(MAX_RETRY),
                },
            });
            result
        })
    }

    fn readiness_retry_at(&self) -> Option<Instant> {
        match self.readiness() {
            Readiness::Failed { retry_at, .. } => Some(retry_at),
            _ => None,
        }
    }

    fn has_ready_snapshot(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && matches!(self.readiness(), Readiness::Ready)
    }

    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async move {
            let lease = self.lease().await?;
            let speech = self.engine.synthesize(text).await?;
            let stream: SpeechStream = Box::pin(stream::unfold(
                (speech, lease),
                |(mut speech, lease)| async move {
                    let chunk = speech.next().await?;
                    Some((chunk, (speech, lease)))
                },
            ));
            Ok(stream)
        })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async {
            self.closed.store(true, Ordering::Release);
            self.released.notify_waiters();
            let _transition = self.transition.lock().await;
            self.engine.close().await;
        })
    }

    fn retire_idle(&self) -> BoxFut<'_, ()> {
        Box::pin(async {
            self.retire_idle_with_cancel(&CancellationToken::new())
                .await
        })
    }

    fn retire_idle_with_cancel<'a>(&'a self, cancel: &'a CancellationToken) -> BoxFut<'a, ()> {
        Box::pin(async move {
            loop {
                let changed = self.released.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.closed.load(Ordering::Acquire) || cancel.is_cancelled() {
                    return;
                }
                // Optional eviction never queues in front of new speech readers.
                if let Ok(idle) = self.activity.try_write() {
                    let _transition = self.transition.lock().await;
                    if !self.closed.load(Ordering::Acquire) && !cancel.is_cancelled() {
                        self.engine.retire_idle().await;
                        self.set_readiness(Readiness::Unchecked);
                    }
                    drop(idle);
                    self.released.notify_waiters();
                    return;
                }
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    () = changed => {},
                }
            }
        })
    }
}

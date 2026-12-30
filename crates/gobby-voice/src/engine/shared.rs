use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::{StreamExt, stream};
use gobby_core::route_family::BoxFut;
use tokio::sync::{Mutex, Notify, OwnedRwLockReadGuard, RwLock};

use super::{EngineError, SpeechEngine, SpeechStream};

/// Leases the selected engine through data delivery, including non-web replies.
pub(crate) struct SharedSpeech {
    engine: Arc<dyn SpeechEngine>,
    activity: Arc<RwLock<()>>,
    released: Arc<Notify>,
    transition: Mutex<()>,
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
}

impl SpeechEngine for SharedSpeech {
    fn started_on_demand(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && self.engine.started_on_demand()
    }

    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async {
            let _lease = self.lease().await?;
            self.engine.ready().await
        })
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
            self.engine.unload().await;
        })
    }

    fn retire_idle(&self) -> BoxFut<'_, ()> {
        Box::pin(async {
            loop {
                let changed = self.released.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.closed.load(Ordering::Acquire) {
                    return;
                }
                // Optional eviction never queues in front of new speech readers.
                if let Ok(idle) = self.activity.try_write() {
                    let _transition = self.transition.lock().await;
                    if !self.closed.load(Ordering::Acquire) {
                        self.engine.retire_idle().await;
                    }
                    drop(idle);
                    self.released.notify_waiters();
                    return;
                }
                changed.await;
            }
        })
    }
}

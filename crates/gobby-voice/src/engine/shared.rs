use std::sync::Arc;

use futures_util::{StreamExt, stream};
use gobby_core::route_family::BoxFut;
use tokio::sync::RwLock;

use super::{EngineError, SpeechEngine, SpeechStream};

/// Leases the selected engine through data delivery, including non-web replies.
pub(crate) struct SharedSpeech {
    engine: Arc<dyn SpeechEngine>,
    activity: Arc<RwLock<()>>,
}

impl SharedSpeech {
    pub(crate) fn new(engine: Arc<dyn SpeechEngine>) -> Self {
        Self {
            engine,
            activity: Arc::default(),
        }
    }
}

impl SpeechEngine for SharedSpeech {
    fn started_on_demand(&self) -> bool {
        self.engine.started_on_demand()
    }

    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async {
            let _lease = self.activity.read().await;
            self.engine.ready().await
        })
    }

    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async move {
            let lease = Arc::clone(&self.activity).read_owned().await;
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
        self.engine.unload()
    }

    fn retire_idle(&self) -> BoxFut<'_, ()> {
        Box::pin(async {
            let _idle = self.activity.write().await;
            self.engine.retire_idle().await;
        })
    }
}

use std::sync::Arc;

use gobby_core::route_family::BoxFut;

use super::{EngineError, SpeechEngine, SpeechStream};

pub(crate) struct SharedSpeech(Arc<dyn SpeechEngine>);

impl SharedSpeech {
    pub(crate) fn new(engine: Arc<dyn SpeechEngine>) -> Self {
        Self(engine)
    }

    pub(crate) async fn retire_idle(&self) {
        self.0.unload().await;
    }
}

impl SpeechEngine for SharedSpeech {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        self.0.ready()
    }

    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        self.0.synthesize(text)
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        self.0.unload()
    }
}

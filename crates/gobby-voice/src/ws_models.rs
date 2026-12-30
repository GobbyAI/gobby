//! Model preparation and idle retirement for the native Voice WebSocket.

use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use serde_json::{Map, Value};
use tokio::sync::watch;

use crate::engine::SpeechEngine;
use crate::stt::SttEngine;

pub struct VoiceModelRuntime;

impl VoiceModelRuntime {
    pub fn new(
        _config: watch::Receiver<ConfigEpoch>,
        _stt: Option<Arc<dyn SttEngine>>,
        _speech: impl Fn(&ConfigEpoch) -> Option<Arc<dyn SpeechEngine>> + Send + Sync + 'static,
    ) -> Self {
        Self
    }

    pub fn status(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) -> Map<String, Value> {
        Map::new()
    }

    pub fn prepare(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) {}

    pub fn unload(&self) {}
}

#[cfg(test)]
mod tests;

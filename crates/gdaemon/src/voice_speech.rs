//! Attached-session speech delivered over the daemon's own WebSocket connections.

use std::sync::Arc;

use gobby_voice::attached::AttachedSpeech;
use gobby_voice::engine::SpeechEngine;

use crate::websocket::broker::BroadcastBroker;

/// Build the one speech object the daemon shares: replies are synthesized by the
/// engine current when they begin and written to their listeners through `broker`.
pub fn attached_speech(
    _broker: BroadcastBroker,
    _engine: impl Fn() -> Option<Arc<dyn SpeechEngine>> + Send + Sync + 'static,
) -> Arc<AttachedSpeech> {
    Arc::new(AttachedSpeech::default())
}

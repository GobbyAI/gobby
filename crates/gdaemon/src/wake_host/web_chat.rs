//! The web chat wake. No native web chat registry exists, so every web chat session answers as
//! Python does with no registry (`_web_chat_no_live_result`, wake_web_chat.py:63-71).

use chrono::Utc;
use gobby_agents::host::WakeEffect;
use gobby_agents::messaging::wake::WebChatWake;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// The daemon's web chat wake seam for `LiveWakeDispatcher`.
pub struct NativeWebChatWake;

impl WebChatWake for NativeWebChatWake {
    fn wake_web_chat(&self, _session: Uuid) -> BoxFut<'_, WakeEffect> {
        Box::pin(async { WakeEffect::Delivered(Utc::now()) })
    }
}

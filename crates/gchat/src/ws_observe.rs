//! Dormant claims for WebSocket session observation and continuation.

use gobby_core::family::websocket::{WsClaim, WsSchedule};

pub(crate) const fn observe_claim(message_type: &'static str) -> WsClaim {
    WsClaim {
        message_type,
        schedule: |_| WsSchedule::OnLoop,
    }
}

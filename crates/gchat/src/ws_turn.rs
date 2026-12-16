//! Dormant WebSocket claims for running and cleaning up chat turns.

use gobby_core::family::websocket::{WsClaim, WsSchedule};

pub(crate) const fn turn_claim(message_type: &'static str) -> WsClaim {
    WsClaim {
        message_type,
        schedule: |_| WsSchedule::OnLoop,
    }
}

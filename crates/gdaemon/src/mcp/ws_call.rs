//! The WebSocket message `tool_call`: one tool call of an admitted operator through the
//! shared call entry. Nothing registers this port while Python serves the message.

use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsHandlerError, WsSchedule,
};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use super::cancel::CallEntry;

/// Serves `tool_call` frames through a [`CallEntry`].
pub struct ToolCallWs {
    entry: CallEntry,
}

impl ToolCallWs {
    /// Serves frames through `entry`.
    pub fn new(entry: CallEntry) -> Self {
        Self { entry }
    }
}

impl WsClaimPort for ToolCallWs {
    fn claims(&self) -> &'static [WsClaim] {
        &[WsClaim {
            message_type: "tool_call",
            schedule: |_| WsSchedule::OnLoop,
        }]
    }

    fn handle<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _message_type: &'static str,
        _frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        let _ = &self.entry;
        Box::pin(async { Err(WsHandlerError) })
    }
}

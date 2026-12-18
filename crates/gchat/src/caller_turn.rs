//! Dormant chat turns for an admitted in-process caller without a WebSocket, such as
//! the communications backend. The caller supplies the frame sink.

use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{WsHandlerError, WsSender};

use crate::ws_heartbeat::ChatRuntime;

/// One chat turn from a caller that is not a WebSocket connection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallerTurn {
    pub conversation_id: String,
    pub request_id: String,
    pub content: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub project_id: Option<String>,
}

/// How a caller turn ended. `Finished` covers a done frame and an error frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallerTurnEnd {
    Finished,
    Interrupted,
}

impl ChatRuntime {
    /// Runs one turn and waits for it; the sink receives the web chat frames.
    pub async fn run_caller_turn(
        &self,
        _caller: &Caller,
        _turn: CallerTurn,
        _sink: Arc<dyn WsSender>,
    ) -> Result<CallerTurnEnd, WsHandlerError> {
        Ok(CallerTurnEnd::Interrupted)
    }

    /// Ends the conversation's live session; false when it has none.
    pub async fn reset_caller_conversation(
        &self,
        _caller: &Caller,
        _conversation_id: &str,
    ) -> Result<bool, String> {
        Ok(false)
    }

    /// Applies mode, agent and project before the conversation's next turn.
    pub async fn configure_caller_conversation(
        &self,
        _caller: &Caller,
        _conversation_id: &str,
        _mode: &str,
        _agent_name: &str,
        _project_id: &str,
    ) -> Result<(), String> {
        Err("Chat configuration is unavailable".into())
    }

    /// Resolves the provider and model serving the conversation, given the
    /// configured default binding.
    pub fn resolve_caller_binding(
        &self,
        _conversation_id: &str,
        _provider: Option<&str>,
        _model: Option<&str>,
        _configured: Option<(&str, Option<&str>)>,
    ) -> (String, Option<String>) {
        ("claude".into(), None)
    }
}

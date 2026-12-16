//! Dormant web-chat compaction dispatch for the Sessions handoff host.

use gobby_sessions::handoff_stage::WebChatHandoff;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{ws_heartbeat::ChatRuntime, ws_turn::TurnIdentity};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffCompaction {
    pub predecessor: TurnIdentity,
    pub session_id: Uuid,
    pub attempt_id: String,
    pub handoff_id: Uuid,
}

pub trait HandoffCompactor {
    fn compact(&self, request: &HandoffCompaction) -> Result<(), String>;
}

#[derive(Debug, PartialEq, Eq)]
pub struct FinishedHandoff {
    pub request: HandoffCompaction,
    pub result: Result<(), String>,
}

pub struct WebChatHandoffDispatcher<'a> {
    _runtime: &'a ChatRuntime,
    _compactor: &'a dyn HandoffCompactor,
}

impl<'a> WebChatHandoffDispatcher<'a> {
    pub fn new(runtime: &'a ChatRuntime, compactor: &'a dyn HandoffCompactor) -> Self {
        Self {
            _runtime: runtime,
            _compactor: compactor,
        }
    }

    pub fn web_chat_target(&self, session_id: Uuid) -> Option<WebChatHandoff> {
        Some(WebChatHandoff {
            target: session_id,
            queued: false,
        })
    }

    pub fn dispatch_web_chat(
        &self,
        _target: Uuid,
        _session_id: Uuid,
        _attempt_id: &str,
        _handoff_id: Uuid,
    ) -> Result<Value, String> {
        Ok(json!({ "compacted": false }))
    }

    pub fn turn_finished(&self, _target: Uuid, _session_id: Uuid) -> Option<FinishedHandoff> {
        None
    }
}

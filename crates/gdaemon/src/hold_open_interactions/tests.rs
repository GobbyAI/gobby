//! Pure rows: the pending-tool frame and its best-effort publish to Python's recipients.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::family::PublishRefused;
use gobby_core::family::websocket::WsConnectionId;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{ConnectionFrames, ConversationLookup, PendingToolFrames, pending_tool_frame};

const SESSION: Uuid = Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111);
const OTHER_SESSION: Uuid = Uuid::from_u128(0x3333_3333_3333_4333_8333_3333_3333_3333);
const INTERACTION: Uuid = Uuid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222);

pub(super) const UNSET: WsConnectionId = WsConnectionId::new(1);
pub(super) const EQUAL: WsConnectionId = WsConnectionId::new(2);
const OTHER: WsConnectionId = WsConnectionId::new(3);

/// The broker double: three connected clients. Records each publish and the clients its
/// selector kept, or refuses every publish.
pub(super) struct Connections {
    refuse: bool,
    published: Mutex<Vec<(String, Vec<WsConnectionId>)>>,
}

impl Connections {
    pub(super) fn new(refuse: bool) -> Arc<Self> {
        Arc::new(Self {
            refuse,
            published: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn published(&self) -> Vec<(String, Vec<WsConnectionId>)> {
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ConnectionFrames for Connections {
    fn publish_where(
        &self,
        frame: String,
        selects: &dyn Fn(WsConnectionId) -> bool,
    ) -> Result<(), PublishRefused> {
        if self.refuse {
            return Err(PublishRefused);
        }
        let kept = [UNSET, EQUAL, OTHER]
            .into_iter()
            .filter(|id| selects(*id))
            .collect();
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((frame, kept));
        Ok(())
    }
}

/// The chat runtime double: one client unbound, one on the session, one on another session.
pub(super) struct Bindings(HashMap<WsConnectionId, String>);

impl Bindings {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self(HashMap::from([
            (EQUAL, SESSION.to_string()),
            (OTHER, OTHER_SESSION.to_string()),
        ])))
    }
}

impl ConversationLookup for Bindings {
    fn conversation(&self, connection: WsConnectionId) -> Option<String> {
        self.0.get(&connection).cloned()
    }
}

pub(super) fn arguments() -> Map<String, Value> {
    let Value::Object(arguments) = json!({"command": "ls", "timeout": 5}) else {
        unreachable!("an object literal");
    };
    arguments
}

fn frame() -> Value {
    pending_tool_frame(SESSION, INTERACTION, "Bash", &arguments())
}

/// Python hook_hold_open.py:126-136: the exact keys, values and key order of the frame.
#[test]
fn pending_tool_frame_carries_pythons_keys_in_order() {
    let frame = frame();
    assert_eq!(
        frame,
        json!({
            "type": "tool_status",
            "conversation_id": SESSION.to_string(),
            "message_id": format!("pending-interaction-{INTERACTION}"),
            "tool_call_id": INTERACTION.to_string(),
            "status": "pending_approval",
            "tool_name": "Bash",
            "arguments": {"command": "ls", "timeout": 5},
        })
    );
    let keys: Vec<&str> = frame
        .as_object()
        .map(|frame| frame.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(
        keys,
        [
            "type",
            "conversation_id",
            "message_id",
            "tool_call_id",
            "status",
            "tool_name",
            "arguments"
        ]
    );
}

/// N3 parity, Python :137-139: one publish of the frame, kept for the unset and the equal
/// conversation and never for another conversation.
#[test]
fn publish_reaches_unset_and_equal_conversations_only() {
    let connections = Connections::new(false);
    let lookup: Arc<dyn ConversationLookup> = Bindings::new();
    let frames = PendingToolFrames::new(connections.clone(), Some(lookup));
    let frame = frame();
    frames.publish(SESSION, &frame);
    assert_eq!(
        connections.published(),
        vec![(frame.to_string(), vec![UNSET, EQUAL])]
    );
}

/// No conversation lookup bound: nothing is published, with no all-client fallback.
#[test]
fn unbound_lookup_publishes_nothing() {
    let connections = Connections::new(false);
    let frames = PendingToolFrames::new(connections.clone(), None);
    frames.publish(SESSION, &frame());
    assert_eq!(connections.published(), Vec::new());
}

/// Python :123-145: a refused publish is best effort; the call returns and fails nothing.
#[test]
fn refused_publish_is_best_effort() {
    let connections = Connections::new(true);
    let lookup: Arc<dyn ConversationLookup> = Bindings::new();
    let frames = PendingToolFrames::new(connections.clone(), Some(lookup));
    frames.publish(SESSION, &frame());
    assert_eq!(connections.published(), Vec::new());
}

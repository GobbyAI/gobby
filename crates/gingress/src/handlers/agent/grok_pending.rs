//! Durable Grok pending-context queue state.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PendingComponent {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub message_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub staged_effects: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_directive: Option<String>,
}

impl PendingComponent {
    fn is_plan_contributor(label: &str, text: &str, directive: &str) -> bool {
        label.starts_with("skill:") && text == directive
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct PendingQueue {
    components: Vec<PendingComponent>,
}

impl PendingQueue {
    pub fn enqueue(&mut self, component: PendingComponent) {
        let original = paging::page_origin(&component.id).is_none();
        if !self.components.iter().any(|item| {
            item.id == component.id
                || (original && paging::page_origin(&item.id) == Some(component.id.as_str()))
        }) {
            self.components.push(component);
        }
    }

    /// Remove exactly the represented IDs when their receipt is acknowledged.
    /// Repeated acknowledgements and unknown IDs leave the queue unchanged.
    pub fn acknowledge(&mut self, represented_ids: &[String]) -> bool {
        let represented: HashSet<&str> = represented_ids.iter().map(String::as_str).collect();
        let before = self.components.len();
        self.components
            .retain(|item| !represented.contains(item.id.as_str()));
        self.components.len() != before
    }

    /// A read leaves delivery and acknowledgement state unchanged.
    pub fn pending(&self) -> &[PendingComponent] {
        &self.components
    }
}

#[cfg(test)]
mod tests;

pub mod paging;
pub mod state;
pub use state::{GROK_PENDING_KEYS, QueueCodecError, acknowledge_variables};

pub mod inbox;
pub mod owner;
pub use inbox::{
    PendingContextError, PendingInboxDecision, ScopedPendingInboxDecision,
    decide_pending_inbox_for_session, decide_pending_inbox_for_session_in_scope,
};

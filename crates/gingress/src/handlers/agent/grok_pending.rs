//! Durable Grok pending-context queue state.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PendingComponent {
    pub id: String,
    pub text: String,
    pub message_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub staged_effects: Map<String, Value>,
}

#[derive(Debug, Default)]
pub struct PendingQueue {
    components: Vec<PendingComponent>,
}

impl PendingQueue {
    pub fn enqueue(&mut self, component: PendingComponent) {
        self.components.push(component);
    }

    pub fn acknowledge(&mut self, _represented_ids: &[String]) -> bool {
        false
    }

    pub fn pending(&self) -> &[PendingComponent] {
        &self.components
    }
}

#[cfg(test)]
mod tests;

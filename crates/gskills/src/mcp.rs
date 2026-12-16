//! Dormant MCP delivery family, composed only when explicitly selected.

use std::sync::Arc;

use gobby_core::mcp::{ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::registry::Registry;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeliveryRequest {
    name: String,
}

pub struct DeliveryFamily;

impl DeliveryFamily {
    pub fn new(_registry: Arc<Registry>) -> Self {
        Self
    }
}

impl ToolFamily for DeliveryFamily {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-skills",
            "Skills registry and delivery",
            vec![ToolDefinition::new(
                "get_skill",
                "Get exact skill instructions.",
                |_, DeliveryRequest { name: _name }| async {
                    Err(ToolError::Failed {
                        code: "UNAVAILABLE".into(),
                        message: "Native skill delivery is unavailable".into(),
                    })
                },
            )],
        )
    }
}

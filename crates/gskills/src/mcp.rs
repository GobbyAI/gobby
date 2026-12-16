//! Dormant MCP delivery family, composed only when explicitly selected.

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::delivery::DeliveryTool;
use crate::registry::Registry;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeliveryRequest {
    name: String,
}

/// Explicitly composed named delivery entry for the native gateway.
pub struct DeliveryFamily {
    registry: Arc<Registry>,
}

impl DeliveryFamily {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self { registry }
    }
}

impl ToolFamily for DeliveryFamily {
    fn server(&self) -> ToolServer {
        let registry = Arc::clone(&self.registry);
        ToolServer::new(
            "gobby-skills",
            "Skills registry and delivery",
            vec![ToolDefinition::new(
                "get_skill",
                "Get exact skill instructions.",
                move |context, request| {
                    let registry = Arc::clone(&registry);
                    async move { deliver_named(&registry, context, request).await }
                },
            )],
        )
    }
}

async fn deliver_named(
    registry: &Registry,
    context: ToolContext,
    request: DeliveryRequest,
) -> Result<Value, ToolError> {
    match context.caller.as_ref() {
        Some(
            ToolCaller::ApiKey { .. }
            | ToolCaller::Browser { .. }
            | ToolCaller::Session { .. }
            | ToolCaller::Agent { .. }
            | ToolCaller::DaemonOwned { .. },
        ) => {}
        None => {
            return Err(ToolError::Failed {
                code: "CALLER_REQUIRED".into(),
                message: "Verified caller required for skill delivery".into(),
            });
        }
    }

    // The gateway supplies the dispatch project in ToolContext. The caller's
    // verified identity does not select a registry project.
    let snapshot = registry
        .delivery_snapshot(&context, &request.name)
        .await
        .map_err(|error| ToolError::Failed {
            code: error.class().as_str().to_ascii_uppercase(),
            message: error.message().to_owned(),
        })?
        .unwrap_or_default();
    Ok(snapshot.deliver(
        DeliveryTool::Entry,
        &json!({ "name": request.name }),
        |_| Ok(()),
        |_| {},
    ))
}

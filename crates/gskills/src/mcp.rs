//! Dormant MCP delivery family, composed only when explicitly selected.

use std::collections::BTreeMap;
use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::delivery::{Completion, DeliveryTool};
use crate::registry::Registry;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeliveryRequest {
    name: Option<String>,
    names: Option<Vec<String>>,
    levels: Option<BTreeMap<String, String>>,
    cursor: Option<String>,
}

/// Explicitly composed delivery entry for the native gateway.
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
                    async move { deliver_entry(&registry, context, request).await }
                },
            )],
        )
    }
}

async fn deliver_entry(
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
        .delivery_entry_snapshot(
            &context,
            request.name.as_deref(),
            request.names.as_deref(),
            request.cursor.as_deref(),
        )
        .await
        .map_err(|error| ToolError::Failed {
            code: error.class().as_str().to_ascii_uppercase(),
            message: error.message().to_owned(),
        })?;
    let mut completed = Vec::new();
    let result = snapshot.deliver(
        DeliveryTool::Entry,
        &json!({
            "name": request.name, "names": request.names,
            "levels": request.levels, "cursor": request.cursor,
        }),
        |page| {
            completed.extend(
                page.iter()
                    .map(|item| (item.identity.to_owned(), item.level.map(str::to_owned))),
            );
            Ok(())
        },
        |_| {},
    );

    // Only the pager supplies completion metadata. The reply still reaches the
    // shared after phase in its original form, with no second native credit there.
    if !completed.is_empty()
        && let Some(session_id) = context
            .session_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
    {
        let completed: Vec<_> = completed
            .iter()
            .map(|(identity, level)| Completion {
                identity,
                level: level.as_deref(),
            })
            .collect();
        if let Err(error) = registry
            .record_delivery_completion(session_id, &completed)
            .await
        {
            tracing::debug!(target: "gobby.skills", %session_id, class = error.class().as_str(),
                "Best-effort completed skill tracking failed");
        }
    }
    Ok(result)
}

//! Dormant MCP delivery family, composed only when explicitly selected.

mod hubs;

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::delivery::{Completion, DeliveryRequest, DeliveryTool};
use crate::hubs::HubReads;
use crate::registry::Registry;

/// Explicitly composed delivery entry for the native gateway.
pub struct DeliveryFamily {
    registry: Arc<Registry>,
    hubs: Option<Arc<HubReads>>,
}

impl DeliveryFamily {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self {
            registry,
            hubs: None,
        }
    }

    /// Bind hub reads supplied by a trusted MCP composition.
    pub fn with_hub_reads(mut self, hubs: Arc<HubReads>) -> Self {
        self.hubs = Some(hubs);
        self
    }
}

impl ToolFamily for DeliveryFamily {
    fn server(&self) -> ToolServer {
        let registry = Arc::clone(&self.registry);
        let mut tools = vec![ToolDefinition::from_input_schema(
            "get_skill",
            "Get exact skill instructions using a brief projection by default. \
                 Follow next_cursor until null before treating the skill as loaded. \
                 names=[...] loads several skills and skill:references/<path>.md references in one call, in order; \
                 levels maps a leveled skill to its level. \
                 Each batch page lists in page.completed the identities whose final bytes it delivered.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "skill_id": {"type": "string"},
                    "session_id": {"type": "string"},
                    "level": {"type": "string"},
                    "cursor": {"type": "string"},
                    "brief": {"type": "boolean", "default": true},
                    "names": {"type": "array"},
                    "levels": {"type": "object"},
                },
                "required": [],
            }),
            move |context, request| {
                let registry = Arc::clone(&registry);
                async move { deliver_entry(&registry, context, request).await }
            },
        )];
        if let Some(hubs) = &self.hubs {
            tools.extend(hubs::tools(hubs));
        }
        ToolServer::new("gobby-skills", "Skills registry and delivery", tools)
    }
}

async fn deliver_entry(
    registry: &Registry,
    context: ToolContext,
    request: Value,
) -> Result<Value, ToolError> {
    let lookup = DeliveryRequest::deserialize(&request)
        .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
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
        .delivery_entry_snapshot(&context, &lookup)
        .await
        .map_err(|error| ToolError::Failed {
            code: error.class().as_str().to_ascii_uppercase(),
            message: error.message().to_owned(),
        })?;
    let mut completed = Vec::new();
    let result = snapshot.deliver(
        DeliveryTool::Entry,
        &request,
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

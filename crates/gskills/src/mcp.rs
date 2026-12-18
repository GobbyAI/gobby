//! Dormant MCP delivery family, composed only when explicitly selected.

mod companions;
mod hubs;
mod install;
mod materialize;
mod registry_mutations;
mod registry_reads;

pub use crate::refresh::RefreshOrigin;
pub use materialize::{ScriptMaterialization, ScriptMaterializer};
pub use registry_mutations::RefreshAcquisition;
pub use registry_reads::DiscoveryExclusions;

use std::sync::Arc;

use gobby_core::domain_error::DomainError;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::delivery::{Completion, DeliveryRequest, DeliverySnapshot, DeliveryTool};
use crate::hubs::HubReads;
use crate::install::InstallFixture;
use crate::registry::Registry;

/// Explicitly composed delivery entry for the native gateway.
pub struct DeliveryFamily {
    registry: Arc<Registry>,
    exclusions: Option<Arc<dyn DiscoveryExclusions>>,
    hubs: Option<Arc<HubReads>>,
    install: Option<Arc<InstallFixture>>,
    refresh: Option<Arc<dyn RefreshAcquisition>>,
    materializer: Option<Arc<dyn ScriptMaterialization>>,
}

impl DeliveryFamily {
    /// Select the fixture install composition.
    pub fn with_install_fixture(mut self, install: Arc<InstallFixture>) -> Self {
        self.install = Some(install);
        self
    }

    pub fn new(registry: Arc<Registry>) -> Self {
        Self {
            registry,
            exclusions: None,
            hubs: None,
            install: None,
            refresh: None,
            materializer: None,
        }
    }

    /// Bind current-definition discovery exclusions for admitted sessions.
    pub fn with_discovery_exclusions(mut self, exclusions: Arc<dyn DiscoveryExclusions>) -> Self {
        self.exclusions = Some(exclusions);
        self
    }

    /// Bind hub reads supplied by a trusted MCP composition.
    pub fn with_hub_reads(mut self, hubs: Arc<HubReads>) -> Self {
        self.hubs = Some(hubs);
        self
    }

    /// Bind script materialization from a trusted composition. Dormant until bound.
    pub fn with_script_materializer(
        mut self,
        materializer: Arc<dyn ScriptMaterialization>,
    ) -> Self {
        self.materializer = Some(materializer);
        self
    }

    /// Bind acquisition from a trusted composition for admitted refreshes.
    pub fn with_refresh_acquisition(mut self, refresh: Arc<dyn RefreshAcquisition>) -> Self {
        self.refresh = Some(refresh);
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
        tools.extend(companions::tools(&self.registry));
        tools.extend(registry_reads::tools(
            &self.registry,
            self.exclusions.clone(),
        ));
        if let Some(hubs) = &self.hubs {
            tools.extend(hubs::tools(hubs));
        }
        if let Some(install) = &self.install {
            tools.push(install::tool(install));
        }
        if let Some(materializer) = &self.materializer {
            tools.push(materialize::tool(materializer));
        }
        tools.extend(registry_mutations::tools(
            &self.registry,
            self.refresh.clone(),
        ));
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
    require_caller(&context)?;
    let snapshot = registry
        .delivery_entry_snapshot(&context, &lookup)
        .await
        .map_err(domain_error)?;
    Ok(deliver_page(registry, &context, snapshot, DeliveryTool::Entry, &request).await)
}

fn require_caller(context: &ToolContext) -> Result<(), ToolError> {
    match context.caller.as_ref() {
        Some(
            ToolCaller::ApiKey { .. }
            | ToolCaller::Browser { .. }
            | ToolCaller::Session { .. }
            | ToolCaller::Agent { .. }
            | ToolCaller::DaemonOwned { .. },
        ) => Ok(()),
        None => Err(ToolError::Failed {
            code: "CALLER_REQUIRED".into(),
            message: "Verified caller required for skill delivery".into(),
        }),
    }
}

fn domain_error(error: DomainError) -> ToolError {
    ToolError::Failed {
        code: error.class().as_str().to_ascii_uppercase(),
        message: error.message().to_owned(),
    }
}

async fn deliver_page(
    registry: &Registry,
    context: &ToolContext,
    snapshot: DeliverySnapshot,
    tool: DeliveryTool,
    request: &Value,
) -> Value {
    let mut completed = Vec::new();
    let result = snapshot.deliver(
        tool,
        request,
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
    result
}

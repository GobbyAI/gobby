//! Passive MCP inventory for admitted first-turn discovery.

use std::collections::HashSet;

use gobby_core::{
    mcp::ToolRegistry, postgres_pool::Pool, project::GLOBAL_PROJECT_ID, route_family::BoxFut,
    tool_results::envelope::fnmatch::fnmatchcase,
};
use gobby_ingress::pipeline::{
    DispatchError,
    rules::{CapturedResult, DiscoveryResults, HookDiscovery},
};
use serde_json::Value;
use uuid::Uuid;

pub(crate) struct ServerInventory<'a> {
    pub pool: &'a Pool,
    pub registry: &'a ToolRegistry,
}

impl DiscoveryResults for ServerInventory<'_> {
    fn format(&self, result: &CapturedResult) -> Result<String, DispatchError> {
        result
            .result
            .as_str()
            .map(str::to_owned)
            .ok_or(DispatchError::SeamUnavailable)
    }

    fn suggested_names(&self, _: &str) -> Result<HashSet<String>, DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }

    fn stage_suggested_names(&self, _: &str, _: &[String]) -> Result<(), DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }
}

impl HookDiscovery for ServerInventory<'_> {
    fn list_servers<'a>(
        &'a self,
        project: Uuid,
        name_filter: &'a str,
    ) -> BoxFut<'a, Option<Value>> {
        Box::pin(async move {
            let connection = self
                .pool
                .get()
                .await
                .inspect_err(|error| {
                    tracing::warn!(%error, "MCP server inventory connection unavailable");
                })
                .ok()?;
            // The project row shadows its global equivalent, including disabled rows.
            let rows = connection
                .query(
                    "SELECT DISTINCT ON (name) name
                     FROM mcp_servers
                     WHERE project_id IN ($1, $2::text::uuid)
                     ORDER BY name, (project_id = $1) DESC",
                    &[&project, &GLOBAL_PROJECT_ID],
                )
                .await
                .inspect_err(|error| {
                    tracing::warn!(%error, "MCP server inventory read failed");
                })
                .ok()?;
            let mut available = vec!["**Available MCP Servers:**".to_owned()];
            available.extend(
                self.registry
                    .servers()
                    .filter(|(name, _)| fnmatchcase(name, name_filter))
                    .map(|(name, _)| format!("- {name} (connected)")),
            );
            let mut issues = Vec::new();
            for row in rows {
                let name: &str = row
                    .try_get(0)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "MCP server inventory row invalid");
                    })
                    .ok()?;
                if fnmatchcase(name, name_filter) {
                    // Configured rows carry no native connection-health information.
                    let line = format!("- {name} (unknown)");
                    available.push(line.clone());
                    issues.push(line);
                }
            }
            if !issues.is_empty() {
                available.push("\n**MCP Server Issues:**".into());
                available.extend(issues);
            }
            Some(Value::String(available.join("\n")))
        })
    }
}

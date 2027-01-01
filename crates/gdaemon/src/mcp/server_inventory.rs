//! Passive MCP inventory for admitted first-turn discovery.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use gobby_core::{
    mcp::ToolRegistry, postgres_pool::Pool, project::GLOBAL_PROJECT_ID, route_family::BoxFut,
    tool_results::envelope::fnmatch::fnmatchcase,
};
use gobby_ingress::pipeline::{
    DispatchError,
    rules::{CapturedResult, DiscoveryResults, HookDiscovery},
};
use gobby_workflows::engine::injected_text::discovery_text;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) struct ServerInventory<'a> {
    pub pool: &'a Pool,
    pub registry: &'a ToolRegistry,
    pub worker: Option<Arc<crate::lifecycle::worker_ops::McpInventory>>,
}

impl DiscoveryResults for ServerInventory<'_> {
    /// The listing's text, formatted as a queued `_proxy` call's result is.
    fn format(&self, result: &CapturedResult) -> Result<String, DispatchError> {
        discovery_text(&result.tool, &result.result).map_err(|_| DispatchError::SeamUnavailable)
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
                .inspect_err(|_| {
                    tracing::warn!("MCP server inventory connection unavailable");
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
                .inspect_err(|_| {
                    tracing::warn!("MCP server inventory read failed");
                })
                .ok()?;
            // Python's compact listing (mcp_proxy/server_list.py): every row names its state, and
            // a row that is not connected is also an issue.
            let internal: BTreeSet<&str> = self
                .registry
                .servers()
                .map(|(name, _)| name)
                .chain(
                    self.worker
                        .iter()
                        .flat_map(|inventory| inventory.keys().map(String::as_str)),
                )
                .collect();
            let mut servers: Vec<Value> = internal
                .iter()
                .filter(|name| fnmatchcase(name, name_filter))
                .map(|name| json!({"name": name, "state": "connected", "enabled": true}))
                .collect();
            let mut issues = Vec::new();
            for row in rows {
                let name: &str = row
                    .try_get(0)
                    .inspect_err(|_| {
                        tracing::warn!("MCP server inventory row invalid");
                    })
                    .ok()?;
                if !internal.contains(name) && fnmatchcase(name, name_filter) {
                    // Configured rows carry no native connection-health information.
                    servers.push(json!({"name": name, "state": "unknown", "enabled": true}));
                    issues.push(json!({"name": name, "state": "unknown"}));
                }
            }
            let mut listing = json!({"success": true, "servers": servers});
            if !issues.is_empty() {
                listing["issues"] = Value::Array(issues);
            }
            Some(listing)
        })
    }
}

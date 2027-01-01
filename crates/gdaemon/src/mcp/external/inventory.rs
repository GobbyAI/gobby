//! Discovery, validation and caching of an external server's tool inventory.

use std::sync::PoisonError;
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::Value;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::mcp::registry::ServerRow;
use crate::mcp::registry::write::{CachedTool, ToolChanges, replace_tools};
use crate::mcp_client::{McpOp, McpRequest};

use super::{ExternalBackend, ServerIdentity, redact, remaining_ms};

impl ExternalBackend {
    pub async fn refresh(
        &self,
        project: Uuid,
        server: &str,
        budget: Duration,
    ) -> anyhow::Result<ToolChanges> {
        self.refresh_as(project, server, budget, false).await
    }

    /// `oauth_operator` admits servers that need the operator's stored authorization.
    pub(in crate::mcp) async fn refresh_as(
        &self,
        project: Uuid,
        server: &str,
        budget: Duration,
        oauth_operator: bool,
    ) -> anyhow::Result<ToolChanges> {
        self.refresh_selected(project, server, budget, oauth_operator, None, None)
            .await
            .map(|(changes, _)| changes)
    }

    /// Discover tools for a row already selected by the evaluation's project scope.
    pub(in crate::mcp) async fn refresh_inventory(
        &self,
        project: Uuid,
        row: &ServerRow,
        budget: Duration,
    ) -> anyhow::Result<ToolChanges> {
        let expected = ServerIdentity::from(row);
        #[cfg(feature = "mcp-fixture")]
        let budget = self.inventory_fixture_budget.unwrap_or(budget);
        self.refresh_selected(project, &row.name, budget, false, Some(&expected), None)
            .await
            .map(|(changes, _)| changes)
    }

    pub(in crate::mcp) async fn refresh_inventory_as(
        &self,
        project: Uuid,
        row: &ServerRow,
        budget: Duration,
        oauth_operator: bool,
    ) -> anyhow::Result<Vec<CachedTool>> {
        let expected = ServerIdentity::from(row);
        self.refresh_selected(
            project,
            &row.name,
            budget,
            oauth_operator,
            Some(&expected),
            None,
        )
        .await
        .map(|(_, tools)| tools)
    }

    pub(super) async fn refresh_selected(
        &self,
        project: Uuid,
        server: &str,
        budget: Duration,
        oauth_operator: bool,
        expected: Option<&ServerIdentity>,
        worker: Option<&gobby_terminals::write_api::Fence>,
    ) -> anyhow::Result<(ToolChanges, Vec<CachedTool>)> {
        let deadline = Instant::now()
            .checked_add(budget)
            .context("invalid inventory budget")?;
        let fence = self.capture();
        let (row, resolved) = timeout_at(
            deadline,
            self.prepare(project, server, expected, &fence, oauth_operator),
        )
        .await??;
        if worker.is_some_and(|fence| !fence.holds()) {
            bail!("external MCP worker generation retired");
        }
        let request = McpRequest {
            call_id: Uuid::new_v4().to_string(),
            op: McpOp::ListTools,
            server: resolved.spec,
            tool: None,
            arguments: None,
            uri: None,
            timeout_ms: remaining_ms(deadline),
        };
        self.remember(project, server, row.id);
        let mut result = self.request(&request, &row, &fence, deadline).await?;
        redact(&mut result, &resolved.redactions);
        let inventory = parse_inventory(result)?;
        let changes = fence
            .clone()
            .scope(
                self.db
                    .transaction_finalizing_until(deadline, budget, None, true, async |tx| {
                        if !self
                            .connection_matches(tx, &row, Some(&request.server))
                            .await?
                        {
                            bail!("external MCP server changed during discovery");
                        }
                        fence.with_current_binding(&self.db, || ())?;
                        let changes = replace_tools(tx, &self.journal, row.id, &inventory).await?;
                        fence.with_current_binding(&self.db, || ())?;
                        Ok(changes)
                    }),
            )
            .await?;
        Ok((changes, inventory))
    }

    pub(in crate::mcp) fn empty_inventory_current(&self, server: Uuid, revision: &str) -> bool {
        self.empty_inventory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&server)
            .is_some_and(|cached| cached == revision)
    }

    pub(in crate::mcp) fn remember_empty_inventory(&self, server: Uuid, revision: String) {
        self.empty_inventory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(server, revision);
    }
}

pub(super) fn parse_inventory(result: Value) -> anyhow::Result<Vec<CachedTool>> {
    if result
        .get("nextCursor")
        .is_some_and(|cursor| !cursor.is_null())
    {
        bail!("external MCP inventory is incomplete");
    }
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .context("external MCP inventory is invalid")?;
    tools
        .iter()
        .map(|tool| {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .context("external MCP tool has no name")?;
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .map(|text| gobby_core::invisible_unicode::strip_invisible_unicode(text).0);
            let input_schema = tool
                .get("inputSchema")
                .map(|schema| {
                    gobby_workflows::templates::clean_untrusted_value(schema, false, false, true)
                        .map(|(clean, _)| clean)
                })
                .transpose()?;
            Ok(CachedTool {
                name: name.into(),
                description,
                input_schema,
            })
        })
        .collect()
}

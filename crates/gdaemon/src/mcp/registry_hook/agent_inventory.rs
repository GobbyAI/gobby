//! Scoped MCP inventory for native agent evaluation.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, ensure};
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_workflows::registry::{AgentMcpInventory, AgentMcpInventoryReader};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::mcp::external::{ExternalBackend, refresh_budget};
use crate::mcp::registry;

type CachedTools = (String, BTreeSet<String>);

pub(super) struct EvaluationInventory {
    pool: Arc<Pool>,
    external: Arc<ExternalBackend>,
    internal: OnceLock<AgentMcpInventory>,
}

impl EvaluationInventory {
    pub(super) fn new(pool: Arc<Pool>, external: Arc<ExternalBackend>) -> Self {
        Self {
            pool,
            external,
            internal: OnceLock::new(),
        }
    }

    pub(super) fn bind_internal(&self, registry: &ToolRegistry) {
        let mut inventory = AgentMcpInventory::default();
        for (server, _) in registry.servers() {
            inventory.servers.insert(server.to_owned());
            inventory.tools.insert(
                server.to_owned(),
                registry
                    .tools(server)
                    .map(|tool| tool.name().to_owned())
                    .collect(),
            );
        }
        let _ = self.internal.set(inventory);
    }

    async fn read_scoped(&self, project: Uuid, deadline: Instant) -> Result<AgentMcpInventory> {
        let internal = self
            .internal
            .get()
            .context("agent evaluation registry unavailable")?;
        let rows =
            timeout_at(deadline, registry::list_runtime(&self.pool, project, true)).await??;
        let ids: Vec<_> = rows
            .iter()
            .filter(|row| !internal.servers.contains(&row.name))
            .map(|row| row.id)
            .collect();
        let mut cached = timeout_at(deadline, self.cached(&ids)).await??;
        let mut inventory = AgentMcpInventory::default();
        let mut discovery_error = None;
        let mut found_inventory = false;
        for row in rows
            .into_iter()
            .filter(|row| !internal.servers.contains(&row.name))
        {
            let Some((revision, mut names)) = cached.remove(&row.id) else {
                continue;
            };
            if names.is_empty() && !self.external.empty_inventory_current(row.id, &revision) {
                let (current, refreshed) = match self.refresh_cold(project, &row, deadline).await {
                    Ok(Some(inventory)) => inventory,
                    Ok(None) => continue,
                    Err(error) => {
                        discovery_error.get_or_insert(error);
                        inventory.servers.insert(row.name.clone());
                        inventory.tools.insert(row.name, names);
                        continue;
                    }
                };
                if current != revision {
                    continue;
                }
                names = refreshed;
                if names.is_empty() {
                    self.external.remember_empty_inventory(row.id, revision);
                }
            }
            found_inventory = true;
            inventory.servers.insert(row.name.clone());
            inventory.tools.insert(row.name, names);
        }
        if !found_inventory && let Some(error) = discovery_error {
            return Err(error);
        }
        inventory.servers.extend(internal.servers.iter().cloned());
        inventory.tools.extend(
            internal
                .tools
                .iter()
                .map(|(server, names)| (server.clone(), names.clone())),
        );
        Ok(inventory)
    }

    async fn refresh_cold(
        &self,
        project: Uuid,
        row: &registry::ServerRow,
        deadline: Instant,
    ) -> Result<Option<CachedTools>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "MCP inventory discovery budget exhausted"
        );
        timeout_at(deadline, async {
            self.external
                .refresh_inventory(project, row, remaining)
                .await?;
            Ok(self.cached(&[row.id]).await?.remove(&row.id))
        })
        .await?
    }

    async fn cached(&self, ids: &[Uuid]) -> Result<HashMap<Uuid, CachedTools>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let client = self.pool.get().await?;
        client.query(
            "SELECT s.id, s.updated_at::text, ARRAY(SELECT t.name FROM tools t WHERE t.mcp_server_id = s.id)
             FROM mcp_servers s WHERE s.id = ANY($1::uuid[]) AND s.enabled",
            &[&ids],
        ).await?.into_iter().map(|row| {
            let names: Vec<String> = row.try_get(2)?;
            Ok((row.try_get(0)?, (row.try_get(1)?, names.into_iter().collect())))
        }).collect()
    }
}

impl AgentMcpInventoryReader for EvaluationInventory {
    fn read<'a>(&'a self, project_id: &'a str) -> BoxFut<'a, Result<AgentMcpInventory, String>> {
        Box::pin(async move {
            let result: Result<_> = async {
                let project = Uuid::parse_str(project_id)?;
                let budget = refresh_budget(&self.external.config_epoch());
                let deadline = Instant::now()
                    .checked_add(budget)
                    .context("invalid inventory budget")?;
                self.read_scoped(project, deadline).await
            }
            .await;
            result.map_err(|_| "Failed to query MCP servers".to_owned())
        })
    }
}

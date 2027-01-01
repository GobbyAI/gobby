use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::{occupancy::SpawnOwners, ops, ws::WorkspaceOpError};

/// The sweep port shared by workspace WebSocket and MCP reads.
pub struct WorkspaceReadSweeper<O> {
    pub(super) pool: Arc<Pool>,
    pub(super) owners: O,
}

impl<O: SpawnOwners> WorkspaceReadSweeper<O> {
    /// Bind after both read routes can leave the Python sweep owner together.
    pub fn bind(pool: Arc<Pool>, owners: O, ws_native: bool, mcp_native: bool) -> Option<Self> {
        (ws_native && mcp_native).then_some(Self { pool, owners })
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Sweep a resolved local workspace after read admission. Return the layout
    /// change for the caller's publication path when sweeping is allowed.
    pub async fn sweep(
        &self,
        workspace: Uuid,
        allowed: bool,
    ) -> Result<Option<Value>, WorkspaceOpError> {
        if !allowed {
            return Ok(None);
        }
        let failed = || WorkspaceOpError {
            code: "terminal_failed",
            reason: "Workspace sweep failed".into(),
        };
        let change = ops::sweep_dead_panes(&self.pool, &self.owners, workspace)
            .await
            .map_err(|_| failed())?;
        serde_json::to_value(change).map(Some).map_err(|_| failed())
    }
}

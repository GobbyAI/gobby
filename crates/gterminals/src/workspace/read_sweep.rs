use std::marker::PhantomData;
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use super::{occupancy::SpawnOwners, ws::WorkspaceOpError};

/// The sweep port shared by workspace WebSocket and MCP reads.
pub struct WorkspaceReadSweeper<O>(PhantomData<O>);

impl<O: SpawnOwners> WorkspaceReadSweeper<O> {
    /// Bind after both read routes can leave the Python sweep owner together.
    pub fn bind(_pool: Arc<Pool>, _owners: O, _ws_native: bool, _mcp_native: bool) -> Option<Self> {
        None
    }

    /// Run the sweep only for a read that has permission to perform it.
    pub async fn sweep(
        &self,
        _workspace: Uuid,
        _allowed: bool,
    ) -> Result<Option<Value>, WorkspaceOpError> {
        Ok(None)
    }
}

//! Definition workspace binding.

use std::path::PathBuf;

use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceRebind, WorkspaceUnavailable,
};
use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;

/// Binds a session's definition workspace under the supplied root.
pub struct AgentWorkspaceBinding {
    _root: PathBuf,
}

impl AgentWorkspaceBinding {
    pub fn new(root: PathBuf) -> Self {
        Self { _root: root }
    }
}

impl DefinitionWorkspaceBinding for AgentWorkspaceBinding {
    type Receipt = ();

    fn bind_unchanged<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        _request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<String, WorkspaceUnavailable>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn rebind<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        _request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<WorkspaceRebind<Self::Receipt>, WorkspaceUnavailable>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn rollback(&self, (): Self::Receipt) -> BoxFut<'_, Result<(), WorkspaceUnavailable>> {
        Box::pin(async { Ok(()) })
    }
}

fn unavailable() -> WorkspaceUnavailable {
    WorkspaceUnavailable {
        reason: "The agent workspace is unavailable".into(),
    }
}

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolFamily, ToolServer};

use super::ws::WorkspaceOps;

#[derive(Debug, PartialEq, Eq)]
pub enum WorkspaceMcpActor {
    Session(String),
    Operator,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WorkspaceMcpScope {
    pub actor: WorkspaceMcpActor,
    pub caller: ToolCaller,
    pub sweep_dead_panes: bool,
}

pub struct WorkspaceMcp;

impl WorkspaceMcp {
    pub fn new(_ops: Option<Arc<WorkspaceOps>>) -> Self {
        Self
    }
}

impl ToolFamily for WorkspaceMcp {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-workspaces",
            "Workspaces, tabs, and panes addressed by node:workspace:tab:pane refs",
            Vec::new(),
        )
    }
}

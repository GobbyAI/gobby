//! Dormant MCP tools for pipeline executions, and one tool per exposed pipeline.
//!
//! Mirrors the execution tools of `src/gobby/mcp_proxy/tools/workflows/_pipelines.py`,
//! `_pipeline_exposed.py`, `_query.py` and `__init__.py`. This is the stub the tests are written
//! against: every tool answers [`NOT_BUILT`], and nothing is registered with the daemon.

use std::sync::Arc;

use gobby_core::mcp::{ToolDefinition, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::json;

use crate::executor::PipelineSessions;
use crate::resolve::DiscoveredPipeline;
use crate::runs::{MachineOwner, RunControl};

const NOT_BUILT: &str = "The native pipeline execution tools are not built yet";

const TOOLS: [&str; 13] = [
    "run_pipeline",
    "resume_pipeline",
    "cancel_pipeline",
    "fail_pipeline",
    "approve_pipeline",
    "reject_pipeline",
    "get_pipeline_status",
    "get_step_status",
    "list_pipeline_executions",
    "search_pipeline_executions",
    "clear_pipeline_execution_history",
    "evaluate_pipeline",
    "pipeline_eval",
];

/// Decides which machines a bound caller owns.
pub trait MachineOwners: Send + Sync {
    /// The ownership check of `user_id`; a scope bound with no user owns nothing.
    fn owner(&self, user_id: Option<&str>) -> Arc<dyn MachineOwner>;
}

/// The collaborators of [`PipelineExecutionTools`].
pub struct ExecutionToolPorts {
    pub pool: Arc<Pool>,
    pub control: Arc<RunControl>,
    pub sessions: Arc<dyn PipelineSessions>,
    pub owners: Arc<dyn MachineOwners>,
}

/// Execution tools composed into a caller-supplied registry.
pub struct PipelineExecutionTools {
    _ports: ExecutionToolPorts,
    _exposed: Vec<DiscoveredPipeline>,
}

impl PipelineExecutionTools {
    /// `discovered` is the discovery of the daemon's start. As in Python, a definition that
    /// changes later changes what a call answers, not which tools are listed.
    pub fn new(ports: ExecutionToolPorts, discovered: Vec<DiscoveredPipeline>) -> Self {
        Self {
            _ports: ports,
            _exposed: discovered,
        }
    }
}

impl ToolFamily for PipelineExecutionTools {
    fn server(&self) -> ToolServer {
        let tools = TOOLS
            .into_iter()
            .map(|name| {
                ToolDefinition::from_input_schema(
                    name,
                    NOT_BUILT,
                    json!({"type": "object"}),
                    |_, _| async { Ok(json!({"success": false, "error": NOT_BUILT})) },
                )
            })
            .collect();
        ToolServer::new("gobby-workflows", "Workflow definition tools", tools)
    }
}

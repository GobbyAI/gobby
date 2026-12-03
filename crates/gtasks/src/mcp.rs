//! The Tasks family's MCP read surface: its three public servers, the ordered fragments it
//! contributes to them, and the compact task page.
//!
//! A server's tools list in Python's merger order. Each fragment names the slot it fills,
//! and [`compose`] orders fragments by slot, keeping contribution order inside a slot, so
//! later chunks join a server by adding a fragment at their own slot. `ToolRegistry::new`
//! then refuses a duplicate tool and a conflicting server description.

use std::sync::Arc;

use gobby_core::mcp::ToolFamily;
use gobby_core::postgres_pool::Pool;
use serde_json::Value;

/// `gobby-tasks` (`src/gobby/mcp_proxy/tools/tasks/_factory.py:63-66`).
pub const TASKS_SERVER: &str = "gobby-tasks";
pub const TASKS_DESCRIPTION: &str = "Task management - CRUD, dependencies and backup";

/// `gobby-tasks-ops` (`src/gobby/mcp_proxy/tools/tasks/_ops_factory.py:69-72`).
pub const OPS_SERVER: &str = "gobby-tasks-ops";
pub const OPS_DESCRIPTION: &str = "Task operations - expansion, affected files, reindex";

/// `gobby-hub` (`src/gobby/mcp_proxy/tools/hub.py:43-46`).
pub const HUB_SERVER: &str = "gobby-hub";
pub const HUB_DESCRIPTION: &str = "Hub (cross-project) queries and system info - get_machine_id, list_all_projects (for cross-project task creation), list_cross_project_tasks, list_cross_project_sessions, hub_stats";

/// The place a fragment's tools take in its server's listing: Python's `merge_from` order
/// for `gobby-tasks` and `gobby-tasks-ops`, and declaration order for `gobby-hub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slot {
    TasksCrud,
    TasksLifecycle,
    TasksSession,
    TasksTeamProgress,
    TasksSearch,
    TasksDependency,
    TasksReadiness,
    TasksAffectedFiles,
    TasksBackup,
    TasksCommits,
    TasksAttestations,
    OpsExpansion,
    OpsAffectedFiles,
    OpsArtifacts,
    OpsReindex,
    OpsLanding,
    HubIdentity,
    HubProjects,
    HubCrossProjectTasks,
    HubCrossProjectSessions,
    HubStats,
}

/// One contribution to a server at one slot.
pub struct Fragment {
    pub slot: Slot,
    pub family: Box<dyn ToolFamily>,
}

/// The fragments in listing order: by slot, contribution order inside a slot.
pub fn compose(_fragments: Vec<Fragment>) -> Vec<Box<dyn ToolFamily>> {
    Vec::new()
}

/// B0-READ's read fragments over the shared pool.
pub fn read_fragments(_pool: Arc<Pool>) -> Vec<Fragment> {
    Vec::new()
}

/// One task's compact row as built before bounding, with the task's id for the full-fetch
/// pointer (`tasks/_listing.py:83-112`).
pub struct CompactRow {
    pub task_id: String,
    pub row: Vec<Value>,
}

/// The bounded compact page of `rows` starting at `offset` (`tasks/_listing.py:57-130`).
pub fn compact_page(
    _rows: Vec<CompactRow>,
    _offset: usize,
    _ref_errors: Option<Vec<Value>>,
    _total: Option<i64>,
) -> Value {
    Value::Null
}

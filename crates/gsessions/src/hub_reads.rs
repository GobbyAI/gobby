//! Dormant native contribution to the hub's session listing.

use std::sync::Arc;

use gobby_core::mcp::{ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;

pub struct HubSessions;

impl HubSessions {
    pub fn new(_pool: Arc<Pool>) -> Self {
        Self
    }
}

impl ToolFamily for HubSessions {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-hub",
            "Hub (cross-project) queries and system info - get_machine_id, list_all_projects (for cross-project task creation), list_cross_project_tasks, list_cross_project_sessions, hub_stats",
            vec![],
        )
    }
}

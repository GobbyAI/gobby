//! The agent-definition tools of the `gobby-workflows` server
//! (`src/gobby/mcp_proxy/tools/workflows/__init__.py:456-631`).
//!
//! The family is dormant: no production registry contributes it.

use std::sync::Arc;

use gobby_core::mcp::{ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;

use crate::http::RegexExtractor;

/// The tools over `pool`. `extract` reads the regexes a definition's strings carry, for the
/// writes' length cap.
pub fn family(_pool: Arc<Pool>, _extract: RegexExtractor) -> Box<dyn ToolFamily> {
    Box::new(AgentTools)
}

struct AgentTools;

impl ToolFamily for AgentTools {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-workflows",
            "Workflow management - list, activate, status, transition, end",
            Vec::new(),
        )
    }
}

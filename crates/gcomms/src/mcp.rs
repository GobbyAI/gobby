//! The communications MCP tools. Dormant by compiled default: every tool routes Proxy until a
//! routing override names it Native.

use std::sync::Arc;

use gobby_core::mcp::{ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;

/// Python's registry description (`mcp_proxy/tools/communications.py`).
const SERVER_DESCRIPTION: &str = "Tools for interacting with external communication channels \
    (e.g., Slack, Discord, Email) - send_message, send_attachment, list_channels, \
    get_messages, and channel management";

/// The native `gobby-communications` tools.
pub struct CommsTools {
    _pool: Arc<Pool>,
}

impl CommsTools {
    pub const SERVER: &str = "gobby-communications";

    pub fn new(pool: Arc<Pool>) -> Self {
        Self { _pool: pool }
    }
}

impl ToolFamily for CommsTools {
    fn server(&self) -> ToolServer {
        ToolServer::new(Self::SERVER, SERVER_DESCRIPTION, Vec::new())
    }
}

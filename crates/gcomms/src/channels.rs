//! Dormant entry points for the channel tools and routes. Nothing here works yet: every tool
//! answers [`MISSING`] and the router has no route.

use std::sync::Arc;

use axum::Router;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use serde_json::{Map, Value, json};

use crate::attachment_send::operator::OperatorDirectory;
use crate::mcp::{CommsTools, SERVER_DESCRIPTION};

const MISSING: &str = "native channel administration is missing";

/// The owner of stored channels and their adapters.
pub trait CommsChannels: Send + Sync {}

/// The dormant channel tools, separate from the registered communications family.
pub struct ChannelTools;

impl ChannelTools {
    /// Constructs the tool family against the channel owner and the installed definitions.
    pub fn new(_: Arc<dyn CommsChannels>, _: Arc<dyn OperatorDirectory>) -> Self {
        Self
    }
}

impl ToolFamily for ChannelTools {
    fn server(&self) -> ToolServer {
        let tools = [
            "list_channels",
            "add_channel",
            "remove_channel",
            "set_channel_project",
        ]
        .map(|name| {
            ToolDefinition::new(
                name,
                MISSING,
                |_: ToolContext, _: Map<String, Value>| async {
                    Ok::<Value, ToolError>(json!({"success": false, "error": MISSING}))
                },
            )
        });
        ToolServer::new(CommsTools::SERVER, SERVER_DESCRIPTION, tools.into())
    }
}

/// Constructs the dormant channel routes without mounting them in the daemon.
pub fn channel_router(_: Arc<dyn CommsChannels>) -> Router {
    Router::new()
}

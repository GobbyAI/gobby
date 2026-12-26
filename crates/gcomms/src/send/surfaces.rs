//! Dormant entry points for the send contracts.

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use super::CommsSend;
use crate::attachment_send::operator::OperatorDirectory;
use crate::mcp::{CommsTools, SERVER_DESCRIPTION};

/// Construct the dormant send route without mounting it in the daemon.
pub fn http_router(_send: Arc<dyn CommsSend>) -> Router {
    Router::new().route(
        "/api/comms/send",
        post(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"detail":"Communications manager not available"}"#,
            )
        }),
    )
}

/// The dormant send tools, separate from the registered communications family.
pub struct SendTools;

impl SendTools {
    /// Construct a tool family against the native send owner and operator directory.
    pub fn new(
        _pool: Arc<Pool>,
        _send: Arc<dyn CommsSend>,
        _directory: Arc<dyn OperatorDirectory>,
    ) -> Self {
        Self
    }
}

impl ToolFamily for SendTools {
    fn server(&self) -> ToolServer {
        let tools = [
            ("send_message", "Send a message to a configured channel."),
            ("send_operator_message", "Send a direct operator message."),
            (
                "send_proactive_message",
                "Send to an existing proactive conversation.",
            ),
            (
                "resolve_operator_conversation",
                "Look up the enrolled operator conversation.",
            ),
        ]
        .into_iter()
        .map(|(name, description)| {
            ToolDefinition::new(name, description, |_: ToolContext, _: Value| async {
                Ok::<Value, ToolError>(
                    json!({"success": false, "error": "Communications manager not available"}),
                )
            })
        })
        .collect();
        ToolServer::new(CommsTools::SERVER, SERVER_DESCRIPTION, tools)
    }
}

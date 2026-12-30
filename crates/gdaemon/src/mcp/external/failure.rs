//! What a failed external MCP call answers, with no text from the peer.

use std::borrow::Cow;
use std::fmt;

use gobby_core::mcp::ToolError;
use gobby_core::postgres_pool::TransactionError;
use gobby_core::project::GLOBAL_PROJECT_ID;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::mcp::dispatch::CanonicalCall;
use crate::mcp::oauth::OAuthTarget;
use crate::mcp::registry::ServerRow;
use crate::mcp::registry::spec::{SpecError, parse_transport};
use crate::mcp_client::McpErrorCode;

#[derive(Debug)]
pub(in crate::mcp) struct Failure {
    code: &'static str,
    pub(super) message: Cow<'static, str>,
    pub(super) auth_command: Option<String>,
    pub(super) connect_failed: bool,
    /// The project that has no server of the called name.
    pub(super) not_found_in: Option<Uuid>,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

impl From<TransactionError> for Failure {
    fn from(_: TransactionError) -> Self {
        FENCED
    }
}

pub(in crate::mcp) const REFUSED: Failure = Failure::new(
    "SERVER_UNAVAILABLE",
    "External MCP server is unavailable in this project",
);
pub(super) const FENCED: Failure = Failure::new(
    "BACKEND_UNAVAILABLE",
    "External MCP dispatch authority is unavailable",
);
pub(super) const TIMEOUT: Failure = Failure::new(
    "TIMEOUT",
    "External MCP call timed out. If submitted, its outcome is unknown",
);
pub(super) const PREPARE_TIMEOUT: Failure =
    Failure::new("TIMEOUT", "External MCP call timed out before submission");
pub(super) const CANCELLED: Failure = Failure::new("CANCELLED", "External MCP call was cancelled");

impl Failure {
    pub(super) const fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message: Cow::Borrowed(message),
            auth_command: None,
            connect_failed: false,
            not_found_in: None,
        }
    }

    pub(super) fn not_found(project: Uuid) -> Self {
        Self {
            not_found_in: Some(project),
            ..Self::new("SERVER_NOT_FOUND", REFUSED.message)
        }
    }

    pub(super) fn authorization_required(row: &ServerRow) -> Self {
        Self {
            auth_command: Some(oauth_command(row)),
            ..Self::new("AUTHORIZATION_REQUIRED", "MCP server needs authorization")
        }
    }

    /// Passes the refusal's own text on: it names the server and the setting to change, no value.
    pub(super) fn reserved_secret_value(refusal: &SpecError) -> Self {
        Self {
            message: refusal.to_string().into(),
            ..Self::new("NEEDS_CONFIGURATION", "")
        }
    }

    fn public_message(&self) -> String {
        match &self.auth_command {
            Some(command) => format!("{}; run {command}", self.message),
            None => self.message.to_string(),
        }
    }

    pub(in crate::mcp) fn reply(self, call: &CanonicalCall) -> Value {
        if let Some(project) = self.not_found_in {
            return json!({
                "success": false,
                "error": format!(
                    "Server '{}' not found in project scope {project}",
                    call.server
                ),
                "error_code": self.code,
                "server_name": call.server,
                "tool_name": call.tool,
            });
        }
        json!({
            "success": false,
            "error": self.public_message(),
            "error_code": self.code,
            "server_name": call.server,
            "tool_name": call.tool,
            "fallback_suggestions": [],
        })
    }
}

impl From<Failure> for ToolError {
    fn from(failure: Failure) -> Self {
        Self::Failed {
            code: failure.code.into(),
            message: failure.public_message(),
        }
    }
}

pub(super) fn transport_failure(code: McpErrorCode) -> Failure {
    let connect_failed = matches!(code, McpErrorCode::ConnectFailed);
    let (code, message) = match code {
        McpErrorCode::Timeout => return TIMEOUT,
        McpErrorCode::Cancelled => return CANCELLED,
        McpErrorCode::TransportClosed => (
            "DISPATCH_UNKNOWN",
            "External MCP transport closed. The tool outcome is unknown",
        ),
        McpErrorCode::Unauthorized => (
            "AUTHORIZATION_REQUIRED",
            "External MCP server refused authentication",
        ),
        McpErrorCode::InvalidRequest => ("INVALID_ARGUMENTS", "Invalid external MCP request"),
        McpErrorCode::ServerError => ("SERVER_ERROR", "External MCP server returned an error"),
        McpErrorCode::ResultTooLarge => (
            "RESULT_TOO_LARGE",
            "External MCP tool result exceeded the reply limit",
        ),
        McpErrorCode::ConnectFailed | McpErrorCode::CircuitOpen => (
            "BACKEND_UNAVAILABLE",
            "External MCP server could not be reached",
        ),
    };
    Failure {
        connect_failed,
        ..Failure::new(code, message)
    }
}

fn oauth_command(row: &ServerRow) -> String {
    let name = crate::nodes::agents::repair::shell_quote(&row.name);
    let scope = if row.project_id.to_string() == GLOBAL_PROJECT_ID {
        " --global"
    } else {
        ""
    };
    format!("gobby mcp-proxy auth {name}{scope}")
}

pub(super) fn oauth_target(row: &ServerRow) -> Result<OAuthTarget, Failure> {
    parse_transport(row).map_err(|_| REFUSED)?;
    OAuthTarget::from_config(row.project_id, row.id, row.url.as_deref().ok_or(REFUSED)?)
        .map_err(|_| REFUSED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_fallback_only_accepts_a_confirmed_connection_failure() {
        let call = CanonicalCall {
            server: "fixture-server".into(),
            tool: "fixture-tool".into(),
            arguments: Default::default(),
        };
        let refused = transport_failure(McpErrorCode::ConnectFailed);
        assert!(refused.connect_failed);
        assert_eq!(refused.reply(&call)["error_code"], "BACKEND_UNAVAILABLE");

        for code in [
            McpErrorCode::Timeout,
            McpErrorCode::TransportClosed,
            McpErrorCode::Cancelled,
            McpErrorCode::CircuitOpen,
            McpErrorCode::Unauthorized,
        ] {
            let failure = transport_failure(code);
            assert!(!failure.connect_failed, "{failure:?}");
            assert_eq!(failure.reply(&call)["fallback_suggestions"], json!([]));
        }
        for failure in [FENCED, PREPARE_TIMEOUT] {
            assert!(!failure.connect_failed, "{failure:?}");
        }
    }
}

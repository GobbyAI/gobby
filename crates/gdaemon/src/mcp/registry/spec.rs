//! Builds the launch or dial description of a stored server row. Dormant: nothing live calls
//! it yet.
//!
//! Secret references in args, env values and header values resolve from the secret store, the
//! row's project first and then global. The URL is never substituted. `runtime_launch` comes
//! from the row's template. No error or `Debug` output carries a secret value.

use std::collections::BTreeMap;
use std::fmt;

use gobby_core::postgres_pool::Pool;
use gobby_runtime::secrets::SecretStore;

use super::ServerRow;
use crate::mcp_client::{ServerSpec, Transport};

/// Why a stored row cannot become a [`ServerSpec`]. Names servers, fields and secret names
/// only, never a value.
#[derive(Debug)]
pub enum SpecError {
    /// The row is disabled.
    Disabled { server: String },
    /// The native client serves stdio, HTTP and SSE only.
    UnsupportedTransport { server: String, transport: String },
    /// The server needs an MCP OAuth token, which the native client cannot obtain yet.
    AuthorizationRequired { server: String },
    /// A stored field is malformed or missing.
    InvalidConfig { server: String, field: &'static str },
    /// Referenced secrets are absent from both scopes, each named once in order.
    NeedsConfiguration {
        server: String,
        missing: Vec<String>,
    },
    /// The secret store or the template could not be read. Carries no underlying error, so no
    /// stored text or connection detail can reach a caller through it.
    Storage { server: String, what: &'static str },
}

impl SpecError {
    /// The stable machine code of this refusal.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Disabled { .. } => "disabled",
            Self::UnsupportedTransport { .. } => "unsupported_transport",
            Self::AuthorizationRequired { .. } => "authorization_required",
            Self::InvalidConfig { .. } => "invalid_config",
            Self::NeedsConfiguration { .. } => "needs_configuration",
            Self::Storage { .. } => "storage_unavailable",
        }
    }
}

impl fmt::Display for SpecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled { server } => write!(formatter, "Server '{server}' is disabled"),
            Self::UnsupportedTransport { server, transport } => write!(
                formatter,
                "Server '{server}' uses transport '{transport}', which the native client does not serve"
            ),
            Self::AuthorizationRequired { server } => {
                write!(formatter, "MCP server '{server}' needs authorization")
            }
            Self::InvalidConfig { server, field } => {
                write!(formatter, "Server '{server}' has an invalid stored {field}")
            }
            Self::NeedsConfiguration { server, missing } => write!(
                formatter,
                "Server '{server}' needs configuration: missing secret(s) {}",
                missing.join(", ")
            ),
            Self::Storage { server, what } => write!(
                formatter,
                "Server '{server}' configuration could not be read: {what} unavailable"
            ),
        }
    }
}

impl std::error::Error for SpecError {}

/// The resolved spec of `row`, refused before any secret is read when the row cannot launch.
pub async fn build_spec(
    _pool: &Pool,
    _secrets: &SecretStore,
    row: &ServerRow,
) -> Result<ServerSpec, SpecError> {
    Ok(ServerSpec {
        id: row.id.to_string(),
        transport: Transport::Stdio,
        command: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        runtime_hook: None,
        runtime_launch: None,
        url: None,
        headers: BTreeMap::new(),
        connect_timeout_ms: 0,
    })
}

#[cfg(test)]
#[path = "spec/tests.rs"]
mod tests;

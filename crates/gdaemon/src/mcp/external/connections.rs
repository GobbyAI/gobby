//! What the status and refresh answers may say about a server's connection.

use std::borrow::Cow;
use std::collections::BTreeMap;

use gobby_obs::status::{ExternalMcpStatus, McpConnection};
use tokio::time::error::Elapsed;

use super::*;

impl ExternalBackend {
    /// Keeps whether a server's last preparation lacked a secret or an authorization.
    pub(super) fn note_configuration(&self, server: Uuid, missing: Option<&[String]>) {
        let mut unconfigured = self
            .unconfigured
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(missing) = missing {
            unconfigured.insert(server, missing.to_vec());
        } else {
            unconfigured.remove(&server);
        }
    }

    pub(in crate::mcp) fn missing_secrets(&self, server: Uuid) -> Vec<String> {
        self.unconfigured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&server)
            .cloned()
            .unwrap_or_default()
    }
}

impl ExternalMcpStatus for ExternalBackend {
    fn connections(&self) -> BTreeMap<Uuid, McpConnection> {
        let mut connections: BTreeMap<Uuid, McpConnection> = self
            .clients
            .status()
            .into_iter()
            .filter_map(|status| {
                let connection = McpConnection {
                    connected: status.connected,
                    needs_configuration: false,
                    failed_connects: status.failed_connects,
                };
                Some((Uuid::parse_str(&status.server_id).ok()?, connection))
            })
            .collect();
        for server in self
            .unconfigured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
        {
            connections.entry(*server).or_default().needs_configuration = true;
        }
        connections
    }
}

/// The caller's text for a failed refresh: only texts of this backend, none of a peer.
pub(in crate::mcp) fn failure_text(error: &anyhow::Error) -> Cow<'static, str> {
    if let Some(failure) = error.downcast_ref::<Failure>() {
        failure.message.clone()
    } else if error.is::<TransactionError>() {
        FENCED.message
    } else if error.is::<Elapsed>() {
        PREPARE_TIMEOUT.message
    } else {
        "External MCP server inventory could not be stored".into()
    }
}

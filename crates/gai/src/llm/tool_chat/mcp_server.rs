//! One-run loopback tool transport.

use std::{io, net::SocketAddr, sync::Arc};

use gobby_core::ai::generation::{ToolExecutor, ToolLoopLimits};

/// One provider run's loopback server handle.
pub struct ToolRuntimeMcpServer {
    address: SocketAddr,
    authorization: String,
}

impl ToolRuntimeMcpServer {
    /// Starts the loopback listener for the supplied run's executor.
    pub async fn start(
        _executor: Arc<dyn ToolExecutor>,
        _limits: ToolLoopLimits,
    ) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Address of the run-local listener.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Authorization header for this run's provider client.
    pub fn authorization_header(&self) -> &str {
        &self.authorization
    }

    /// Accounts for one provider turn.
    pub fn record_turn(&self) {}

    /// Stops the listener and awaits its teardown.
    pub async fn stop(self) -> io::Result<()> {
        Ok(())
    }
}

//! External MCP dispatch and lifecycle owned by the gateway.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::mcp_client::{ConnectionStatus, PoolConfig};

use super::dispatch::PreDispatch;

/// Optional external backend supplied to the native gateway.
pub struct ExternalBackend;

impl ExternalBackend {
    pub fn new(
        _db: Arc<Pool>,
        _home: &Path,
        _config: PoolConfig,
        _policy: Arc<dyn PreDispatch>,
    ) -> Self {
        Self
    }

    pub fn status(&self) -> Vec<ConnectionStatus> {
        Vec::new()
    }

    pub async fn refresh(
        &self,
        _project: Uuid,
        _server: &str,
        _budget: Duration,
    ) -> anyhow::Result<usize> {
        anyhow::bail!("external inventory is unavailable")
    }

    pub async fn shutdown(&self) {}
}

/// Installs the synthetic policy decision for the external gateway fixture.
#[cfg(feature = "mcp-fixture")]
pub fn authorize_fixture_scope(context: &super::dispatch::CallContext) {
    let scope = super::authority::AuthorizedScope::new(
        context.effect_authority.clone().expect("fixture authority"),
        Some(context.session_id.clone()),
        context.project_id.clone(),
        context.project_id.clone(),
    );
    let _ = context.authorized_scope.set(scope);
}

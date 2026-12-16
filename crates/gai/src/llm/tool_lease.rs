//! The managed credential lifetime around a tool-chat execution.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use gobby_runtime::managed::ManagedLaunch;
use uuid::Uuid;

use super::GenerationError;

/// The registered operation root and private launch envelope for one run.
pub struct ToolLease {
    pub execution_id: Uuid,
    pub project_path: PathBuf,
    pub launch: ManagedLaunch,
}

/// The runtime issuer and presenter for per-request tool credentials.
pub trait ToolLeaseIssuer: Send + Sync {
    fn issue(
        &self,
        session: Uuid,
        path: &Path,
        lifetime: Duration,
    ) -> BoxFut<'_, Result<ToolLease, GenerationError>>;

    fn revoke(&self, execution: Uuid) -> BoxFut<'_, Result<(), GenerationError>>;
}

/// Keep issuance, execution and revocation under a single managed lifetime.
pub async fn with_tool_lease<T, Run, Running>(
    _issuer: Arc<dyn ToolLeaseIssuer>,
    _session: Uuid,
    _path: PathBuf,
    _lifetime: Duration,
    _run: Run,
) -> Result<T, GenerationError>
where
    T: Send + 'static,
    Run: FnOnce(ToolLease) -> Running + Send + 'static,
    Running: Future<Output = Result<T, GenerationError>> + Send + 'static,
{
    Err(GenerationError::Failed("tool lease unavailable".into()))
}

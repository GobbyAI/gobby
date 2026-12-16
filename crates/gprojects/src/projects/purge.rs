//! Dormant project hard-purge core. No route or scheduled entrypoint binds it.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

/// Downstream cleanup resolved before project jobs are disabled.
pub trait PurgeCleanup: Sync {
    fn prepare(&self, project: Uuid) -> impl Future<Output = Result<(), &'static str>> + Send;
    fn drain_project_jobs(
        &self,
        project: Uuid,
        timeout: Duration,
    ) -> impl Future<Output = Result<(), &'static str>> + Send;
    fn clear_vectors(
        &self,
        project: Uuid,
        memory_ids: &[String],
    ) -> impl Future<Output = Result<(), &'static str>> + Send;
    fn clear_graph(&self, project: Uuid) -> impl Future<Output = Result<(), &'static str>> + Send;
}

/// Issues one invocation-scoped credential for the specified project.
pub trait PurgeGrants: Sync {
    type Lease: PurgeLease;

    fn issue(
        &self,
        project: Uuid,
    ) -> impl Future<Output = Result<Self::Lease, &'static str>> + Send;
}

/// Authority for one code invalidation. Implementations own revocation on drop,
/// including when the caller is cancelled during invalidation or revocation.
pub trait PurgeLease: Send + Sync {
    fn invalidate_code(&self) -> impl Future<Output = Result<(), &'static str>> + Send;
    fn revoke(self) -> impl Future<Output = Result<(), &'static str>> + Send;
}

/// The outcome of one hard-purge attempt.
pub struct PurgeOutcome;

impl PurgeOutcome {
    /// Render the dormant HTTP response contract.
    pub fn response(_outcome: Option<Self>) -> Response<Body> {
        super::Refused::detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Project purge service is unavailable",
        )
        .into_response()
    }
}

/// Run one hard-purge attempt against the hub.
pub async fn purge(
    _pool: &Arc<Pool>,
    _project_id: &str,
    _cleanup: &impl PurgeCleanup,
    _grants: Option<&impl PurgeGrants>,
) -> PurgeOutcome {
    PurgeOutcome
}

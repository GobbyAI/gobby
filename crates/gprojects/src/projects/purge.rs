//! Dormant project hard-purge core. No route or scheduled entrypoint binds it.

#[path = "purge_rows.rs"]
mod rows;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::project_fence::{ProjectFenceError, ProjectWriteFence};
use serde_json::json;
use uuid::Uuid;

use super::{Refused, reply};

// The active implementation gives both CRON draining and fence admission
// this same deadline (src/gobby/projects/purge.py).
const DRAIN_TIMEOUT: Duration = Duration::from_secs(120);
const NO_AUTHORITY: PurgeError =
    PurgeError::Failed("Project purge maintenance authority is unavailable");

/// Downstream cleanup. Port errors are safe, fixed public messages.
///
/// Irreversible work must quiesce before a future is dropped. A production
/// adapter that delegates work beyond its future requires a driver that drains
/// the work before dropping the purge future and its database guard.
pub trait PurgeCleanup: Sync {
    /// Resolve required cleaners before disabling any project jobs.
    fn prepare(&self, project: Uuid) -> impl Future<Output = Result<(), &'static str>> + Send;
    /// Disable and drain only jobs owned by this project. The final project
    /// deletion removes its job rows under the lifecycle guard.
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
/// An invalidation child must also quiesce before the purge future is dropped.
pub trait PurgeLease: Send + Sync {
    fn invalidate_code(&self) -> impl Future<Output = Result<(), &'static str>> + Send;
    fn revoke(self) -> impl Future<Output = Result<(), &'static str>> + Send;
}

/// The outcome of one hard-purge attempt.
pub struct PurgeOutcome {
    project_id: String,
    result: Result<(), PurgeError>,
}

enum PurgeError {
    NotFound,
    Protected(String),
    Failed(&'static str),
    Database,
}

impl From<TransactionError> for PurgeError {
    fn from(_: TransactionError) -> Self {
        Self::Database
    }
}

impl From<ProjectFenceError> for PurgeError {
    fn from(_: ProjectFenceError) -> Self {
        Self::Failed("Project purge could not acquire exclusive access")
    }
}

impl PurgeOutcome {
    /// Render the dormant HTTP response contract.
    pub fn response(outcome: Option<Self>) -> Response<Body> {
        let Some(Self { project_id, result }) = outcome else {
            return Refused::detail(
                StatusCode::SERVICE_UNAVAILABLE,
                "Project purge service is unavailable",
            )
            .into_response();
        };
        let (code, status, message) = match result {
            Ok(()) => (StatusCode::OK, "purged", "Project purge completed".into()),
            Err(PurgeError::NotFound) => (
                StatusCode::NOT_FOUND,
                "not_found",
                "Project not found".into(),
            ),
            Err(PurgeError::Protected(name)) => (
                StatusCode::FORBIDDEN,
                "protected",
                format!("Project '{name}' is protected"),
            ),
            Err(PurgeError::Failed(message)) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "failed", message.into())
            }
            Err(PurgeError::Database) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed",
                "Project purge could not update hub state".into(),
            ),
        };
        let detail = json!({"project_id": project_id, "status": status, "message": message});
        if code.is_success() {
            reply(code, &detail)
        } else {
            reply(code, &json!({"detail": detail}))
        }
    }
}

/// Run one hard-purge attempt against the hub.
///
/// A production caller must supervise this future through completion if any
/// bound port cannot quiesce its work before being dropped.
pub async fn purge(
    pool: &Arc<Pool>,
    project_id: &str,
    cleanup: &impl PurgeCleanup,
    grants: Option<&impl PurgeGrants>,
) -> PurgeOutcome {
    let result = match Uuid::parse_str(project_id) {
        Ok(project) => purge_project(pool, project, cleanup, grants).await,
        Err(_) => Err(PurgeError::NotFound),
    };
    PurgeOutcome {
        project_id: project_id.to_owned(),
        result,
    }
}

async fn purge_project(
    pool: &Arc<Pool>,
    project: Uuid,
    cleanup: &impl PurgeCleanup,
    grants: Option<&impl PurgeGrants>,
) -> Result<(), PurgeError> {
    rows::archive(pool, project, grants.is_some()).await?;
    let grants = grants.ok_or(NO_AUTHORITY)?;
    if rows::has_active_terminals(pool, project).await? {
        return Err(rows::ACTIVE_TERMINAL);
    }
    cleanup.prepare(project).await.map_err(PurgeError::Failed)?;
    cleanup
        .drain_project_jobs(project, DRAIN_TIMEOUT)
        .await
        .map_err(PurgeError::Failed)?;

    ProjectWriteFence::new(Arc::clone(pool))
        .exclusive_transaction(project, DRAIN_TIMEOUT, async |guard| {
            rows::guard_archived(guard, project).await?;
            let memory_ids = rows::memory_ids(pool, project).await?;
            let lease = grants.issue(project).await.map_err(PurgeError::Failed)?;
            let invalidated = lease.invalidate_code().await;
            lease.revoke().await.map_err(PurgeError::Failed)?;
            invalidated.map_err(PurgeError::Failed)?;
            cleanup
                .clear_vectors(project, &memory_ids)
                .await
                .map_err(PurgeError::Failed)?;
            cleanup
                .clear_graph(project)
                .await
                .map_err(PurgeError::Failed)?;
            rows::delete_projection_rows(pool, project).await?;
            rows::delete_project_rows(guard, project).await
        })
        .await
}

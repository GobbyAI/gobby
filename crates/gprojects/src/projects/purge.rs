//! Project hard-purge core. The native Projects route binds it with the hub-only ports of
//! [`hub`]; no scheduled entrypoint binds it.

#[path = "purge_hub.rs"]
mod hub;
#[path = "purge_rows.rs"]
mod rows;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use gobby_core::admission::scoped_get;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::project_fence::{ProjectFenceError, ProjectWriteFence};
use gobby_core::route_family::ProxiedCheck;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Refused, mutation_access, reply, repository};
use crate::services::ProjectServices;

// The active implementation gives both CRON draining and fence admission
// this same deadline (src/gobby/projects/purge.py).
const DRAIN_TIMEOUT: Duration = Duration::from_secs(120);
const NO_AUTHORITY: PurgeError =
    PurgeError::Failed("Project purge maintenance authority is unavailable");
const PURGE_COMPLETE: &str = "Project purge completed";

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

    /// Decide, inside the transaction that soft-deletes the project, whether this attempt may
    /// proceed; a refusal leaves the project live. Asked again under the final parent lock,
    /// where a refusal fails the purge before any row is hard-deleted. Required, so no grant
    /// admits by omission.
    fn admits(
        &self,
        tx: &Transaction<'_>,
        project: Uuid,
    ) -> impl Future<Output = Result<bool, TransactionError>> + Send;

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
            Ok(()) => (StatusCode::OK, "purged", PURGE_COMPLETE.into()),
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

pub(crate) fn project_in_path(path: &str) -> Option<&str> {
    path.strip_prefix(super::BELOW)?
        .strip_suffix("/purge")
        .filter(|id| !id.is_empty() && !id.contains('/'))
}

pub(crate) async fn check_proxied(
    services: &ProjectServices,
    parts: &Parts,
    project: &str,
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    use ProxiedCheck::{Mismatch, Skipped, Verified};

    if !status.is_success() {
        return Skipped;
    }
    let Ok((_, pool)) = mutation_access(Some(services), parts).await else {
        return Skipped;
    };
    let Ok(id) = Uuid::parse_str(project) else {
        return Mismatch("project ID in path".into());
    };
    // The proxied leg owns the fence and cleanup. Compare observes only the
    // committed project state, with the same scope as a project read.
    let Ok(state) = scoped_get(parts, || async {
        repository::archive_state(pool, id)
            .await
            .map(|state| Some((state, Some(id.to_string()))))
    })
    .await
    else {
        return Skipped;
    };
    if status != StatusCode::OK {
        return Mismatch("project purge response status".into());
    }
    let Ok(answer) = serde_json::from_slice::<Value>(response) else {
        return Mismatch("project purge response body".into());
    };
    let response_id = answer["project_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok());
    if response_id != Some(id) {
        return Mismatch("/project_id".into());
    }
    if answer["status"] != "purged" || answer["message"] != PURGE_COMPLETE {
        return Mismatch("project purge response outcome".into());
    }
    if id.to_string() == PERSONAL_PROJECT_ID {
        return Mismatch("protected project purge".into());
    }
    if state.into_inner().is_some() {
        return Mismatch("project remains after purge".into());
    }
    Verified
}

/// Answer an admitted `POST /api/projects/{project}/purge`. The attempt runs in its own task, so
/// a dropped request cannot cancel it between irreversible steps.
pub(crate) async fn serve(
    services: Option<&ProjectServices>,
    parts: &Parts,
    project_id: String,
) -> Response<Body> {
    let (services, pool) = match mutation_access(services, parts).await {
        Ok(access) => access,
        Err(refusal) => return *refusal,
    };
    let epoch = services.config_epoch();
    // Before the first published configuration, no store can be shown absent; answer as
    // retryable without touching the project.
    if epoch.revision == 0 {
        return Refused::detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Project purge is waiting for the active configuration",
        )
        .into_response();
    }
    let values = epoch.active_values;
    let pool = Arc::clone(pool);
    let attempt = tokio::spawn(async move {
        let grants = hub::admit(&values);
        let cleanup = hub::HubCleanup {
            pool: Arc::clone(&pool),
        };
        purge(&pool, &project_id, &cleanup, grants.as_ref()).await
    });
    match attempt.await {
        Ok(outcome) => PurgeOutcome::response(Some(outcome)),
        Err(_) => Refused::detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Project purge stopped unexpectedly",
        )
        .into_response(),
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
    rows::archive(pool, project, grants).await?;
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
            rows::delete_project_rows(guard, project, grants).await
        })
        .await
}

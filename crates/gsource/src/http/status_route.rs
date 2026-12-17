//! Dormant status dispatch with checkout and machine authority supplied by a port.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

/// Admitted identity for checkout and workspace reads.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct StatusScope {
    pub machine_id: Uuid,
    pub project_id: Option<Uuid>,
}

/// Result of resolving the selectors through the caller's admission and checkout authority.
#[derive(Clone, Debug)]
pub enum StatusTarget {
    Local {
        scope: StatusScope,
        checkout: Option<PathBuf>,
    },
    Remote {
        scope: StatusScope,
        checkout: Option<PathBuf>,
    },
    Refused {
        status: StatusCode,
        body: Value,
    },
}

/// Counts from authoritative workspace records, independent of Git status.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WorkspaceCounts {
    pub worktrees: usize,
    pub clones: usize,
}

/// Git metadata from a successful remote checkout status reply.
#[derive(Clone, Debug, Default)]
pub struct RemoteGitStatus {
    pub current_branch: Option<String>,
    pub branch_count: u64,
    pub ahead: Option<i64>,
    pub behind: Option<i64>,
}

/// Trusted admission, workspace storage and node operations supplied by the caller.
pub trait StatusPort: Sync {
    fn resolve_admitted(
        &self,
        machine_id: Option<Uuid>,
        project_id: Option<Uuid>,
    ) -> impl Future<Output = StatusTarget> + Send;

    fn workspace_counts(
        &self,
        scope: StatusScope,
    ) -> impl Future<Output = Option<WorkspaceCounts>> + Send;

    fn connected(&self, machine_id: Uuid) -> impl Future<Output = bool> + Send;

    fn remote_git_status(
        &self,
        scope: StatusScope,
        checkout: &Path,
        timeout: Duration,
    ) -> impl Future<Output = Option<RemoteGitStatus>> + Send;
}

/// Dispatch dormant source-control status requests using the supplied port.
#[derive(Default)]
pub struct StatusDispatcher {
    _private: (),
}

impl StatusDispatcher {
    pub async fn get_status(
        &self,
        port: &impl StatusPort,
        machine_id: Option<Uuid>,
        project_id: Option<Uuid>,
    ) -> (StatusCode, Value) {
        self.get_status_with_clock(port, machine_id, project_id, Instant::now)
            .await
    }

    async fn get_status_with_clock(
        &self,
        _port: &impl StatusPort,
        _machine_id: Option<Uuid>,
        _project_id: Option<Uuid>,
        _now: impl Fn() -> Instant,
    ) -> (StatusCode, Value) {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "native status dispatch unavailable"}),
        )
    }
}

#[cfg(test)]
mod tests;

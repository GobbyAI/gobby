//! Dormant status dispatch with checkout and machine authority supplied by a port.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::status::get_local_status;

const STATUS_TTL: Duration = Duration::from_secs(30);
const MAX_CACHE_SIZE: usize = 256;
const NODE_STATUS_TIMEOUT: Duration = Duration::from_secs(15);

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

    /// Return no metadata on refusal, failure, or expiry of the supplied timeout.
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
    cache: Mutex<StatusCache>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum CacheKind {
    Local,
    Remote,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CacheKey {
    kind: CacheKind,
    scope: StatusScope,
    checkout: PathBuf,
}

type GitMetadata = Map<String, Value>;

#[derive(Default)]
struct StatusCache {
    entries: HashMap<CacheKey, (Instant, GitMetadata)>,
    // A disconnect invalidates pending remote cache fills conservatively.
    remote_epoch: u64,
}

impl StatusCache {
    fn get(&self, key: &CacheKey, now: Instant) -> Option<GitMetadata> {
        let (stored, git) = self.entries.get(key)?;
        (now.saturating_duration_since(*stored) < STATUS_TTL).then(|| git.clone())
    }

    fn insert(&mut self, key: CacheKey, now: Instant, git: GitMetadata) {
        if self.entries.len() >= MAX_CACHE_SIZE {
            let mut oldest: Vec<_> = self.entries.iter().collect();
            oldest.sort_unstable_by_key(|(_, (stored, _))| *stored);
            let evictions: Vec<_> = oldest
                .into_iter()
                .take(MAX_CACHE_SIZE / 4)
                .map(|(key, _)| key.clone())
                .collect();
            for key in evictions {
                self.entries.remove(&key);
            }
        }
        self.entries.insert(key, (now, git));
    }

    fn disconnect(&mut self, machine_id: Uuid) {
        self.entries
            .retain(|key, _| key.kind != CacheKind::Remote || key.scope.machine_id != machine_id);
        self.remote_epoch = self.remote_epoch.wrapping_add(1);
    }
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
        port: &impl StatusPort,
        machine_id: Option<Uuid>,
        project_id: Option<Uuid>,
        now: impl Fn() -> Instant,
    ) -> (StatusCode, Value) {
        let (scope, checkout, mut git) = match port.resolve_admitted(machine_id, project_id).await {
            StatusTarget::Refused { status, body } => return (status, body),
            StatusTarget::Local { scope, checkout } => {
                let git = match self.local_git(scope, checkout.as_deref(), &now).await {
                    Ok(git) => git,
                    Err(response) => return response,
                };
                (scope, checkout, git)
            }
            StatusTarget::Remote { scope, checkout } => {
                if scope.project_id.is_none() {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        json!({"detail": "project_id_required"}),
                    );
                }
                let Some(checkout) = checkout else {
                    return (
                        StatusCode::NOT_FOUND,
                        json!({"detail": "checkout_unresolved"}),
                    );
                };
                let git = self.remote_git(port, scope, &checkout, &now).await;
                (scope, Some(checkout), git)
            }
        };
        let Some(counts) = port.workspace_counts(scope).await else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail": "Workspace counts unavailable"}),
            );
        };
        git.insert("worktree_count".into(), json!(counts.worktrees));
        git.insert("clone_count".into(), json!(counts.clones));
        git.insert(
            "repo_path".into(),
            json!(checkout.as_deref().map(Path::to_string_lossy)),
        );
        (StatusCode::OK, Value::Object(git))
    }

    fn cache(&self) -> MutexGuard<'_, StatusCache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn local_git(
        &self,
        scope: StatusScope,
        checkout: Option<&Path>,
        now: &impl Fn() -> Instant,
    ) -> Result<GitMetadata, (StatusCode, Value)> {
        let Some(checkout) = checkout else {
            return Ok(remote_metadata(RemoteGitStatus::default()));
        };
        let key = CacheKey {
            kind: CacheKind::Local,
            scope,
            checkout: checkout.to_path_buf(),
        };
        let observed = now();
        if let Some(git) = self.cache().get(&key, observed) {
            return Ok(git);
        }
        let (status, body) = get_local_status(Some(checkout), 0, 0).await;
        if status != StatusCode::OK {
            return Err((status, body));
        }
        let Value::Object(mut git) = body else {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail": "Git status unavailable"}),
            ));
        };
        git.retain(|field, _| {
            matches!(
                field.as_str(),
                "current_branch" | "branch_count" | "ahead" | "behind"
            )
        });
        let stored = now();
        self.cache().insert(key, stored, git.clone());
        Ok(git)
    }

    async fn remote_git(
        &self,
        port: &impl StatusPort,
        scope: StatusScope,
        checkout: &Path,
        now: &impl Fn() -> Instant,
    ) -> GitMetadata {
        let epoch = self.cache().remote_epoch;
        if !port.connected(scope.machine_id).await {
            self.cache().disconnect(scope.machine_id);
            return remote_metadata(RemoteGitStatus::default());
        }
        let key = CacheKey {
            kind: CacheKind::Remote,
            scope,
            checkout: checkout.to_path_buf(),
        };
        let observed = now();
        if let Some(git) = self.cache().get(&key, observed) {
            return git;
        }
        let Some(git) = port
            .remote_git_status(scope, checkout, NODE_STATUS_TIMEOUT)
            .await
        else {
            return remote_metadata(RemoteGitStatus::default());
        };
        let git = remote_metadata(git);
        let stored = now();
        let mut cache = self.cache();
        if cache.remote_epoch == epoch {
            cache.insert(key, stored, git.clone());
        }
        git
    }
}

fn remote_metadata(git: RemoteGitStatus) -> GitMetadata {
    [
        ("current_branch".into(), json!(git.current_branch)),
        ("branch_count".into(), json!(git.branch_count)),
        ("ahead".into(), json!(git.ahead)),
        ("behind".into(), json!(git.behind)),
    ]
    .into_iter()
    .collect()
}

#[cfg(test)]
mod tests;

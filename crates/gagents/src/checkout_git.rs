//! Git observations for managed checkout detail and merge proof.

use std::path::Path;

use gobby_core::{domain_error::DomainError, postgres_pool::Pool};
use serde_json::Value;
use uuid::Uuid;

use crate::checkout_queries::{WORKTREE_ROW, pluck};

pub(crate) use platform::{LocalGit, merge_proof};

#[cfg(unix)]
mod platform {
    use std::path::PathBuf;

    use gobby_core::git_checkout::{AheadBehind, Checkout};
    use serde_json::json;

    use super::*;
    use crate::checkout_queries::qualified;

    const MERGED: &str = "merged";

    /// Git handles for this machine's registered project and managed worktree.
    pub(crate) struct LocalGit {
        repo: Option<PathBuf>,
        worktree_exists: bool,
        worktree: Option<Checkout>,
    }

    impl LocalGit {
        pub(crate) async fn open(
            pool: &Pool,
            local: Uuid,
            row: &Value,
        ) -> Result<Self, DomainError> {
            let project = row["project_id"]
                .as_str()
                .and_then(|id| id.parse::<Uuid>().ok());
            let conn = pool.get().await.map_err(DomainError::internal)?;
            let repo = conn
                .query_opt(
                    "SELECT root_path FROM project_checkouts WHERE machine_id=$1 AND project_id=$2",
                    &[&local, &project],
                )
                .await
                .map_err(DomainError::internal)?
                .map(|row| PathBuf::from(row.get::<_, String>(0)));
            drop(conn);
            let path = row["worktree_path"].as_str().map(PathBuf::from);
            let worktree_exists = match &path {
                Some(path) => tokio::fs::try_exists(path).await.unwrap_or(false),
                None => false,
            };
            let worktree = match (&repo, &path) {
                (Some(_), Some(path)) if worktree_exists => Checkout::open(path).await.ok(),
                _ => None,
            };
            Ok(Self {
                repo,
                worktree_exists,
                worktree,
            })
        }

        pub(crate) async fn merge_state(&self, row: &Value) -> Value {
            let mut data = pluck(row, WORKTREE_ROW);
            let status = row["status"].as_str();
            let base = row["base_branch"].as_str().unwrap_or_default();
            let sha_base = sha_shaped(base);
            let repo = match &self.repo {
                Some(root) if !self.worktree_exists || sha_base => Checkout::open(root).await.ok(),
                _ => None,
            };
            let git_merged = match (&self.repo, row["branch_name"].as_str()) {
                (Some(_), Some(branch)) => {
                    let checkout = if self.worktree_exists {
                        self.worktree.as_ref()
                    } else {
                        repo.as_ref()
                    };
                    Some(match checkout {
                        Some(checkout) => checkout
                            .is_ancestor(&qualified(branch), &qualified(base))
                            .await
                            .unwrap_or(false),
                        None => false,
                    })
                }
                _ => None,
            };
            let mut state = json!({
                "source_branch": row["branch_name"],
                "target_branch": row["base_branch"],
                "stored_status": row["status"],
                "git_merged": git_merged,
                "consistent": status != Some(MERGED) || git_merged != Some(false),
            });
            if sha_base
                && let Some(repo) = &repo
                && let Ok(names) = repo.short_ref_names().await
                && !names.iter().any(|name| name == base)
            {
                state["consistent"] = json!(false);
                state["unreferenced_sha_base_ids"] = json!([row["id"]]);
            }
            data["git_merge_state"] = state;
            if status == Some(MERGED) && git_merged == Some(false) {
                data["stored_status"] = row["status"].clone();
                data["status"] = json!("active");
                data["merged_at"] = Value::Null;
                data["cleanup_after"] = Value::Null;
            }
            data
        }

        pub(crate) async fn status(&self, row: &Value) -> Value {
            let Some(worktree) = self.worktree.as_ref() else {
                return Value::Null;
            };
            let Ok(uncommitted) = worktree.has_uncommitted().await else {
                return Value::Null;
            };
            let branch = worktree.current_branch();
            let base = row["base_branch"].as_str().unwrap_or_default();
            let reference = if !base.is_empty() {
                Some(base.to_owned())
            } else if !branch.is_empty() {
                Some(format!("origin/{branch}"))
            } else {
                None
            };
            let zero = AheadBehind {
                ahead: 0,
                behind: 0,
            };
            let counts = match reference {
                Some(reference) => worktree.ahead_behind(&reference).await.unwrap_or(zero),
                None => zero,
            };
            json!({
                "has_uncommitted_changes": uncommitted,
                "commits_ahead": counts.ahead,
                "commits_behind": counts.behind,
                "current_branch": branch,
            })
        }
    }

    /// A 10–40 character hexadecimal base may be a commit rather than a named ref.
    fn sha_shaped(base: &str) -> bool {
        (10..=40).contains(&base.len()) && base.bytes().all(|byte| byte.is_ascii_hexdigit())
    }

    pub(crate) async fn merge_proof(
        repo: &Path,
        path: Option<&Path>,
        branch: &str,
        base: &str,
    ) -> Option<bool> {
        let cwd = match path {
            Some(path) if tokio::fs::try_exists(path).await.unwrap_or(false) => path,
            _ => repo,
        };
        Some(match Checkout::open(cwd).await {
            Ok(checkout) => checkout.is_ancestor(branch, base).await.unwrap_or(false),
            Err(_) => false,
        })
    }
}

#[cfg(not(unix))]
mod platform {
    use super::*;

    pub(crate) struct LocalGit;

    impl LocalGit {
        pub(crate) async fn open(
            _pool: &Pool,
            _local: Uuid,
            _row: &Value,
        ) -> Result<Self, DomainError> {
            Ok(Self)
        }

        pub(crate) async fn merge_state(&self, row: &Value) -> Value {
            pluck(row, WORKTREE_ROW)
        }

        pub(crate) async fn status(&self, _row: &Value) -> Value {
            Value::Null
        }
    }

    pub(crate) async fn merge_proof(
        _repo: &Path,
        _path: Option<&Path>,
        _branch: &str,
        _base: &str,
    ) -> Option<bool> {
        None
    }
}

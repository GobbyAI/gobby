//! Dormant merge lifecycle and verification policy.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use gobby_core::git_child::GitOutput;
use gobby_core::postgres_pool::Pool;
use gobby_core::project_metadata::MetadataRefusal;
use serde_json::{Value, json};

#[cfg(unix)]
pub(crate) mod branch_checkout;
#[cfg(unix)]
pub mod checkout_guard;
#[cfg(unix)]
mod lifecycle;
#[cfg(unix)]
pub use lifecycle::merge_status;
#[cfg(unix)]
mod landscape;
#[cfg(unix)]
mod operation;
pub(crate) mod operator;
#[cfg(unix)]
mod repository;
#[cfg(unix)]
mod resolution;
#[cfg(unix)]
mod tools;
#[cfg(unix)]
mod verification;
#[cfg(unix)]
pub use tools::{MergeFamily, MergeResolver};
#[cfg(unix)]
pub type MergeResolverSlot = std::sync::Arc<std::sync::OnceLock<std::sync::Arc<dyn MergeResolver>>>;

#[cfg(test)]
mod tests;

/// Start a deterministic merge for an admitted worktree.
pub async fn merge_start(
    pool: &Pool,
    root: &Path,
    project_id: uuid::Uuid,
    worktree_id: uuid::Uuid,
    source_branch: &str,
    target_branch: &str,
    _strategy: &str,
) -> Value {
    let Ok(root) = root.canonicalize() else {
        return json!({"success": false, "error": "Worktree not found or checkout refused"});
    };
    let Some(root) = root.to_str() else {
        return json!({"success": false, "error": "Worktree not found or checkout refused"});
    };
    let Ok(client) = pool.get().await else {
        return json!({"success": false, "error": "Failed to start merge: storage unavailable"});
    };
    let result = client.query_opt(
        "WITH latest AS (\
             SELECT r.id, r.status, r.tier_used, r.git_operation FROM merge_resolutions r \
             JOIN worktrees w ON w.id = r.worktree_id \
             WHERE w.project_id = $1 AND w.id = $2 AND w.worktree_path = $3 \
               AND r.source_branch = $4 AND r.target_branch = $5 \
             ORDER BY r.created_at DESC, r.updated_at DESC, r.id LIMIT 1\
         ) \
         SELECT r.id, r.tier_used, coalesce(jsonb_agg(jsonb_build_object('file', c.file_path) \
          ORDER BY c.created_at DESC, c.id) FILTER (WHERE c.status IS DISTINCT FROM 'resolved'), '[]') AS conflicts \
         FROM latest r \
         JOIN LATERAL (SELECT id, file_path, status, created_at FROM merge_conflicts \
                        WHERE resolution_id = r.id ORDER BY created_at DESC, id LIMIT 100) c ON true \
         WHERE r.status = 'pending' AND r.git_operation IS NULL GROUP BY r.id, r.tier_used",
        &[&project_id, &worktree_id, &root, &source_branch, &target_branch],
    ).await;
    drop(client);
    match result {
        Ok(Some(row)) => {
            let id: uuid::Uuid = row.get("id");
            let tier: Option<String> = row.get("tier_used");
            let conflicts: Vec<Value> = row
                .get::<_, Value>("conflicts")
                .as_array()
                .cloned()
                .unwrap_or_default();
            json!({"success": false, "resolution_id": id.to_string(), "tier": tier,
                   "needs_human_review": !conflicts.is_empty(), "conflicts": conflicts,
                   "resolved_files": [], "reused_resolution": true})
        }
        Ok(None) => mutation_unavailable("Merge start unavailable"),
        Err(_) => json!({"success": false, "error": "Failed to start merge: storage unavailable"}),
    }
}

/// Refuse mutation until the Git operation is bound to the resolution.
pub async fn merge_abort(_pool: &Pool, _root: &Path, _resolution_id: &str) -> Value {
    mutation_unavailable("Merge abort unavailable")
}

fn mutation_unavailable(error: &str) -> Value {
    json!({"success": false, "error": error, "error_code": "git_execution_unavailable"})
}

/// Why a Git verification command could not be run.
#[derive(Debug, PartialEq, Eq)]
pub enum GitVerificationError {
    /// The command is outside the read-only Git verification scope.
    RefusedCommand,
    /// The selected checkout has no safe Git root.
    RefusedCheckout,
    /// The Projects guard could not establish a committed policy view.
    Metadata(MetadataRefusal),
    /// Git configuration trust has yet to be established for execution.
    ExecutionUnavailable,
    /// The held Git child exceeded its deadline.
    TimedOut,
    /// The repository sets something the guard does not admit, named by section and last part.
    RefusedSetting(String),
    /// The merge would add, change or remove the tracked link at this path.
    RefusedLink(String),
}

/// Check the dormant Git status policy without starting a process.
pub fn verify_git(
    root: &Path,
    args: &[OsString],
    timeout: Duration,
) -> Result<GitOutput, GitVerificationError> {
    match args {
        [status] if status == "status" => {}
        [status, format] if status == "status" && format == "--porcelain" => {}
        _ => return Err(GitVerificationError::RefusedCommand),
    }
    #[cfg(unix)]
    {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(GitVerificationError::ExecutionUnavailable);
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| GitVerificationError::ExecutionUnavailable)?;
        let argv: Vec<_> = args.iter().filter_map(|s| s.to_str()).collect();
        runtime.block_on(async {
            let root = root
                .canonicalize()
                .map_err(|_| GitVerificationError::RefusedCheckout)?;
            repository::Repository::open(&root, timeout)
                .await?
                .run(&argv)
                .await
        })
    }
    #[cfg(not(unix))]
    Err(GitVerificationError::ExecutionUnavailable)
}

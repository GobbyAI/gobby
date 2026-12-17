//! Worktree detail reads: one stored row with its Git merge state, and for `get_worktree` the
//! checkout's status. Git runs only through the bounded [`Checkout`] seam.

use std::path::PathBuf;

use gobby_core::{
    domain_error::DomainError,
    git_checkout::{AheadBehind, Checkout},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Reader, Reference, failure, pluck};

/// The fields Python's `Worktree.to_dict` answers, in its order.
pub(crate) const ROW: &[&str] = &[
    "id",
    "project_id",
    "machine_id",
    "task_id",
    "branch_name",
    "worktree_path",
    "base_branch",
    "agent_session_id",
    "status",
    "created_at",
    "updated_at",
    "last_activity_at",
    "merged_at",
    "merge_state",
    "cleanup_after",
    "workspace_role",
];

const MERGED: &str = "merged";

/// Python resolves and reads the worktree id across projects; only the caller's own
/// authorization (machine owner, browser project scope) narrows it.
pub(super) async fn get(reader: &Reader<'_>, arguments: &Value) -> Result<Value, DomainError> {
    let Some(reference) = arguments["worktree_id"].as_str() else {
        return Ok(failure("Missing or invalid worktree_id"));
    };
    let id = match resolve(reader, reference).await? {
        Ok(id) => id,
        Err(message) => return Ok(failure(message)),
    };
    let conn = reader.pool.get().await.map_err(DomainError::internal)?;
    let row: Option<Value> = conn
        .query_opt(
            "SELECT to_jsonb(w) FROM worktrees w JOIN machines m ON m.id=w.machine_id WHERE w.id=$1 AND ($2::uuid IS NULL OR m.owner_user_id=$2) AND ($3::uuid IS NULL OR w.project_id=$3)",
            &[&id, &reader.owner, &reader.confined_project],
        )
        .await
        .map_err(DomainError::internal)?
        .map(|row| row.get(0));
    drop(conn);
    let Some(row) = row else {
        return Ok(failure(format!("Worktree '{id}' not found")));
    };
    // Another machine's checkout answers from its row alone, as the hub's remote get does.
    if row["machine_id"]
        .as_str()
        .and_then(|id| id.parse::<Uuid>().ok())
        != Some(reader.local)
    {
        return Ok(json!({"worktree":pluck(&row, ROW),"git_status":null}));
    }
    let local = LocalGit::open(reader, &row).await?;
    let git_status = match &local.worktree {
        Some(worktree) => status(worktree, &row).await,
        None => Value::Null,
    };
    Ok(json!({"worktree":local.merge_state(&row).await,"git_status":git_status}))
}

pub(super) async fn by_task(
    reader: &Reader<'_>,
    project: Uuid,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let Some(reference) = arguments["task_id"].as_str() else {
        return Ok(failure("Missing or invalid task_id"));
    };
    reader.machine(None).await?;
    let task = match reader.reference(Reference::Task, project, reference).await {
        Ok(id) => id,
        Err(error) => return Ok(failure(error.message())),
    };
    let conn = reader.pool.get().await.map_err(DomainError::internal)?;
    let row: Option<Value> = conn
        .query_opt(
            "SELECT to_jsonb(w) FROM worktrees w WHERE w.project_id=$1 AND w.machine_id=$2 AND w.task_id=$3 AND w.status IS DISTINCT FROM 'deleting' AND ($4::uuid IS NULL OR EXISTS (SELECT 1 FROM machines m WHERE m.id=$2 AND m.owner_user_id=$4)) ORDER BY CASE w.status WHEN 'active' THEN 0 WHEN 'stale' THEN 1 WHEN 'merged' THEN 2 WHEN 'abandoned' THEN 3 ELSE 4 END, w.updated_at DESC, w.created_at DESC LIMIT 1",
            &[&project, &reader.local, &task, &reader.owner],
        )
        .await
        .map_err(DomainError::internal)?
        .map(|row| row.get(0));
    drop(conn);
    let Some(row) = row else {
        return Ok(json!({"worktree":null}));
    };
    let local = LocalGit::open(reader, &row).await?;
    Ok(json!({"worktree":local.merge_state(&row).await}))
}

/// A full UUID, else a unique id prefix among all worktrees the caller may read, as Python's
/// `resolve_reference` takes it. The inner error is the caller-facing refusal.
async fn resolve(
    reader: &Reader<'_>,
    reference: &str,
) -> Result<Result<Uuid, String>, DomainError> {
    let reference = reference.trim();
    if let Ok(id) = Uuid::parse_str(reference) {
        return Ok(Ok(id));
    }
    let not_found = || Err(format!("Worktree '{reference}' not found"));
    if reference.is_empty()
        || !reference
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Ok(not_found());
    }
    let conn = reader.pool.get().await.map_err(DomainError::internal)?;
    let rows = conn
        .query(
            "SELECT w.id FROM worktrees w JOIN machines m ON m.id=w.machine_id WHERE starts_with(w.id::text, $1) AND ($2::uuid IS NULL OR m.owner_user_id=$2) AND ($3::uuid IS NULL OR w.project_id=$3) ORDER BY w.id LIMIT 2",
            &[&reference, &reader.owner, &reader.confined_project],
        )
        .await
        .map_err(DomainError::internal)?;
    let ids: Vec<Uuid> = rows.iter().map(|row| row.get(0)).collect();
    Ok(match ids.as_slice() {
        [id] => Ok(*id),
        [] => not_found(),
        [first, second, ..] => Err(format!(
            "Ambiguous worktree reference '{reference}' matches: {first}, {second}. Pass the full worktree UUID to disambiguate."
        )),
    })
}

/// The Git a local worktree row is read with: its project's checkout on this machine, standing
/// in for Python's project Git manager, and the worktree's own checkout when its path exists.
struct LocalGit {
    repo: Option<PathBuf>,
    worktree_exists: bool,
    worktree: Option<Checkout>,
}

impl LocalGit {
    async fn open(reader: &Reader<'_>, row: &Value) -> Result<Self, DomainError> {
        let project = row["project_id"]
            .as_str()
            .and_then(|id| id.parse::<Uuid>().ok());
        let conn = reader.pool.get().await.map_err(DomainError::internal)?;
        let repo = conn
            .query_opt(
                "SELECT root_path FROM project_checkouts WHERE machine_id=$1 AND project_id=$2",
                &[&reader.local, &project],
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

    /// The row as Python's `worktree_dict_with_git_merge_state` answers it.
    async fn merge_state(&self, row: &Value) -> Value {
        let mut data = pluck(row, ROW);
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
}

/// Python's `get_worktree_status` for the worktree checkout, as `get_worktree` reports it.
async fn status(worktree: &Checkout, row: &Value) -> Value {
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

/// A branch name fully qualified, so short-ref ambiguity cannot leak in.
pub(crate) fn qualified(branch: &str) -> String {
    if branch.starts_with("refs/") {
        branch.to_owned()
    } else if branch.starts_with("origin/") {
        format!("refs/remotes/{branch}")
    } else {
        format!("refs/heads/{branch}")
    }
}

/// A 10-to-40 character hex string, the shape of a commit id stored as a base.
fn sha_shaped(base: &str) -> bool {
    (10..=40).contains(&base.len()) && base.bytes().all(|byte| byte.is_ascii_hexdigit())
}

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::git_child::{GitExit, GitOutput, run_git};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::checked_git_root;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const CONFLICT_LIST_LIMIT: i64 = 100;

#[derive(Debug)]
enum LifecycleError {
    Missing,
    Checkout,
    Git,
    Store,
}

impl From<TransactionError> for LifecycleError {
    fn from(_: TransactionError) -> Self {
        Self::Store
    }
}

struct LockedResolution {
    row: Value,
    path: PathBuf,
}

async fn lock_resolution(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<LockedResolution, LifecycleError> {
    let row = tx
        .query_opt(
            "SELECT to_jsonb(r) - 'git_operation' AS resolution, w.worktree_path\n\
             FROM merge_resolutions r JOIN worktrees w ON w.id = r.worktree_id\n\
             WHERE r.id = $1 FOR UPDATE OF r",
            &[&id],
        )
        .await?
        .ok_or(LifecycleError::Missing)?;
    let path = row
        .try_get::<_, String>("worktree_path")
        .map_err(|_| LifecycleError::Store)?;
    Ok(LockedResolution {
        row: row
            .try_get("resolution")
            .map_err(|_| LifecycleError::Store)?,
        path: PathBuf::from(path),
    })
}

fn checkout(requested: &Path, stored: &Path) -> Result<PathBuf, LifecycleError> {
    let root = checked_git_root(requested).ok_or(LifecycleError::Checkout)?;
    if stored.canonicalize().ok().as_deref() != Some(root.as_path()) {
        return Err(LifecycleError::Checkout);
    }
    Ok(root)
}

fn git(root: &Path, args: &[&str], timeout: Duration) -> Result<GitOutput, LifecycleError> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    run_git(root, &args, None, timeout).map_err(|_| LifecycleError::Git)
}

fn lifecycle_error(error: LifecycleError, id: Uuid) -> Value {
    let message = match error {
        LifecycleError::Missing => format!("Resolution '{id}' not found"),
        LifecycleError::Checkout => "Worktree not found or checkout refused".into(),
        LifecycleError::Git => "Git conflict status unavailable: Git operation failed".into(),
        LifecycleError::Store => "Failed to read merge status: storage unavailable".into(),
    };
    json!({"success": false, "error": message})
}

fn resolution_id(value: &str) -> Result<Uuid, Value> {
    if value.is_empty() {
        return Err(json!({"success": false, "error": "resolution_id is required"}));
    }
    Uuid::parse_str(value).map_err(|_| json!({"success": false, "error": "Invalid resolution ID"}))
}

struct LiveConflict {
    path: String,
    ours: Option<String>,
    theirs: Option<String>,
}

fn first_hunk(text: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    lines.find(|line| labelled_marker(line, "<<<<<<<"))?;
    let mut ours = Vec::new();
    loop {
        let line = lines.next()?;
        if labelled_marker(line, "|||||||") {
            lines.find(|line| line.trim_end() == "=======")?;
            break;
        }
        if line.trim_end() == "=======" {
            break;
        }
        ours.push(line);
    }
    let mut theirs = Vec::new();
    loop {
        let line = lines.next()?;
        if labelled_marker(line, ">>>>>>>") {
            return Some((ours.join("\n"), theirs.join("\n")));
        }
        theirs.push(line);
    }
}

fn labelled_marker(line: &str, prefix: &str) -> bool {
    line.strip_prefix(prefix)
        .is_some_and(|label| label.starts_with(char::is_whitespace))
}

fn live_conflicts(requested: &Path, stored: &Path) -> Result<Vec<LiveConflict>, LifecycleError> {
    let root = checkout(requested, stored)?;
    let output = git(
        &root,
        &[
            "-c",
            "core.fsmonitor=false",
            "--no-optional-locks",
            "ls-files",
            "--unmerged",
            "-z",
        ],
        GIT_TIMEOUT,
    )?;
    if output.status != GitExit::Code(0) {
        return Err(LifecycleError::Git);
    }
    let paths = std::str::from_utf8(&output.stdout).map_err(|_| LifecycleError::Git)?;
    let mut unmerged_paths = std::collections::BTreeSet::new();
    for entry in paths.split_terminator('\0') {
        let (_, path) = entry.split_once('\t').ok_or(LifecycleError::Git)?;
        unmerged_paths.insert(path);
    }
    Ok(unmerged_paths
        .into_iter()
        .map(|path| {
            let file = root
                .join(path)
                .canonicalize()
                .ok()
                .filter(|file| file.starts_with(&root) && file.is_file());
            let hunk = file
                .and_then(|file| std::fs::read_to_string(file).ok())
                .and_then(|contents| first_hunk(&contents));
            let (ours, theirs) =
                hunk.map_or((None, None), |(ours, theirs)| (Some(ours), Some(theirs)));
            LiveConflict {
                path: path.to_owned(),
                ours,
                theirs,
            }
        })
        .collect())
}

async fn hydrate(
    tx: &Transaction<'_>,
    id: Uuid,
    conflicts: Vec<LiveConflict>,
) -> Result<(), LifecycleError> {
    let namespace = Uuid::new_v5(&Uuid::NAMESPACE_URL, b"gobby:merge_conflicts");
    for conflict in conflicts {
        let updated = tx
            .execute(
                "UPDATE merge_conflicts SET\n\
                 ours_content = coalesce(ours_content, $3),\n\
                 theirs_content = coalesce(theirs_content, $4),\n\
                 status = CASE WHEN resolved_content IS NULL THEN 'pending' ELSE status END,\n\
                 updated_at = now()\n\
             WHERE resolution_id = $1 AND file_path = $2",
                &[&id, &conflict.path, &conflict.ours, &conflict.theirs],
            )
            .await?;
        if updated == 0 {
            let row_id = Uuid::new_v5(&namespace, format!("{id}{}", conflict.path).as_bytes());
            tx.execute(
                "INSERT INTO merge_conflicts (id, resolution_id, file_path, ours_content, theirs_content)\n\
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT (id) DO NOTHING",
                &[&row_id, &id, &conflict.path, &conflict.ours, &conflict.theirs],
            ).await?;
        }
    }
    Ok(())
}

fn redact_content(
    row: &mut serde_json::Map<String, Value>,
    content: &str,
    present: &str,
    length: &str,
) {
    let value = row.remove(content);
    let text = value.as_ref().and_then(Value::as_str);
    row.insert(present.into(), json!(text.is_some()));
    row.insert(
        length.into(),
        json!(text.map_or(0, |text| text.chars().count())),
    );
}

/// Read the resolution and reconcile its conflict rows against the selected checkout.
pub async fn merge_status(pool: &Pool, root: &Path, id: &str, include_content: bool) -> Value {
    let id = match resolution_id(id) {
        Ok(id) => id,
        Err(reply) => return reply,
    };
    let result = pool.transaction(None, async |tx| {
        let LockedResolution { mut row, path } = lock_resolution(tx, id).await?;
        let root = root.to_owned();
        let live = tokio::task::spawn_blocking(move || live_conflicts(&root, &path))
            .await
            .map_err(|_| LifecycleError::Git)??;
        hydrate(tx, id, live).await?;
        let stored = tx.query(
            "SELECT to_jsonb(c) AS conflict FROM merge_conflicts c\n\
             WHERE resolution_id = $1 ORDER BY created_at DESC LIMIT $2",
            &[&id, &CONFLICT_LIST_LIMIT],
        ).await?;
        let mut conflicts = Vec::with_capacity(stored.len());
        let mut pending = 0;
        let mut resolved = 0;
        for conflict in stored {
            let mut value: Value = conflict.try_get("conflict").map_err(|_| LifecycleError::Store)?;
            match value["status"].as_str() {
                Some("pending") => pending += 1,
                Some("resolved") => resolved += 1,
                _ => {}
            }
            if !include_content {
                let fields = value.as_object_mut().ok_or(LifecycleError::Store)?;
                redact_content(fields, "ours_content", "has_ours_content", "ours_content_length");
                redact_content(fields, "theirs_content", "has_theirs_content", "theirs_content_length");
                redact_content(fields, "resolved_content", "has_resolved_content", "resolved_content_length");
            }
            conflicts.push(value);
        }
        if pending > 0 && row["status"] == "resolved" {
            let updated = tx.query_one(
                "UPDATE merge_resolutions r SET status = 'pending', updated_at = now() WHERE id = $1 RETURNING to_jsonb(r) - 'git_operation' AS resolution",
                &[&id],
            ).await?;
            row = updated.try_get("resolution").map_err(|_| LifecycleError::Store)?;
        }
        Ok(json!({"success": true, "resolution": row, "conflicts": conflicts, "pending_count": pending, "resolved_count": resolved}))
    }).await;
    result.unwrap_or_else(|error| lifecycle_error(error, id))
}

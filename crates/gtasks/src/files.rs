//! Affected-file, overlap and artifact reads.
//!
//! Ports `get_affected_files` and `find_file_overlaps`
//! (`mcp_proxy/tools/tasks/_affected_files.py:250-309`, `storage/task_affected_files.py:43-200`)
//! and `get_artifacts` (`mcp_proxy/tools/tasks/_artifacts.py:30-51,293-299`). Callers pass task
//! ids already resolved by `detail::resolve_mcp_task_reference`.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Error, Row};

use crate::model::timestamp;

/// Return `{"task_id", "count", "files"}` with files ordered by path.
pub async fn get_affected_files(client: &Client, task_id: &str) -> Result<Value, Error> {
    let rows = client
        .query(
            "SELECT id, task_id::text AS task_id, file_path, annotation_source, created_at
             FROM task_affected_files WHERE task_id = $1::text::uuid ORDER BY file_path",
            &[&task_id],
        )
        .await?;
    let files = rows
        .iter()
        .map(|row| {
            Ok(json!({
                "id": row.try_get::<_, i32>("id")?,
                "task_id": row.try_get::<_, String>("task_id")?,
                "file_path": row.try_get::<_, String>("file_path")?,
                "annotation_source": row.try_get::<_, String>("annotation_source")?,
                "created_at": timestamp(row, "created_at")?,
            }))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(json!({"task_id": task_id, "count": files.len(), "files": files}))
}

/// Return `{"task_count", "overlapping_pairs", "overlaps"}` for resolved task ids. Each pair
/// orders its ids, and pairs appear in the path order of their first shared file.
pub async fn find_file_overlaps(client: &Client, task_ids: &[&str]) -> Result<Value, Error> {
    let mut pairs: Vec<((String, String), Vec<String>)> = Vec::new();
    if task_ids.len() >= 2 {
        let ids: Vec<String> = task_ids.iter().map(|id| (*id).to_owned()).collect();
        let rows = client
            .query(
                "SELECT task_id::text, file_path FROM task_affected_files
                 WHERE task_id = ANY($1::text[]::uuid[]) ORDER BY file_path",
                &[&ids],
            )
            .await?;
        // Group consecutive rows by path; the query orders them by path.
        let mut files: Vec<(String, BTreeSet<String>)> = Vec::new();
        for row in &rows {
            let task: String = row.try_get(0)?;
            let path: String = row.try_get(1)?;
            match files.last_mut() {
                Some((last, tasks)) if *last == path => {
                    tasks.insert(task);
                }
                _ => files.push((path, BTreeSet::from([task]))),
            }
        }
        for (path, tasks) in files {
            let tasks: Vec<String> = tasks.into_iter().collect();
            for (index, first) in tasks.iter().enumerate() {
                for second in &tasks[index + 1..] {
                    let key = (first.clone(), second.clone());
                    match pairs.iter_mut().find(|(pair, _)| *pair == key) {
                        Some((_, shared)) => shared.push(path.clone()),
                        None => pairs.push((key, vec![path.clone()])),
                    }
                }
            }
        }
    }
    let overlaps: Vec<Value> = pairs
        .into_iter()
        .map(|((task_a, task_b), shared)| {
            json!({
                "task_a": task_a,
                "task_b": task_b,
                "shared_files": shared,
                "overlap_count": shared.len(),
            })
        })
        .collect();
    Ok(json!({
        "task_count": task_ids.len(),
        "overlapping_pairs": overlaps.len(),
        "overlaps": overlaps,
    }))
}

/// Return the stored artifact fields, or `{}` when the task has no artifact row.
pub async fn get_artifacts(client: &Client, task_id: &str) -> Result<Value, Error> {
    let Some(row) = client.query_opt(ARTIFACTS_SELECT, &[&task_id]).await? else {
        return Ok(json!({}));
    };
    Ok(Value::Object(artifact_payload(&row)?))
}

/// The one artifact row read, shared by `get_artifacts` and the annotation writes.
pub(crate) const ARTIFACTS_SELECT: &str = "SELECT plan_file_path, plan_file_hash, worktree_path,
        worktree_id::text AS worktree_id, clone_path, clone_id::text AS clone_id,
        base_commit_sha, target_branch, integration_branch,
        integration_workspace_id::text AS integration_workspace_id,
        integration_clone_id::text AS integration_clone_id,
        expansion_run_id::text AS expansion_run_id, expansion_attempts,
        plan_enhancement_rounds, plan_enhancement_rounds_completed, plan_enhancement_converged
     FROM task_artifacts WHERE task_id = $1::text::uuid";

/// Text artifact columns; the `uuid` ones are stored as `uuid`.
pub(crate) const ARTIFACT_TEXT_FIELDS: [&str; 12] = [
    "plan_file_path",
    "plan_file_hash",
    "worktree_path",
    "worktree_id",
    "clone_path",
    "clone_id",
    "base_commit_sha",
    "target_branch",
    "integration_branch",
    "integration_workspace_id",
    "integration_clone_id",
    "expansion_run_id",
];
pub(crate) const ARTIFACT_INT_FIELDS: [&str; 3] = [
    "expansion_attempts",
    "plan_enhancement_rounds",
    "plan_enhancement_rounds_completed",
];
pub(crate) const ARTIFACT_BOOL_FIELD: &str = "plan_enhancement_converged";

/// One [`ARTIFACTS_SELECT`] row as the `get_artifacts` payload.
pub(crate) fn artifact_payload(row: &Row) -> Result<Map<String, Value>, Error> {
    let mut fields = Map::new();
    for key in ARTIFACT_TEXT_FIELDS {
        fields.insert(key.into(), json!(row.try_get::<_, Option<String>>(key)?));
    }
    for key in ARTIFACT_INT_FIELDS {
        fields.insert(key.into(), json!(row.try_get::<_, i32>(key)?));
    }
    fields.insert(
        ARTIFACT_BOOL_FIELD.into(),
        json!(row.try_get::<_, bool>(ARTIFACT_BOOL_FIELD)?),
    );
    Ok(fields)
}

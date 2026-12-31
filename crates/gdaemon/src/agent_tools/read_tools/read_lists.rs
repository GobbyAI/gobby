//! Agent list selection and response fields.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_agents::{run_detail_route::read_runs, runs::RunReadError};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::read_payload::liveness;

pub(super) const LIST_LIMIT: i64 = 100;
pub(super) const COMPACT_LIMIT: i64 = 500;

pub(super) struct Selection<'a> {
    pub(super) parent: Option<Uuid>,
    pub(super) task: Option<Uuid>,
    pub(super) status: Option<&'a str>,
    pub(super) active_only: bool,
    pub(super) oldest_start_first: bool,
    pub(super) limit: i64,
}

pub(super) async fn runs(
    tx: &Transaction<'_>,
    input: Selection<'_>,
) -> Result<Vec<Value>, RunReadError> {
    let ordering = if input.oldest_start_first {
        "started_at ASC, id ASC"
    } else {
        "created_at DESC"
    };
    let query = format!(
        "SELECT id FROM agent_runs WHERE
             ($1::uuid IS NULL OR parent_session_id = $1)
             AND ($2::uuid IS NULL OR task_id = $2)
             AND ($3::text IS NULL OR status = $3)
             AND (NOT $4::bool OR status IN ('running', 'pending') OR ($1::uuid IS NULL AND status = 'queued'))
         ORDER BY {ordering} LIMIT $5"
    );
    let ids: Vec<Uuid> = tx
        .query(
            &query,
            &[
                &input.parent,
                &input.task,
                &input.status,
                &input.active_only,
                &input.limit,
            ],
        )
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()
        .map_err(TransactionError::from)?;
    let mut by_id: HashMap<_, _> = read_runs(tx, &ids)
        .await?
        .into_iter()
        .map(|(id, run, _)| (id, run))
        .collect();
    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

pub(super) async fn stats(tx: &Transaction<'_>) -> Result<Value, TransactionError> {
    let row = tx.query_one(
        "WITH active AS (
             SELECT parent_session_id FROM agent_runs WHERE status IN ('queued', 'running', 'pending')
             ORDER BY started_at ASC, id ASC LIMIT $1
         )
         SELECT (SELECT count(*) FROM active),
                (SELECT count(*) FROM (SELECT DISTINCT parent_session_id FROM active) AS parents)",
        &[&LIST_LIMIT],
    ).await?;
    let count: i64 = row.try_get(0)?;
    let parents: i64 = row.try_get(1)?;
    Ok(json!({"success": true, "total": count, "by_parent_count": parents}))
}

pub(super) fn row(run: &Value) -> Value {
    let metadata = &run["resume_metadata_json"];
    let mut payload = liveness(run);
    for key in [
        "run_id",
        "agent_name",
        "status",
        "started_at",
        "tool_calls_count",
        "turns_used",
    ] {
        payload.insert(key.into(), run[key].clone());
    }
    let task_ref = if truthy(&metadata["task_ref"]) {
        &metadata["task_ref"]
    } else {
        &run["task_id"]
    };
    payload.insert("task_ref".into(), task_ref.clone());
    payload.insert("branch_name".into(), metadata["branch_name"].clone());
    let placement = &metadata["placement"];
    let seat = if truthy(&placement["workspace_id"]) && truthy(&placement["title"]) {
        json!({"workspace": placement["workspace_id"], "title": placement["title"]})
    } else {
        Value::Null
    };
    payload.insert("seat".into(), seat);
    Value::Object(payload)
}

pub(super) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(value) => !value.is_empty(),
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
        Value::Bool(true) => true,
    }
}

/// The compact coordinator view pages by run identity, not by the underlying query order.
pub(super) async fn compact(
    tx: &Transaction<'_>,
    mut runs: Vec<Value>,
    offset: i64,
) -> Result<Value, RunReadError> {
    const PAGE_BYTES: usize = 14_000;
    let children: Vec<_> = runs
        .iter()
        .filter_map(|run| super::uuid_of(&run["child_session_id"]))
        .collect();
    let children = children.as_slice();
    let sessions = labels(tx, children).await?;
    let claims = claims(tx, children).await?;
    let worktrees = worktree_paths(tx, &runs).await?;
    runs.sort_by(|left, right| left["run_id"].as_str().cmp(&right["run_id"].as_str()));
    let offset = usize::try_from(offset).unwrap_or(usize::MAX);
    let mut result = json!({
        "success": true,
        "columns": ["session", "role", "seat", "worktree", "status", "wait_kind", "last_progress_at",
                    "progress_age_seconds", "stall_suspected", "claims"],
        "rows": [], "count": 0, "total": runs.len(), "next_offset": null,
        "claim_columns": ["ref", "title", "claimed_at", "path"],
        "claims_source": "current task owner; first recorded session claim",
    });
    for (index, run) in runs.iter().enumerate().skip(offset) {
        let child = super::uuid_of(&run["child_session_id"]);
        let label = child
            .and_then(|id| sessions.get(&id))
            .map_or_else(|| run["child_session_id"].clone(), |label| json!(label));
        let claims = child.and_then(|id| claims.get(&id));
        let path = run["worktree_id"]
            .as_str()
            .and_then(|id| worktrees.get(id))
            .map_or_else(
                || {
                    claims
                        .filter(|claims| !claims.worktrees.is_empty())
                        .map_or(Value::Null, |claims| json!(claims.worktrees))
                },
                |path| json!(path),
            );
        let status = if truthy(&run["child_status"]) {
            &run["child_status"]
        } else {
            &run["status"]
        };
        let compact_row = json!([
            label,
            run["agent_name"],
            row(run)["seat"]["title"],
            path,
            status,
            run["wait_kind"],
            run["last_progress_at"],
            run["progress_age_seconds"],
            run["stall_suspected"],
            claims.map_or(&[][..], |claims| claims.rows.as_slice())
        ]);
        let count = index - offset + 1;
        if let Some(rows) = result["rows"].as_array_mut() {
            rows.push(compact_row);
        }
        result["count"] = json!(count);
        if pretty_ascii_len(&result) >= PAGE_BYTES {
            if count == 1 {
                return Ok(
                    json!({"success": false, "error": "One seat exceeds compact page budget", "session": label}),
                );
            }
            if let Some(rows) = result["rows"].as_array_mut() {
                rows.pop();
            }
            result["count"] = json!(count - 1);
            result["next_offset"] = json!(index);
            break;
        }
    }
    Ok(result)
}

fn pretty_ascii_len(value: &Value) -> usize {
    serde_json::to_string_pretty(value).map_or(usize::MAX, |encoded| {
        encoded
            .chars()
            .map(|ch| {
                if ch.is_ascii() && ch != '\u{7f}' {
                    1
                } else {
                    6 * ch.len_utf16()
                }
            })
            .sum()
    })
}

async fn labels(
    tx: &Transaction<'_>,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, String>, TransactionError> {
    tx.query(
        "SELECT id, '#' || seq_num::text FROM sessions WHERE id = ANY($1) AND seq_num <> 0",
        &[&ids],
    )
    .await?
    .iter()
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .collect()
}

async fn worktree_paths(
    tx: &Transaction<'_>,
    runs: &[Value],
) -> Result<HashMap<String, String>, TransactionError> {
    let ids: Vec<_> = runs
        .iter()
        .filter_map(|run| run["worktree_id"].as_str())
        .collect();
    tx.query(
        "SELECT id::text, worktree_path FROM worktrees WHERE id::text = ANY($1)",
        &[&ids],
    )
    .await?
    .iter()
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .collect()
}

#[derive(Default)]
struct Claims {
    worktrees: BTreeSet<String>,
    rows: Vec<Value>,
}

async fn claims(
    tx: &Transaction<'_>,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, Claims>, TransactionError> {
    let query = "SELECT t.claimed_by_session_id,
         CASE WHEN t.seq_num <> 0 THEN '#' || t.seq_num::text ELSE t.id::text END,
         t.title, st.created_at, t.path_cache, owned_tree.worktree_path
     FROM tasks t
     LEFT JOIN session_tasks st ON st.task_id = t.id AND st.session_id = t.claimed_by_session_id
         AND st.action = 'claimed'
     LEFT JOIN LATERAL (
         WITH RECURSIVE ancestry AS (
             SELECT t.id, t.parent_task_id, 0 AS depth, ARRAY[t.id] AS visited
             UNION ALL
             SELECT parent.id, parent.parent_task_id, ancestry.depth+1, ancestry.visited || parent.id
             FROM tasks parent JOIN ancestry ON parent.id = ancestry.parent_task_id
             WHERE parent.project_id = t.project_id AND NOT parent.id = ANY(ancestry.visited)
         )
         SELECT registry.worktree_path FROM ancestry
         JOIN task_artifacts artifacts ON artifacts.task_id = ancestry.id
         JOIN worktrees registry ON registry.id::text = artifacts.worktree_id::text AND registry.project_id = t.project_id
         ORDER BY ancestry.depth LIMIT 1
     ) owned_tree ON TRUE
     WHERE t.claimed_by_session_id = ANY($1) AND t.closed_at IS NULL
     ORDER BY t.seq_num, t.id";
    let mut by_session: HashMap<Uuid, Claims> = HashMap::new();
    for row in tx.query(query, &[&ids]).await? {
        let session = by_session.entry(row.try_get(0)?).or_default();
        let timestamp: Option<DateTime<Utc>> = row.try_get(3)?;
        let timestamp = timestamp.map(|stamp| {
            let precision = if stamp.timestamp_subsec_micros() == 0 {
                SecondsFormat::Secs
            } else {
                SecondsFormat::Micros
            };
            stamp.to_rfc3339_opts(precision, false)
        });
        session.rows.push(json!([
            row.try_get::<_, String>(1)?,
            row.try_get::<_, String>(2)?,
            timestamp,
            row.try_get::<_, Option<String>>(4)?
        ]));
        if let Some(path) = row.try_get::<_, Option<String>>(5)? {
            session.worktrees.insert(path);
        }
    }
    Ok(by_session)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn compact_page_counts_bytes_like_python_ascii_json() {
        let row = json!({"row": "\u{7f}é🙂"});
        assert_eq!(super::pretty_ascii_len(&row), 39);
    }
}

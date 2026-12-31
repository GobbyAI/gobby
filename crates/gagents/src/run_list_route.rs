//! `GET /api/agents/runs`, Python's `list_agent_runs` and `load_agent_runs`
//! (src/gobby/servers/routes/agents.py:641-711), dormant until the agents family activates.
//!
//! The runs are the ones [`run_list_in`] selects, newest first; each is then projected from
//! its stored row in the same snapshot, as Python's list query does
//! (src/gobby/storage/agents/_selectors.py:30-165, 209-226), with the child session's usage
//! merged in (`_batch_load_session_info`, agents.py:76-121) and the liveness keys derived
//! from its child, attention, coordination and subscription joins (`crate::run_liveness`).

use std::{
    collections::HashMap,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use axum::{
    body::Body,
    http::{Response, StatusCode, header},
};
use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::{
    domain_error::{DomainError, DomainErrorClass, http},
    postgres_pool::{Pool, TransactionError},
};
use gobby_sessions::lineage::nearest_live_parent_ids;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    run_liveness::{LivenessInputs, insert_liveness},
    run_reads::run_list_in,
    run_sandbox_record::{LISTING_READ_BUDGET_BYTES, sandbox_list_record},
    runs::{RunReadError, RunStatus, store::HubRuns},
};

/// Python's `limit: int = Query(50, ge=1, le=200)`.
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

/// The listed columns of each selected run. The live counts follow Python's: an active run
/// counts from its child session, from its parent when it has no child row, then from its
/// own stored count. The usage object is NULL when the child row is missing. The running list
/// (`crate::running_route`) projects its runs through the same columns.
pub(crate) const LISTED: &str = "SELECT ar.id,
       jsonb_build_object(
           'run_id', ar.id, 'id', ar.id, 'session_id', ar.child_session_id,
           'parent_session_id', ar.parent_session_id, 'machine_id', ar.machine_id,
           'child_session_id', ar.child_session_id, 'claimed_session_id', ar.claimed_session_id,
           'workflow_name', ar.workflow_name, 'agent_name', ar.agent_name,
           'provider', ar.provider, 'model', ar.model, 'is_local', COALESCE(ar.is_local, FALSE),
           'requested_reasoning_effort', ar.requested_reasoning_effort,
           'effective_reasoning_effort', ar.effective_reasoning_effort,
           'reasoning_required', ar.reasoning_required, 'reasoning_status', ar.reasoning_status,
           'reasoning_message', ar.reasoning_message, 'status', ar.status,
           'tool_calls_count', CASE WHEN ar.status IN ('queued', 'pending', 'running')
               THEN COALESCE(child_s.tool_call_count,
                             CASE WHEN child_s.id IS NULL THEN parent_s.tool_call_count END,
                             ar.tool_calls_count, 0)
               ELSE COALESCE(ar.tool_calls_count, 0) END,
           'turns_used', CASE WHEN ar.status IN ('queued', 'pending', 'running')
               THEN COALESCE(child_s.turn_count,
                             CASE WHEN child_s.id IS NULL THEN parent_s.turn_count END,
                             ar.turns_used, 0)
               ELSE COALESCE(ar.turns_used, 0) END,
           'task_id', ar.task_id, 'pid', ar.pid, 'terminal_id', ar.terminal_id,
           'worktree_id', ar.worktree_id, 'clone_id', ar.clone_id,
           'terminal_reason', ar.terminal_reason, 'capture_id', ar.capture_id,
           'capture_revision', ar.capture_revision,
           'pending_terminal_action', ar.pending_terminal_action,
           'pending_terminal_reason', ar.pending_terminal_reason) AS listed,
       ar.timeout_seconds::text::float8, ar.started_at, ar.completed_at, ar.created_at,
       ar.updated_at,
       ar.termination_requested_at,
       CASE WHEN child_s.id IS NOT NULL THEN jsonb_build_object(
           'usage_input_tokens', child_s.usage_input_tokens,
           'usage_output_tokens', child_s.usage_output_tokens,
           'usage_cache_creation_tokens', child_s.usage_cache_creation_tokens,
           'usage_cache_read_tokens', child_s.usage_cache_read_tokens,
           'git_branch', child_s.git_branch) END AS usage,
       child_s.status,
       child_s.last_activity,
       child_attention.payload,
       COALESCE(coordination.active, FALSE),
       (COALESCE(coordination.parent_wait, FALSE)
           OR COALESCE(agent_subscription.parent_wait, FALSE)),
       COALESCE(agent_subscription.active, FALSE),
       ar.resume_metadata_json -> 'sandbox'
FROM agent_runs ar
LEFT JOIN sessions child_s ON child_s.id = ar.child_session_id
LEFT JOIN sessions parent_s ON parent_s.id = ar.parent_session_id
LEFT JOIN attention_states child_attention
    ON child_attention.entry_id = 'session:' || child_s.id
LEFT JOIN LATERAL (
    SELECT TRUE AS active,
        bool_or(w.owner_session_id = ar.parent_session_id) AS parent_wait
    FROM coordination_waits w
    JOIN sessions owner ON owner.id = w.owner_session_id
    WHERE w.waiter_session_id = child_s.id AND w.outcome = 'waiting'
      AND w.expires_at > clock_timestamp()
      AND owner.status NOT IN ('completed', 'cancelled', 'closed', 'expired', 'deleted')
    HAVING count(*) > 0
) coordination ON TRUE
LEFT JOIN LATERAL (
    SELECT TRUE AS active,
        bool_or(awaited.child_session_id = ar.parent_session_id) AS parent_wait
    FROM completion_subscribers subscribers
    JOIN agent_runs awaited ON awaited.id = subscribers.completion_id
    WHERE subscribers.session_id = child_s.id
      AND awaited.status IN ('queued', 'pending', 'running')
    HAVING count(*) > 0
) agent_subscription ON TRUE
WHERE ar.id = ANY($1)";

/// The timestamp columns after `listed`, in `LISTED`'s order.
const TIMESTAMPS: [(usize, &str); 5] = [
    (3, "started_at"),
    (4, "completed_at"),
    (5, "created_at"),
    (6, "updated_at"),
    (7, "termination_requested_at"),
];

struct ListQuery {
    /// `None` when no status filters; `Some(None)` for a status no run can hold.
    status: Option<Option<RunStatus>>,
    project: Option<Uuid>,
    parent: Option<Uuid>,
    limit: NonZeroUsize,
}

/// Answers the run list for the request's query string. `gobby_home` is the daemon's home
/// directory, under which an active run's sandbox violation logs are trusted.
pub async fn list_runs(pool: &Pool, gobby_home: &Path, query: Option<&str>) -> Response<Body> {
    let query = match ListQuery::parse(query) {
        Ok(query) => query,
        Err(error) => return respond(http::parts(&error)),
    };
    let runs = match query.status {
        Some(None) => Ok(Vec::new()),
        status => {
            listed(
                pool,
                status.flatten(),
                query.project,
                query.parent,
                query.limit,
            )
            .await
        }
    };
    let runs = match runs {
        Ok(runs) => with_sandbox(runs, gobby_home.to_path_buf()).await,
        Err(_) => None,
    };
    match runs {
        Some(runs) => respond((
            StatusCode::OK,
            json!({"status": "success", "count": runs.len(), "runs": runs}),
        )),
        // Python's `HTTPException(500, detail="Internal server error")` (agents.py:683-685).
        None => respond(http::parts(&DomainError::new(
            DomainErrorClass::Internal,
            "Internal server error",
        ))),
    }
}

impl ListQuery {
    /// FastAPI keeps the last value of a repeated scalar query key.
    fn parse(query: Option<&str>) -> Result<Self, DomainError> {
        let (mut status, mut project, mut parent, mut limit) = (None, None, None, None);
        for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match key.as_ref() {
                "status" => status = Some(value.into_owned()),
                "project_id" => project = Some(value.into_owned()),
                "session_id" => parent = Some(value.into_owned()),
                "limit" => limit = Some(value.into_owned()),
                _ => {}
            }
        }
        let limit = match limit {
            None => DEFAULT_LIMIT,
            Some(text) => text
                .parse::<usize>()
                .ok()
                .filter(|limit| (1..=MAX_LIMIT).contains(limit))
                .ok_or_else(|| invalid("limit must be an integer from 1 to 200"))?,
        };
        let project = match project.filter(|text| !text.is_empty()) {
            None => None,
            Some(text) => {
                Some(Uuid::parse_str(&text).map_err(|_| invalid("project_id must be a UUID"))?)
            }
        };
        let parent = parent
            .filter(|text| !text.is_empty())
            .map(|text| Uuid::parse_str(&text).map_err(|_| invalid("session_id must be a UUID")))
            .transpose()?;
        Ok(Self {
            status: status
                .filter(|text| !text.is_empty())
                .map(|text| RunStatus::parse(&text)),
            project,
            parent,
            limit: NonZeroUsize::new(limit).unwrap_or(NonZeroUsize::MIN),
        })
    }
}

fn invalid(message: &str) -> DomainError {
    DomainError::new(DomainErrorClass::Validation, message)
}

/// Each run with its `sandbox` summary (`crate::run_sandbox_record`). An active run's count
/// reads its violation log, so the summaries are built on a blocking thread after the
/// snapshot has ended, all within one listing's read budget.
pub(crate) async fn with_sandbox(
    runs: Vec<(Value, Option<Value>)>,
    home: PathBuf,
) -> Option<Vec<Value>> {
    tokio::task::spawn_blocking(move || {
        let mut budget = LISTING_READ_BUDGET_BYTES;
        runs.into_iter()
            .map(|(mut run, sandbox)| {
                if let Value::Object(listed) = &mut run {
                    let active = listed
                        .get("status")
                        .and_then(Value::as_str)
                        .and_then(RunStatus::parse)
                        .is_some_and(|status| {
                            matches!(
                                status,
                                RunStatus::Queued | RunStatus::Pending | RunStatus::Running
                            )
                        });
                    let record = sandbox_list_record(sandbox.as_ref(), active, &home, &mut budget);
                    listed.insert("sandbox".into(), record);
                }
                run
            })
            .collect()
    })
    .await
    .ok()
}

/// The selected runs projected in list order, each with its stored sandbox metadata. The
/// limit is also the batch size. Each listed `parent_session_id` is the stored parent's
/// nearest live ancestor in any project, or null (Python's `nearest_live_parent_ids`,
/// agents.py:654-660); the selection and its joins keep the stored parent.
async fn listed(
    pool: &Pool,
    status: Option<RunStatus>,
    project: Option<Uuid>,
    parent: Option<Uuid>,
    limit: NonZeroUsize,
) -> Result<Vec<(Value, Option<Value>)>, RunReadError> {
    pool.read_snapshot(async |tx| {
        let selected: Vec<(Uuid, Uuid)> = if let Some(parent) = parent {
            let status = status.map(RunStatus::as_str);
            let limit = i64::try_from(limit.get()).unwrap_or(i64::MAX);
            tx.query(
                "SELECT ar.id FROM agent_runs ar
                 JOIN sessions parent ON parent.id = ar.parent_session_id
                 WHERE ar.parent_session_id = $1
                   AND ($2::text IS NULL OR ar.status = $2)
                   AND ($3::uuid IS NULL OR parent.project_id = $3)
                 ORDER BY ar.created_at DESC, ar.id DESC LIMIT $4",
                &[&parent, &status, &project, &limit],
            )
            .await?
            .iter()
            .map(|row| row.try_get(0).map(|id| (id, parent)))
            .collect::<Result<_, _>>()
            .map_err(TransactionError::from)?
        } else {
            run_list_in(tx, &HubRuns, status, project, limit.get(), limit)
                .await?
                .into_iter()
                .map(|joined| (joined.run.id, joined.run.parent_session_id))
                .collect()
        };
        let ids: Vec<Uuid> = selected.iter().map(|(id, _)| *id).collect();
        let mut rows = HashMap::new();
        let now = Utc::now();
        for row in tx.query(LISTED, &[&ids]).await? {
            let id: Uuid = row.try_get(0).map_err(TransactionError::from)?;
            let sandbox: Option<Value> = row.try_get(15).map_err(TransactionError::from)?;
            let mut listed = projection(&row, now)?;
            let usage: Option<Value> = row.try_get(8).map_err(TransactionError::from)?;
            if let (Value::Object(listed), Some(Value::Object(usage))) = (&mut listed, usage) {
                listed.extend(usage);
            }
            rows.insert(id, (listed, sandbox));
        }
        let stored = selected.iter().map(|(_, parent)| *parent);
        let live = nearest_live_parent_ids(tx, stored.collect()).await?;
        Ok(selected
            .iter()
            .filter_map(|(id, parent)| {
                let (mut listed, sandbox) = rows.remove(id)?;
                let parent = live.get(parent).copied().flatten();
                listed["parent_session_id"] = json!(parent);
                Some((listed, sandbox))
            })
            .collect())
    })
    .await
}

/// One `LISTED` row's run keys with its liveness, timeout and timestamps; the child's usage
/// and the `sandbox` record are left to the caller.
pub(crate) fn projection(
    row: &tokio_postgres::Row,
    now: DateTime<Utc>,
) -> Result<Value, TransactionError> {
    projection_with_timestamp_format(row, now, true)
}

pub(crate) fn projection_with_timestamp_format(
    row: &tokio_postgres::Row,
    now: DateTime<Utc>,
    use_z: bool,
) -> Result<Value, TransactionError> {
    let Value::Object(mut listed) = row.try_get::<_, Value>(1)? else {
        return Ok(Value::Null);
    };
    let status = listed
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let inputs = LivenessInputs {
        status: status.as_deref(),
        child_status: row.try_get(9)?,
        child_activity: row.try_get(10)?,
        lifecycle: row.try_get(11)?,
        coordination_wait: row.try_get(12)?,
        parent_wait: row.try_get(13)?,
        agent_wait: row.try_get(14)?,
        started_at: row.try_get(3)?,
        completed_at: row.try_get(4)?,
    };
    insert_liveness(&mut listed, inputs, now);
    // The REAL's shortest decimal text, as the run detail reads it (runs/store.rs:32), so a
    // stored 0.1 lists as 0.1 and never as its widened binary value.
    let timeout: Option<f64> = row.try_get(2)?;
    listed.insert("timeout_seconds".into(), json!(timeout));
    for (index, key) in TIMESTAMPS {
        let time: Option<DateTime<Utc>> = row.try_get(index)?;
        listed.insert(key.into(), json!(time.map(|time| timestamp(&time, use_z))));
    }
    Ok(Value::Object(listed))
}

/// Format a UTC timestamp with microseconds only when nonzero.
fn timestamp(time: &DateTime<Utc>, use_z: bool) -> String {
    let precision = if time.timestamp_subsec_nanos() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(precision, use_z)
}

pub(crate) fn respond((status, body): (StatusCode, Value)) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    response
}

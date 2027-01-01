//! `GET /api/agents/running`, Python's `list_running_agents`
//! (src/gobby/servers/routes/agents.py:621-639), dormant until the agents family activates.
//!
//! The runs are every machine's queued, pending and running runs, oldest start first with
//! unstarted runs last, at most 100 (`list_active_global`,
//! src/gobby/storage/agents/_queries.py:433-458, 514-527). Each is projected as
//! `AgentRun.to_list_dict` (src/gobby/storage/agents/_models.py:192-247) does: the run list's
//! columns and liveness (`crate::run_list_route`) without the child's usage, the stored parent,
//! the detail columns, and the detail `sandbox` record (`crate::run_sandbox_record`).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use axum::{
    body::Body,
    http::{Response, StatusCode},
};
use chrono::Utc;
use gobby_core::{
    domain_error::{DomainError, DomainErrorClass, http},
    postgres_pool::{Pool, Transaction, TransactionError},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    run_list_route::{LISTED, projection, respond},
    run_sandbox_record::{LISTING_READ_BUDGET_BYTES, sandbox_detail_record},
};

/// Python's `_list_active_runs(limit=100, offset=0, machine_id=None)`: the active runs of every
/// machine by start, then id. PostgreSQL sorts a NULL `started_at` last, as Python's query does.
const ACTIVE: &str = "SELECT id FROM agent_runs
    WHERE status IN ('queued', 'pending', 'running')
    ORDER BY started_at ASC, id ASC
    LIMIT 100";

/// Live run identifiers and liveness for the daemon's operator status report.
pub struct ReportRun {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub child_session_id: Option<Uuid>,
    pub task_id: Option<Uuid>,
    pub worktree_id: Option<Uuid>,
    pub stalled: bool,
}

/// Read oldest active runs first, with the same wait-aware liveness as the running-agent list.
pub async fn report_runs(
    pool: &Pool,
    now: chrono::DateTime<Utc>,
    limit: i64,
) -> Result<Vec<ReportRun>, TransactionError> {
    pool.read_snapshot(async |tx| {
        let scopes = tx
            .query(
                "SELECT ar.id, CASE WHEN ar.child_session_id IS NULL THEN parent.project_id
                                    ELSE child.project_id END
                 FROM agent_runs ar
                 LEFT JOIN sessions parent ON parent.id = ar.parent_session_id
                 LEFT JOIN sessions child ON child.id = ar.child_session_id
                 WHERE ar.status IN ('queued', 'pending', 'running')
                 ORDER BY ar.started_at ASC, ar.id ASC LIMIT $1",
                &[&limit],
            )
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get::<_, Uuid>(0)?,
                    row.try_get::<_, Option<Uuid>>(1)?,
                ))
            })
            .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
        let ids: Vec<_> = scopes.iter().map(|(id, _)| *id).collect();
        let mut rows = tx
            .query(LISTED, &[&ids])
            .await?
            .into_iter()
            .map(|row| Ok((row.try_get::<_, Uuid>(0)?, row)))
            .collect::<Result<HashMap<_, _>, tokio_postgres::Error>>()?;
        scopes
            .into_iter()
            .filter_map(|(id, project_id)| rows.remove(&id).map(|row| (id, project_id, row)))
            .map(|(id, project_id, row)| {
                let run = projection(&row, now)?;
                let uuid = |key: &str| run[key].as_str().and_then(|id| Uuid::parse_str(id).ok());
                Ok(ReportRun {
                    id,
                    project_id,
                    child_session_id: uuid("child_session_id"),
                    task_id: uuid("task_id"),
                    worktree_id: uuid("worktree_id"),
                    stalled: run["stall_suspected"] == true,
                })
            })
            .collect()
    })
    .await
}

/// The detail columns `AgentRun.to_list_dict` adds to the run list's.
const DETAIL: &str = "SELECT id, prompt, result, error, continuation_prompt, resume_metadata_json
    FROM agent_runs WHERE id = ANY($1)";

/// The text detail columns, by their index in `DETAIL`.
const DETAIL_TEXT: [(usize, &str); 4] = [
    (1, "prompt"),
    (2, "result"),
    (3, "error"),
    (4, "continuation_prompt"),
];

/// One running run's projection with its stored sandbox metadata.
pub(crate) type Running = (Value, Option<Value>);

/// Answers the running list. `gobby_home` is the daemon's home directory, under which a run's
/// sandbox violation logs and retained files are trusted.
pub async fn list_running(pool: &Pool, gobby_home: &Path) -> Response<Body> {
    let agents = match running(pool).await {
        Ok(runs) => with_sandbox(runs, gobby_home.to_path_buf(), false).await,
        Err(_) => None,
    };
    match agents {
        Some(agents) => {
            let count = agents.len();
            respond((
                StatusCode::OK,
                json!({"status": "success", "agents": agents, "count": count}),
            ))
        }
        // Python's `HTTPException(500, detail="Internal server error")` (agents.py:637-639).
        None => respond(http::parts(&DomainError::new(
            DomainErrorClass::Internal,
            "Internal server error",
        ))),
    }
}

/// The active runs in order, each projected from one snapshot.
async fn running(pool: &Pool) -> Result<Vec<Running>, TransactionError> {
    pool.read_snapshot(async |tx| {
        let ids = tx
            .query(ACTIVE, &[])
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<Vec<Uuid>, _>>()
            .map_err(TransactionError::from)?;
        full_runs(tx, &ids).await
    })
    .await
}

pub(crate) async fn full_runs(
    tx: &Transaction<'_>,
    ids: &[Uuid],
) -> Result<Vec<Running>, TransactionError> {
    let now = Utc::now();
    let mut runs = HashMap::new();
    for row in tx.query(LISTED, &[&ids]).await? {
        let id: Uuid = row.try_get(0)?;
        let sandbox: Option<Value> = row.try_get(15)?;
        runs.insert(id, (projection(&row, now)?, sandbox));
    }
    for row in tx.query(DETAIL, &[&ids]).await? {
        let id: Uuid = row.try_get(0)?;
        let Some((Value::Object(run), _)) = runs.get_mut(&id) else {
            continue;
        };
        for (index, key) in DETAIL_TEXT {
            let text: Option<String> = row.try_get(index)?;
            run.insert(key.into(), json!(text));
        }
        // `normalize_resume_metadata`: an object, or null.
        let metadata: Option<Value> = row.try_get(5)?;
        run.insert(
            "resume_metadata_json".into(),
            metadata.filter(Value::is_object).unwrap_or(Value::Null),
        );
    }
    Ok(ids.iter().filter_map(|id| runs.remove(id)).collect())
}

/// Each run with its detail `sandbox` record. A log read happens on a blocking thread after the
/// snapshot has ended, within one listing's read budget.
pub(crate) async fn with_sandbox(
    runs: Vec<Running>,
    home: PathBuf,
    include_events: bool,
) -> Option<Vec<Value>> {
    tokio::task::spawn_blocking(move || {
        let mut budget = LISTING_READ_BUDGET_BYTES;
        runs.into_iter()
            .map(|(mut run, sandbox)| {
                if let Value::Object(fields) = &mut run {
                    let record =
                        sandbox_detail_record(sandbox.as_ref(), &home, &mut budget, include_events);
                    fields.insert("sandbox".into(), record);
                }
                run
            })
            .collect()
    })
    .await
    .ok()
}

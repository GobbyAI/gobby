//! Proof-based reconciliation of machine-local runs after daemon restart.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_sessions::mutate::StatusSink;
use gobby_tasks::write::dispatch_mutex::DispatchMutexRow;
use gobby_terminals::repository::{State, get_for_update};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{RunReadError, RunStatus};
use crate::spawn_prepare::DISPATCH_LEASE_TTL;
use crate::termination::{RunEnding, store_ending};

pub(super) mod credentials;

const PENDING: &str = "reconciliation_pending";
const BLOCKED_REASON: &str = "reconciliation_blocked_reason";
const SPAWN_LEASE: &str = "spawn_lease_run_id";
const PAGE: i64 = 500;
/// Whether `terminal` is evidence for `run`: the run owns it, or nobody does and no other
/// unfinished run names it. A proof needs the terminal row locked FOR UPDATE by an earlier
/// statement. A queued run counts because it becomes pending without touching that row.
const SPEAKS_FOR_RUN: &str = "COALESCE(terminal.agent_run_id = run.id, NOT EXISTS (
    SELECT 1 FROM agent_runs rival WHERE rival.terminal_id = terminal.id
      AND rival.id <> run.id AND rival.status IN ('queued', 'pending', 'running')))";

/// Last scanned run in the periodic sweep's `(updated_at, id)` order.
pub type RunCursor = (DateTime<Utc>, Uuid);

/// Capture one raw page before the inbox barrier runs. A cursor with no eligible
/// IDs means the page was scanned and can be passed over on this tick.
pub async fn fenced_runs(
    pool: &Pool,
    machine: Uuid,
    after: Option<RunCursor>,
) -> Result<(Vec<Uuid>, Option<RunCursor>), RunReadError> {
    let (after_at, after_id) = after.unzip();
    let auth = credentials::schema(pool).await?;
    let parked = credentials::parked_source(&auth);
    let client = pool.get().await.map_err(TransactionError::from)?;
    let rows = client
        .query(
            &format!(
                "SELECT updated_at, id, resume_metadata_json, parked
                 FROM (
                   SELECT updated_at, id, resume_metadata_json, false AS parked
                   FROM agent_runs
                   WHERE machine_id = $1 AND status IN ('pending', 'running')
                     AND ($2::timestamptz IS NULL OR (updated_at, id) > ($2, $3))
                     AND (resume_metadata_json -> 'reconciliation_pending' = 'true'::jsonb
                          OR jsonb_typeof(resume_metadata_json) = 'string')
                   UNION ALL
                   SELECT DISTINCT run.updated_at, run.id, NULL::jsonb, true {parked}
                   AND ($2::timestamptz IS NULL OR (run.updated_at, run.id) > ($2, $3))
                 ) candidates
                 ORDER BY updated_at, id LIMIT $4"
            ),
            &[&machine, &after_at, &after_id, &PAGE],
        )
        .await
        .map_err(TransactionError::from)?;
    drop(client);
    let last = rows.last().map(|row| (row.get(0), row.get(1)));
    let ids = rows
        .into_iter()
        .filter_map(|row| {
            if row.get::<_, bool>(3) {
                return Some(row.get(1));
            }
            let metadata = metadata(row.get(2));
            (flag(&metadata, PENDING) && !provisional(&metadata)).then(|| row.get(1))
        })
        .collect();
    Ok((ids, last))
}

/// Startup considers unfenced local runs. A periodic pass considers only its captured IDs.
/// Only the same still-owned terminal's exited row can park a run. Parking keeps the run
/// available to relaunch and leaves completion subscribers in place.
pub async fn reconcile(
    pool: &Pool,
    machine: Uuid,
    sessions: &StatusSink,
    selected: Option<&[Uuid]>,
    excluded: &[Uuid],
) -> Result<u64, RunReadError> {
    let fence = FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence());
    fence.with_current_binding(pool, || ())?;
    if selected.is_some_and(<[Uuid]>::is_empty) {
        return Ok(0);
    }
    fence
        .clone()
        .scope(async {
            // A restart also retries credentials for runs parked by an earlier pass.
            credentials::revoke_parked(pool, &fence, machine, selected, excluded).await?;
            let client = pool.get().await.map_err(TransactionError::from)?;
            let rows = client
                .query(
                    "SELECT id FROM agent_runs
                 WHERE machine_id = $1 AND status IN ('pending', 'running')
                   AND ($2::uuid[] IS NULL OR id = ANY($2)) AND NOT id = ANY($3)
                 ORDER BY created_at, id",
                    &[&machine, &selected, &excluded],
                )
                .await
                .map_err(TransactionError::from)?;
            drop(client);
            let mut reconciled = 0;
            for row in rows {
                fence.with_current_binding(pool, || ())?;
                let run: Uuid = row.get(0);
                let outcome = pool
                    .fenced_transaction(None, async |tx| {
                        fence.with_current_binding(pool, || ())?;
                        let changed =
                            reconcile_one(tx, machine, run, selected.is_some(), sessions).await?;
                        fence.with_current_binding(pool, || ())?;
                        Ok::<_, RunReadError>(changed)
                    })
                    .await?;
                if outcome == Reconciled::Parked {
                    credentials::revoke_parked(pool, &fence, machine, Some(&[run]), &[]).await?;
                }
                reconciled += u64::from(outcome != Reconciled::Unchanged);
            }
            Ok(reconciled)
        })
        .await
}

#[derive(PartialEq, Eq)]
enum Reconciled {
    Unchanged,
    Survived,
    Parked,
}

async fn reconcile_one(
    tx: &Transaction<'_>,
    machine: Uuid,
    run: Uuid,
    periodic: bool,
    sessions: &StatusSink,
) -> Result<Reconciled, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT terminal_id, child_session_id, task_id, resume_metadata_json
         FROM agent_runs WHERE id = $1 AND machine_id = $2
           AND status IN ('pending', 'running') AND pending_terminal_action IS NULL
         FOR UPDATE",
            &[&run, &machine],
        )
        .await?
    else {
        return Ok(Reconciled::Unchanged);
    };
    let terminal_id: Option<Uuid> = row.get(0);
    let child: Option<Uuid> = row.get(1);
    let task: Option<Uuid> = row.get(2);
    let mut metadata = metadata(row.get(3));
    let fenced = flag(&metadata, PENDING);
    if !periodic && fenced {
        return Ok(Reconciled::Unchanged);
    }
    if provisional(&metadata) {
        return fence_run(tx, run, metadata, "provisional_daemon_resume").await;
    }
    if let Some(terminal_id) = terminal_id {
        let Some(terminal) = get_for_update(tx, terminal_id).await? else {
            return fence_run(tx, run, metadata, "terminal_row_missing").await;
        };
        let speaks: bool = tx
            .query_one(
                &format!(
                    "SELECT {SPEAKS_FOR_RUN} FROM agent_runs run, terminals terminal
                     WHERE run.id = $1 AND terminal.id = $2"
                ),
                &[&run, &terminal_id],
            )
            .await?
            .get(0);
        if terminal.machine_id != machine
            || !speaks
            || child.zip(terminal.session_id).is_some_and(|(a, b)| a != b)
        {
            return fence_run(tx, run, metadata, "terminal_ownership_mismatch").await;
        }
        match terminal.state {
            State::Exited => {
                if work_is_done(tx, &metadata, task).await? {
                    return Ok(Reconciled::Unchanged);
                }
                if let Some(task_id) = task {
                    tx.acquire_lock(&DispatchMutexRow { task_id }).await?;
                }
                return park(tx, run, metadata, sessions).await;
            }
            State::Pending => return fence_run(tx, run, metadata, "native_terminal_pending").await,
            State::Orphaned => {
                return fence_run(tx, run, metadata, "native_terminal_orphaned").await;
            }
            State::Live => {}
        }
    }

    let lease = match task {
        Some(task) => renew_dispatch_lease(tx, task, run, &metadata).await?,
        None => Lease::Free,
    };
    if lease == Lease::Foreign {
        return Ok(Reconciled::Unchanged);
    }
    if fenced {
        metadata.insert(PENDING.to_owned(), Value::Bool(false));
        metadata.insert(BLOCKED_REASON.to_owned(), Value::Null);
        store_metadata(tx, run, &metadata).await?;
    }
    Ok(if fenced || lease == Lease::Refreshed {
        Reconciled::Survived
    } else {
        Reconciled::Unchanged
    })
}

/// Whether a run that is not interactive has its task closed. Such a run never resumes.
async fn work_is_done(
    tx: &Transaction<'_>,
    metadata: &Map<String, Value>,
    task: Option<Uuid>,
) -> Result<bool, RunReadError> {
    let Some(task) = task else {
        return Ok(false);
    };
    if metadata.get("execution_mode").and_then(Value::as_str) == Some("interactive") {
        return Ok(false);
    }
    Ok(tx
        .query_opt(
            "SELECT 1 FROM tasks WHERE id = $1 AND closed_at IS NOT NULL",
            &[&task],
        )
        .await?
        .is_some())
}

async fn park(
    tx: &Transaction<'_>,
    run: Uuid,
    mut metadata: Map<String, Value>,
    sessions: &StatusSink,
) -> Result<Reconciled, RunReadError> {
    let released = tx
        .query(
            "DELETE FROM task_dispatch_mutex WHERE run_id = $1 RETURNING action_kind",
            &[&run],
        )
        .await?;
    let held = released
        .iter()
        .any(|row| row.get::<_, Option<&str>>(0) == Some("spawn_agent"));
    metadata.insert(
        "daemon_stop_dispatch_lease_held".to_owned(),
        Value::Bool(held),
    );
    metadata.insert(SPAWN_LEASE.to_owned(), Value::Null);
    metadata.insert(PENDING.to_owned(), Value::Bool(true));
    metadata.insert(BLOCKED_REASON.to_owned(), json!("parked_daemon_resume"));
    store_metadata(tx, run, &metadata).await?;
    store_ending(
        tx,
        sessions.clone(),
        &RunEnding {
            run_id: run,
            // The locked terminal already says exited. Do not change its exit evidence.
            terminal_id: None,
            status: RunStatus::Cancelled,
            error: None,
            result: None,
            terminal_reason: Some("daemon_stop"),
            counters: None,
            sandbox_violations: None,
            held_terminals: &[],
            composed: None,
        },
    )
    .await?;
    Ok(Reconciled::Parked)
}

/// Parks an active run whose terminal host died, in the caller's transaction, so that it
/// resumes like one a daemon stop cancelled. Its terminal stays the caller's to settle.
/// Returns `false`, changing nothing, for a run that is missing, ended, ending, on another
/// machine or bound to another terminal, and for one whose work is done.
pub async fn park_run_in(
    tx: &Transaction<'_>,
    machine: Uuid,
    run: Uuid,
    terminal: Uuid,
    sessions: &StatusSink,
) -> Result<bool, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT task_id, resume_metadata_json FROM agent_runs
             WHERE id = $1 AND machine_id = $2 AND terminal_id = $3
               AND status IN ('queued', 'pending', 'running')
               AND pending_terminal_action IS NULL FOR UPDATE",
            &[&run, &machine, &terminal],
        )
        .await?
    else {
        return Ok(false);
    };
    let task: Option<Uuid> = row.get(0);
    let metadata = metadata(row.get(1));
    if work_is_done(tx, &metadata, task).await? {
        return Ok(false);
    }
    if let Some(task_id) = task {
        tx.acquire_lock(&DispatchMutexRow { task_id }).await?;
    }
    park(tx, run, metadata, sessions).await?;
    Ok(true)
}

/// Retires the database access of a run [`park_run_in`] parked, once that has committed. A
/// run that is no longer parked keeps its access. The periodic sweep retries what fails.
pub async fn revoke_parked_run(pool: &Pool, machine: Uuid, run: Uuid) -> Result<(), RunReadError> {
    let fence = FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence());
    fence
        .clone()
        .scope(credentials::revoke_parked(
            pool,
            &fence,
            machine,
            Some(&[run]),
            &[],
        ))
        .await
}

#[derive(PartialEq, Eq)]
pub(super) enum Lease {
    Free,
    Foreign,
    Refreshed,
}

/// Renews the task's lease if `run` holds it, or restores a missing one that `run`'s own spawn
/// took. The caller already holds the lock on the run's row.
pub(super) async fn renew_dispatch_lease(
    tx: &Transaction<'_>,
    task: Uuid,
    run: Uuid,
    metadata: &Map<String, Value>,
) -> Result<Lease, RunReadError> {
    tx.acquire_lock(&DispatchMutexRow { task_id: task }).await?;
    let now = Utc::now();
    let until = now + DISPATCH_LEASE_TTL;
    let row = tx
        .query_opt(
            "SELECT run_id, lease_holder, action_kind FROM task_dispatch_mutex
         WHERE task_id = $1 FOR UPDATE",
            &[&task],
        )
        .await?;
    if let Some(row) = row {
        let owner: Option<Uuid> = row.get(0);
        let holder: Option<&str> = row.get(1);
        let kind: Option<&str> = row.get(2);
        if owner != Some(run) || holder.is_none_or(str::is_empty) {
            return Ok(Lease::Foreign);
        }
        if kind == Some("heartbeat") {
            tx.execute(
                "DELETE FROM task_dispatch_mutex WHERE task_id = $1",
                &[&task],
            )
            .await?;
            return Ok(Lease::Free);
        }
        tx.execute(
            "UPDATE task_dispatch_mutex SET lease_until = $2, updated_at = $3 WHERE task_id = $1",
            &[&task, &until, &now],
        )
        .await?;
        return Ok(Lease::Refreshed);
    }
    if metadata
        .get(SPAWN_LEASE)
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
        != Some(run)
    {
        return Ok(Lease::Free);
    }
    tx.execute(
        "INSERT INTO task_dispatch_mutex(task_id, lease_until, lease_holder, run_id, action_kind, updated_at)
         VALUES ($1, $2, $3, $4, 'spawn_agent', $5)",
        &[&task, &until, &format!("spawn-agent:restore:{run}"), &run, &now],
    )
    .await?;
    Ok(Lease::Refreshed)
}

pub(super) fn metadata(stored: Option<Value>) -> Map<String, Value> {
    match stored {
        Some(Value::Object(metadata)) => metadata,
        Some(Value::String(legacy)) => serde_json::from_str(&legacy).unwrap_or_default(),
        _ => Map::new(),
    }
}

fn flag(metadata: &Map<String, Value>, name: &str) -> bool {
    metadata.get(name).and_then(Value::as_bool) == Some(true)
}

fn provisional(metadata: &Map<String, Value>) -> bool {
    matches!(
        metadata
            .get("daemon_stop_resume_phase")
            .and_then(Value::as_str),
        Some("prepared" | "launch_requested" | "runtime_persisted")
    )
}

async fn fence_run(
    tx: &Transaction<'_>,
    run: Uuid,
    mut metadata: Map<String, Value>,
    reason: &str,
) -> Result<Reconciled, RunReadError> {
    let stored = metadata.get(BLOCKED_REASON).and_then(Value::as_str);
    if !flag(&metadata, PENDING) || stored != Some(reason) {
        metadata.insert(PENDING.to_owned(), Value::Bool(true));
        metadata.insert(BLOCKED_REASON.to_owned(), json!(reason));
        store_metadata(tx, run, &metadata).await?;
    }
    Ok(Reconciled::Unchanged)
}

async fn store_metadata(
    tx: &Transaction<'_>,
    run: Uuid,
    metadata: &Map<String, Value>,
) -> Result<(), RunReadError> {
    tx.execute(
        "UPDATE agent_runs SET resume_metadata_json = $2, updated_at = statement_timestamp() WHERE id = $1",
        &[&run, &Value::Object(metadata.clone())],
    )
    .await?;
    Ok(())
}

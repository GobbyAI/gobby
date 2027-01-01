//! Durable terminal rows over the shared gcore transaction seam.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub mod session_binding;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    Gobby,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Pending,
    Live,
    Exited,
    Orphaned,
}

impl State {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Live => "live",
            Self::Exited => "exited",
            Self::Orphaned => "orphaned",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RepositoryError {
    #[error(transparent)]
    Database(#[from] TransactionError),
    #[error("invalid terminal row encoding")]
    Encoding(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Terminal {
    pub id: Uuid,
    pub backend: Backend,
    pub ownership: Ownership,
    pub state: State,
    pub spawn_key: Option<String>,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub session_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub locator: Option<Value>,
    pub locator_key: Option<String>,
    pub title: Option<String>,
    pub host_epoch: Option<String>,
    pub rows: Option<i32>,
    pub cols: Option<i32>,
    pub attempt_generation: i32,
    pub attempt_started_at: DateTime<Utc>,
    pub process: Option<Value>,
    pub unresolved_writes: Value,
    pub automatic_write_quarantined_at: Option<DateTime<Utc>>,
    pub automatic_write_quarantine_action_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub liveness_at: Option<DateTime<Utc>>,
}

/// Encode exactly the existing table's fields; PostgreSQL enforces its invariants.
pub async fn insert(tx: &Transaction<'_>, terminal: &Terminal) -> Result<(), RepositoryError> {
    tx.execute(
        "INSERT INTO terminals SELECT * FROM jsonb_populate_record(NULL::terminals, $1::text::jsonb)",
        &[&serde_json::to_string(terminal)?],
    )
    .await?;
    Ok(())
}

pub async fn get(tx: &Transaction<'_>, id: Uuid) -> Result<Option<Terminal>, RepositoryError> {
    read(tx, id, false).await
}

/// Mark an unheld pending or live terminal exited in the caller's transaction.
///
/// The caller supplies the current held terminal IDs and owns the transaction
/// boundary. Returns `true` if the terminal row changed.
pub async fn exit_run_terminal_in(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
    held: &[Uuid],
) -> Result<bool, RepositoryError> {
    if held.contains(&terminal_id) {
        return Ok(false);
    }

    Ok(tx
        .execute(
            "UPDATE terminals SET state='exited', updated_at=now(),
             automatic_write_quarantined_at=NULL, automatic_write_quarantine_action_key=NULL
             WHERE id=$1::text::uuid AND state IN ('pending', 'live')",
            &[&terminal_id.to_string()],
        )
        .await?
        == 1)
}

/// Mark a pending terminal exited in the caller's transaction, for a spawn that never
/// produced a resource, as `fail_pending` does in `src/gobby/storage/terminal_settlement.py`.
/// Returns `true` if the terminal row changed.
pub async fn fail_pending_in(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
) -> Result<bool, RepositoryError> {
    Ok(tx
        .execute(
            "UPDATE terminals SET state='exited', updated_at=now()
             WHERE id=$1::text::uuid AND state='pending'",
            &[&terminal_id.to_string()],
        )
        .await?
        == 1)
}

/// Mark a live or orphaned terminal exited in the caller's transaction, keeping its
/// locator identity, as `mark_exited` does in `src/gobby/storage/terminal_settlement.py`.
/// Returns `true` if the terminal row changed.
pub async fn mark_exited_in(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
) -> Result<bool, RepositoryError> {
    Ok(tx
        .execute(
            "UPDATE terminals SET state='exited', updated_at=now()
             WHERE id=$1::text::uuid AND state IN ('live', 'orphaned')",
            &[&terminal_id.to_string()],
        )
        .await?
        == 1)
}

/// Record the prepared process of the launch attempt `attempt` while its row is pending.
/// Returns `true` if the terminal row changed.
pub(crate) async fn record_process_in(
    tx: &Transaction<'_>,
    attempt: &Terminal,
    process: &Value,
) -> Result<bool, RepositoryError> {
    Ok(tx
        .execute(
            "UPDATE terminals SET process=$2::text::jsonb, updated_at=now()
             WHERE id=$1::text::uuid AND state='pending' AND backend='native'
             AND attempt_generation=$3 AND attempt_started_at=$4::text::timestamptz
             AND spawn_key IS NOT DISTINCT FROM $5",
            &[
                &attempt.id.to_string(),
                &process.to_string(),
                &attempt.attempt_generation,
                &attempt.attempt_started_at.to_rfc3339(),
                &attempt.spawn_key,
            ],
        )
        .await?
        == 1)
}

/// Promote a pending terminal to live with its native identity in the caller's transaction,
/// as `promote_to_live` does in `src/gobby/storage/terminal_settlement.py`. The locator holds
/// only `host_terminal_id`. Returns `true` if the terminal row changed.
pub async fn promote_live_in(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
    host_terminal_id: &str,
    locator_key: &str,
    host_epoch: &str,
) -> Result<bool, RepositoryError> {
    let locator = serde_json::json!({ "host_terminal_id": host_terminal_id }).to_string();
    Ok(tx
        .execute(
            "UPDATE terminals SET state='live', updated_at=now(), locator=$2::text::jsonb,
             locator_key=$3, host_epoch=$4
             WHERE id=$1::text::uuid AND state='pending'",
            &[
                &terminal_id.to_string(),
                &locator,
                &locator_key,
                &host_epoch,
            ],
        )
        .await?
        == 1)
}

/// Locks an agent run. Run writers lock the run before its terminal, so whoever settles a
/// terminal together with its run takes this lock first.
pub(crate) async fn lock_run(tx: &Transaction<'_>, run: Uuid) -> Result<(), RepositoryError> {
    tx.query_opt(
        "SELECT 1 FROM agent_runs WHERE id=$1::text::uuid FOR UPDATE",
        &[&run.to_string()],
    )
    .await?;
    Ok(())
}

pub async fn get_for_update(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<Option<Terminal>, RepositoryError> {
    read(tx, id, true).await
}

async fn read(
    tx: &Transaction<'_>,
    id: Uuid,
    lock: bool,
) -> Result<Option<Terminal>, RepositoryError> {
    let sql = if lock {
        "SELECT to_jsonb(t)::text AS terminal FROM terminals t WHERE id=$1::text::uuid FOR UPDATE"
    } else {
        "SELECT to_jsonb(t)::text AS terminal FROM terminals t WHERE id=$1::text::uuid"
    };
    tx.query_opt(sql, &[&id.to_string()])
        .await?
        .map(|row| {
            let encoded: String = row.try_get("terminal").map_err(TransactionError::from)?;
            Ok(serde_json::from_str(&encoded)?)
        })
        .transpose()
}

pub async fn inventory(
    tx: &Transaction<'_>,
    query: crate::inventory::InventoryQuery,
) -> Result<crate::inventory::InventoryPage, RepositoryError> {
    let projects = query
        .projects
        .map(|ids| ids.into_iter().map(|id| id.to_string()).collect::<Vec<_>>());
    let states: Vec<_> = query.states.into_iter().map(State::as_str).collect();
    let backend = query.backend.map(|Backend::Native| "native");
    let (created_at, id) = query.before.unzip();
    let created_at = created_at.map(|value| value.to_rfc3339());
    let id = id.map(|id| id.to_string());
    let fetch = i64::try_from(query.limit)
        .unwrap_or(i64::MAX)
        .saturating_add(1);
    let mut rows = tx
        .query(
            "SELECT to_jsonb(t)::text AS terminal FROM terminals t
             WHERE machine_id=$1::text::uuid
               AND ($2::text[] IS NULL OR project_id=ANY($2::text[]::uuid[]))
               AND state=ANY($3::text[])
               AND ($4::text IS NULL OR backend=$4)
               AND ($5::text IS NULL OR (created_at,id)>($5::text::timestamptz,$6::text::uuid))
             ORDER BY created_at,id LIMIT $7",
            &[
                &query.machine.to_string(),
                &projects,
                &states,
                &backend,
                &created_at,
                &id,
                &fetch,
            ],
        )
        .await?;
    let has_more = rows.len() > query.limit;
    rows.truncate(query.limit);
    let rows = rows
        .into_iter()
        .map(|row| {
            let encoded: String = row.try_get("terminal").map_err(TransactionError::from)?;
            Ok(serde_json::from_str(&encoded)?)
        })
        .collect::<Result<_, RepositoryError>>()?;
    Ok(crate::inventory::InventoryPage { rows, has_more })
}

pub async fn list_reconcilable(
    tx: &Transaction<'_>,
    machine: Uuid,
) -> Result<Vec<Terminal>, RepositoryError> {
    tx.query(
        "SELECT to_jsonb(t)::text AS terminal FROM terminals t
         WHERE machine_id=$1::text::uuid AND backend='native'
         AND state IN ('pending','live','orphaned') ORDER BY created_at,id",
        &[&machine.to_string()],
    )
    .await?
    .into_iter()
    .map(|row| {
        let encoded: String = row.try_get("terminal").map_err(TransactionError::from)?;
        Ok(serde_json::from_str(&encoded)?)
    })
    .collect()
}

pub async fn record_dimensions(
    tx: &Transaction<'_>,
    row: &Terminal,
    rows: u16,
    cols: u16,
) -> Result<(), RepositoryError> {
    tx.execute(
        "UPDATE terminals SET rows=$4, cols=$5, updated_at=now()
         WHERE id=$1::text::uuid AND state='live' AND attempt_generation=$2
           AND host_epoch IS NOT DISTINCT FROM $3",
        &[
            &row.id.to_string(),
            &row.attempt_generation,
            &row.host_epoch,
            &i32::from(rows),
            &i32::from(cols),
        ],
    )
    .await?;
    Ok(())
}

/// Mark the captured live row orphaned after a kill that was not proven (`terminal_settlement.py`
/// `mark_kill_failed`). A pending row stays as it is, and so does a row whose attempt, owner or
/// host binding changed since: Python compares only the attempt.
pub(crate) async fn mark_kill_failed_in(
    tx: &Transaction<'_>,
    captured: &Terminal,
) -> Result<(), RepositoryError> {
    let Some(row) = get_for_update(tx, captured.id).await? else {
        return Ok(());
    };
    let unchanged = row.state == State::Live
        && row.state == captured.state
        && row.backend == captured.backend
        && row.ownership == captured.ownership
        && row.machine_id == captured.machine_id
        && row.project_id == captured.project_id
        && row.session_id == captured.session_id
        && row.agent_run_id == captured.agent_run_id
        && row.attempt_generation == captured.attempt_generation
        && row.attempt_started_at == captured.attempt_started_at
        && row.host_epoch == captured.host_epoch
        && row.locator == captured.locator
        && row.process == captured.process;
    if unchanged {
        tx.execute(
            "UPDATE terminals SET state='orphaned', updated_at=now() WHERE id=$1::text::uuid",
            &[&captured.id.to_string()],
        )
        .await?;
    }
    Ok(())
}

/// Write only settlement-owned columns, fenced by the captured row identity.
/// Callers hold `get_for_update` and commit paired run evidence through this same transaction.
pub(crate) async fn settle(
    tx: &Transaction<'_>,
    before: &Terminal,
    after: &Terminal,
) -> Result<bool, RepositoryError> {
    let locator = after
        .locator
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let process = after
        .process
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    Ok(tx
        .execute(
            "UPDATE terminals SET state=$1, locator=$2::text::jsonb, locator_key=$3,
         host_epoch=$4, process=$5::text::jsonb, updated_at=$6::text::timestamptz
         WHERE id=$7::text::uuid AND machine_id=$8::text::uuid
         AND backend='native' AND attempt_generation=$9
         AND host_epoch IS NOT DISTINCT FROM $10
         AND attempt_started_at=$11::text::timestamptz
         AND spawn_key IS NOT DISTINCT FROM $12 AND state=$13",
            &[
                &after.state.as_str(),
                &locator,
                &after.locator_key,
                &after.host_epoch,
                &process,
                &after.updated_at.to_rfc3339(),
                &before.id.to_string(),
                &before.machine_id.to_string(),
                &before.attempt_generation,
                &before.host_epoch,
                &before.attempt_started_at.to_rfc3339(),
                &before.spawn_key,
                &before.state.as_str(),
            ],
        )
        .await?
        == 1)
}

/// Replaces the unresolved-write map of a row the caller read `FOR UPDATE`.
pub(crate) async fn set_unresolved_writes(
    tx: &Transaction<'_>,
    id: Uuid,
    writes: &Value,
) -> Result<(), RepositoryError> {
    tx.execute(
        "UPDATE terminals SET unresolved_writes=$1::text::jsonb, updated_at=now()
         WHERE id=$2::text::uuid",
        &[&serde_json::to_string(writes)?, &id.to_string()],
    )
    .await?;
    Ok(())
}

/// Drops one unresolved write and nothing else. False when the row is gone.
pub(crate) async fn clear_unresolved_write(
    tx: &Transaction<'_>,
    id: Uuid,
    action_key: &str,
) -> Result<bool, RepositoryError> {
    Ok(tx
        .execute(
            "UPDATE terminals SET unresolved_writes=unresolved_writes - $1::text, updated_at=now()
             WHERE id=$2::text::uuid",
            &[&action_key, &id.to_string()],
        )
        .await?
        == 1)
}

/// Drops one unresolved write and lifts the quarantine only when it names the
/// same action. False when the row is gone.
pub(crate) async fn resolve_unresolved_write(
    tx: &Transaction<'_>,
    id: Uuid,
    action_key: &str,
) -> Result<bool, RepositoryError> {
    Ok(tx
        .execute(
            "UPDATE terminals SET unresolved_writes=unresolved_writes - $1::text,
             automatic_write_quarantined_at=CASE
                WHEN automatic_write_quarantine_action_key=$1::text THEN NULL
                ELSE automatic_write_quarantined_at END,
             automatic_write_quarantine_action_key=NULLIF(automatic_write_quarantine_action_key, $1::text),
             updated_at=now()
             WHERE id=$2::text::uuid",
            &[&action_key, &id.to_string()],
        )
        .await?
        == 1)
}

/// Sets both quarantine columns together. False when the row is gone.
pub(crate) async fn set_write_quarantine(
    tx: &Transaction<'_>,
    id: Uuid,
    action_key: &str,
) -> Result<bool, RepositoryError> {
    Ok(tx
        .execute(
            "UPDATE terminals SET automatic_write_quarantined_at=now(),
             automatic_write_quarantine_action_key=$1::text, updated_at=now()
             WHERE id=$2::text::uuid",
            &[&action_key, &id.to_string()],
        )
        .await?
        == 1)
}

/// Clears both quarantine columns when a quarantine is set; unresolved writes
/// are untouched.
pub(crate) async fn release_write_quarantine(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<(), RepositoryError> {
    tx.execute(
        "UPDATE terminals SET automatic_write_quarantined_at=NULL,
         automatic_write_quarantine_action_key=NULL, updated_at=now()
         WHERE id=$1::text::uuid AND automatic_write_quarantined_at IS NOT NULL",
        &[&id.to_string()],
    )
    .await?;
    Ok(())
}

/// Terminal exit: every unresolved write and the quarantine pair go together.
/// False when the row is gone.
pub(crate) async fn clear_write_evidence(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<bool, RepositoryError> {
    Ok(tx
        .execute(
            "UPDATE terminals SET unresolved_writes='{}'::jsonb,
             automatic_write_quarantined_at=NULL, automatic_write_quarantine_action_key=NULL,
             updated_at=now()
             WHERE id=$1::text::uuid",
            &[&id.to_string()],
        )
        .await?
        == 1)
}

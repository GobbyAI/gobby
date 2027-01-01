//! Durable identity of a native workspace placement.

use chrono::Utc;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use super::{model, repository as layout_repository};

use crate::repository::{self, Backend, State, Terminal};

const KEY_PREFIX: &str = "workspace:";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlacementAttempt {
    pub pane_id: Uuid,
    pub terminal_id: Uuid,
    pub attempt_id: Uuid,
}

/// A requested workspace layout change after resolving its reference.
#[derive(Clone, PartialEq, Eq)]
pub enum PlacementTarget {
    Tab {
        workspace: Uuid,
        title: Option<String>,
    },
    Split {
        pane: Uuid,
        axis: String,
    },
}

/// Reserve the unbound pane in the same transaction as the terminal attempt.
pub async fn reserve_spawn_pane(
    tx: &Transaction<'_>,
    target: &PlacementTarget,
    attempt: PlacementAttempt,
    machine: Uuid,
    project: Uuid,
) -> Result<(), PlacementError> {
    super::repository::reserve_spawn_pane(tx, target, attempt.pane_id, machine, project)
        .await
        .map_err(layout_error)
}

#[derive(Debug, thiserror::Error)]
pub enum PlacementError {
    #[error(transparent)]
    Database(#[from] TransactionError),
    #[error(transparent)]
    Repository(#[from] repository::RepositoryError),
    #[error("invalid workspace placement identity")]
    Identity,
    #[error("terminal attempt changed during workspace settlement")]
    Changed,
    #[error("workspace placement pane moved or disappeared")]
    PaneMoved,
    #[error("workspace placement layout operation failed")]
    Layout(#[source] anyhow::Error),
}

impl PlacementAttempt {
    fn key(self) -> String {
        format!("{KEY_PREFIX}{}:{}", self.pane_id, self.attempt_id)
    }

    /// Decode the canonical key stored on the placement's native terminal row.
    pub fn from_key(terminal_id: Uuid, key: &str) -> Result<Self, PlacementError> {
        let (pane, attempt) = key
            .strip_prefix(KEY_PREFIX)
            .and_then(|rest| rest.split_once(':'))
            .ok_or(PlacementError::Identity)?;
        let placement = Self {
            pane_id: Uuid::parse_str(pane).map_err(|_| PlacementError::Identity)?,
            terminal_id,
            attempt_id: Uuid::parse_str(attempt).map_err(|_| PlacementError::Identity)?,
        };
        if placement.key() != key {
            return Err(PlacementError::Identity);
        }
        Ok(placement)
    }
}

/// Insert the pending terminal in the same transaction as the pane reservation.
pub async fn insert_pending(
    tx: &Transaction<'_>,
    attempt: PlacementAttempt,
    terminal: &Terminal,
) -> Result<(), PlacementError> {
    if terminal.id != attempt.terminal_id
        || terminal.backend != Backend::Native
        || terminal.state != State::Pending
    {
        return Err(PlacementError::Identity);
    }
    let reserved = tx
        .query_opt(
            "SELECT p.id FROM workspace_panes p
             JOIN workspace_tabs tab ON tab.id=p.tab_id
             JOIN workspaces w ON w.id=tab.workspace_id
             WHERE p.id=$1 AND p.terminal_id IS NULL AND p.owns_terminal
             AND w.machine_id=$2 AND tab.project_id=$3",
            &[&attempt.pane_id, &terminal.machine_id, &terminal.project_id],
        )
        .await?;
    if reserved.is_none() {
        return Err(PlacementError::Identity);
    }
    let mut terminal = terminal.clone();
    terminal.spawn_key = Some(attempt.key());
    repository::insert(tx, &terminal).await?;
    Ok(())
}

/// Read all still-unsettled workspace attempts from one durable snapshot after host
/// reconciliation. Exited rows still protect a pane until the rollback removes it.
pub async fn unsettled(
    tx: &Transaction<'_>,
    machine_id: Uuid,
) -> Result<Vec<PlacementAttempt>, PlacementError> {
    let prefix = format!("{KEY_PREFIX}%");
    let rows = tx
        .query(
            "SELECT t.id, t.spawn_key, t.state, p.id AS pane_id,
                    p.terminal_id AS binding,
                    p.id IS NULL OR COALESCE(w.machine_id=t.machine_id
                        AND tab.project_id=t.project_id AND p.owns_terminal, false) AS pane_in_scope
             FROM terminals t
             LEFT JOIN workspace_panes p ON p.id::text=split_part(t.spawn_key, ':', 2)
             LEFT JOIN workspace_tabs tab ON tab.id=p.tab_id
             LEFT JOIN workspaces w ON w.id=tab.workspace_id
             WHERE t.machine_id=$1 AND t.backend='native' AND t.spawn_key LIKE $2",
            &[&machine_id, &prefix],
        )
        .await?;
    let mut attempts = Vec::new();
    for row in rows {
        let id = row.try_get("id").map_err(TransactionError::from)?;
        let key: String = row.try_get("spawn_key").map_err(TransactionError::from)?;
        let state: String = row.try_get("state").map_err(TransactionError::from)?;
        let pane: Option<Uuid> = row.try_get("pane_id").map_err(TransactionError::from)?;
        let binding: Option<Uuid> = row.try_get("binding").map_err(TransactionError::from)?;
        let pane_in_scope: bool = row
            .try_get("pane_in_scope")
            .map_err(TransactionError::from)?;
        let attempt = PlacementAttempt::from_key(id, &key)?;
        if !pane_in_scope || (binding.is_some() && (binding != Some(id) || state == "pending")) {
            return Err(PlacementError::Identity);
        }
        if !durably_settled(id, &state, pane.is_some(), binding) {
            attempts.push(attempt);
        }
    }
    Ok(attempts)
}

fn durably_settled(
    terminal_id: Uuid,
    state: &str,
    pane_exists: bool,
    binding: Option<Uuid>,
) -> bool {
    (state != "pending" && binding == Some(terminal_id)) || (state == "exited" && !pane_exists)
}

/// Accept only a settled row bearing this exact durable attempt key.
pub async fn is_settled(
    tx: &Transaction<'_>,
    attempt: PlacementAttempt,
) -> Result<bool, PlacementError> {
    let row = tx
        .query_opt(
            "SELECT t.state, p.id AS pane_id, p.terminal_id AS binding,
                    p.id IS NULL OR COALESCE(w.machine_id=t.machine_id
                        AND tab.project_id=t.project_id AND p.owns_terminal, false) AS pane_in_scope
             FROM terminals t
             LEFT JOIN workspace_panes p ON p.id=$3
             LEFT JOIN workspace_tabs tab ON tab.id=p.tab_id
             LEFT JOIN workspaces w ON w.id=tab.workspace_id
             WHERE t.id=$1 AND t.backend='native' AND t.spawn_key=$2",
            &[&attempt.terminal_id, &attempt.key(), &attempt.pane_id],
        )
        .await?;
    let Some(row) = row else { return Ok(false) };
    if !row
        .try_get::<_, bool>("pane_in_scope")
        .map_err(TransactionError::from)?
    {
        return Ok(false);
    }
    let state: String = row.try_get("state").map_err(TransactionError::from)?;
    let pane: Option<Uuid> = row.try_get("pane_id").map_err(TransactionError::from)?;
    let binding = row.try_get("binding").map_err(TransactionError::from)?;
    Ok(durably_settled(
        attempt.terminal_id,
        &state,
        pane.is_some(),
        binding,
    ))
}

/// The caller holds the terminal settlement lock and the row lock. Only the
/// captured attempt can move, and a refused kill keeps its existing locator.
pub async fn record_kill(
    tx: &Transaction<'_>,
    before: &Terminal,
    proven_dead: bool,
) -> Result<(), PlacementError> {
    let mut after = before.clone();
    after.state = if proven_dead {
        State::Exited
    } else {
        State::Orphaned
    };
    if after.state != before.state {
        after.updated_at = Utc::now();
        if !repository::settle(tx, before, &after).await? {
            return Err(PlacementError::Changed);
        }
    }
    Ok(())
}

/// Confirm that a failed reservation left neither row before releasing its marks.
pub async fn reservation_absent(
    tx: &Transaction<'_>,
    attempt: PlacementAttempt,
) -> Result<bool, PlacementError> {
    let row = tx
        .query_opt(
            "SELECT id FROM terminals WHERE id=$1
             UNION ALL SELECT id FROM workspace_panes WHERE id=$2 LIMIT 1",
            &[&attempt.terminal_id, &attempt.pane_id],
        )
        .await?;
    Ok(row.is_none())
}

/// The pane's current workspace and its committed layout removal.
#[derive(Debug)]
pub struct PlacementRemoval {
    pub workspace_id: Uuid,
    pub change: serde_json::Value,
}

/// Bind a live owned attempt with the same terminal identity the caller observed.
pub async fn bind_owned(
    tx: &Transaction<'_>,
    attempt: PlacementAttempt,
    captured: &Terminal,
) -> Result<bool, PlacementError> {
    let Some((_, binding)) = lock_owned_pane(tx, attempt, captured).await? else {
        return Ok(false);
    };
    if captured.state != State::Live
        || binding.is_some_and(|id| id != attempt.terminal_id)
        || !matches_attempt(tx, attempt, captured, State::Live).await?
    {
        return Ok(false);
    }
    if binding.is_some() {
        return Ok(true);
    }
    Ok(tx
        .execute(
            "UPDATE workspace_panes SET terminal_id=$1, updated_at=now()
             WHERE id=$2 AND owns_terminal AND terminal_id IS NULL",
            &[&attempt.terminal_id, &attempt.pane_id],
        )
        .await?
        == 1)
}

/// Delete only an unbound owned pane after this exact terminal attempt has a
/// durable exited outcome. The caller must commit before publishing the delta.
pub async fn rollback_owned(
    tx: &Transaction<'_>,
    attempt: PlacementAttempt,
    captured: &Terminal,
) -> Result<Option<PlacementRemoval>, PlacementError> {
    match lock_owned_pane(tx, attempt, captured).await? {
        Some((tab, None)) => remove_exited(tx, attempt, captured, tab).await,
        _ => Ok(None),
    }
}

/// Like `rollback_owned`, for a start that failed after its pane was bound: the
/// pane may also be bound, but only to this attempt's own terminal.
pub async fn rollback_failed_start(
    tx: &Transaction<'_>,
    attempt: PlacementAttempt,
    captured: &Terminal,
) -> Result<Option<PlacementRemoval>, PlacementError> {
    match lock_owned_pane(tx, attempt, captured).await? {
        Some((tab, binding)) if binding.is_none_or(|bound| bound == attempt.terminal_id) => {
            remove_exited(tx, attempt, captured, tab).await
        }
        _ => Ok(None),
    }
}

async fn remove_exited(
    tx: &Transaction<'_>,
    attempt: PlacementAttempt,
    captured: &Terminal,
    tab: model::Tab,
) -> Result<Option<PlacementRemoval>, PlacementError> {
    if !matches_attempt(tx, attempt, captured, State::Exited).await? {
        return Ok(None);
    }
    let workspace_id = tab.workspace_id;
    let change = layout_repository::remove_locked_pane(tx, attempt.pane_id, tab)
        .await
        .map_err(layout_error)?;
    Ok(Some(PlacementRemoval {
        workspace_id,
        change: serde_json::to_value(change)
            .map_err(|error| PlacementError::Layout(error.into()))?,
    }))
}

async fn lock_owned_pane(
    tx: &Transaction<'_>,
    attempt: PlacementAttempt,
    captured: &Terminal,
) -> Result<Option<(model::Tab, Option<Uuid>)>, PlacementError> {
    let (homes, mut tabs) = layout_repository::lock_pane_tabs(tx, &[attempt.pane_id], &[], None)
        .await
        .map_err(layout_error)?;
    let tab = tabs.remove(&homes[0]).ok_or(PlacementError::PaneMoved)?;
    let row = tx
        .query_opt(
            "SELECT p.terminal_id FROM workspace_panes p
             JOIN workspace_tabs tab ON tab.id=p.tab_id
             JOIN workspaces w ON w.id=tab.workspace_id
             WHERE p.id=$1 AND p.tab_id=$2 AND p.owns_terminal
             AND w.machine_id=$3 AND tab.project_id=$4 FOR UPDATE OF p",
            &[
                &attempt.pane_id,
                &tab.id,
                &captured.machine_id,
                &captured.project_id,
            ],
        )
        .await?;
    match row {
        Some(row) => {
            let binding = row.try_get(0).map_err(TransactionError::from)?;
            Ok(Some((tab, binding)))
        }
        None => Ok(None),
    }
}

async fn matches_attempt(
    tx: &Transaction<'_>,
    attempt: PlacementAttempt,
    captured: &Terminal,
    state: State,
) -> Result<bool, PlacementError> {
    let key = attempt.key();
    if captured.id != attempt.terminal_id || captured.spawn_key.as_deref() != Some(key.as_str()) {
        return Ok(false);
    }
    let Some(current) = repository::get_for_update(tx, attempt.terminal_id).await? else {
        return Ok(false);
    };
    Ok(current.state == state
        && current.backend == Backend::Native
        && current.ownership == captured.ownership
        && current.machine_id == captured.machine_id
        && current.project_id == captured.project_id
        && current.spawn_key == captured.spawn_key
        && current.attempt_generation == captured.attempt_generation
        && current.attempt_started_at == captured.attempt_started_at
        && current.host_epoch == captured.host_epoch
        && current.locator_key == captured.locator_key
        && current.locator == captured.locator)
}

fn layout_error(error: model::Error) -> PlacementError {
    match error {
        model::Error::NotFound(_) => PlacementError::PaneMoved,
        other => PlacementError::Layout(other.into()),
    }
}

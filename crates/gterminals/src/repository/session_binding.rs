//! Terminal rows bound to CLI sessions, ported from Python's `storage/terminals.py`
//! (`get_live_for_session` and `bind_session`), and the expiry fence bind refuses.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::{RepositoryError, Terminal};

/// The session that holds a terminal another session asks to bind.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Holder {
    pub session_id: Uuid,
    pub status: Option<String>,
    /// The stored `sessions.terminal_context`, undecoded.
    pub terminal_context: Option<Value>,
}

/// The newest pending or live terminal bound to `session_id`.
pub async fn live_for_session(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<Uuid>, RepositoryError> {
    tx.query_opt(
        "SELECT to_jsonb(id)::text FROM terminals
         WHERE session_id = $1::text::uuid AND state IN ('pending', 'live')
         ORDER BY updated_at DESC
         LIMIT 1",
        &[&session_id.to_string()],
    )
    .await?
    .map(|row| {
        let encoded: String = row.try_get(0).map_err(TransactionError::from)?;
        Ok(serde_json::from_str(&encoded)?)
    })
    .transpose()
}

/// The session other than `session_id` that `terminal_id` is bound to, if any.
pub async fn bound_holder(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
    session_id: Uuid,
) -> Result<Option<Holder>, RepositoryError> {
    tx.query_opt(
        "SELECT json_build_object(
                    'session_id', s.id,
                    'status', s.status,
                    'terminal_context', s.terminal_context)::text
         FROM terminals t JOIN sessions s ON s.id = t.session_id
         WHERE t.id = $1::text::uuid AND t.session_id <> $2::text::uuid",
        &[&terminal_id.to_string(), &session_id.to_string()],
    )
    .await?
    .map(|row| {
        let encoded: String = row.try_get(0).map_err(TransactionError::from)?;
        Ok(serde_json::from_str(&encoded)?)
    })
    .transpose()
}

/// What [`bind_session`] did to the terminal row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindOutcome {
    /// The row did not satisfy the bind guards and nothing changed.
    Refused,
    /// The row is bound to the session. `cleared_pane` names the pane whose label the
    /// bind cleared, for the caller to announce after commit.
    Bound { cleared_pane: Option<Uuid> },
}

/// Bind `session_id` to the terminal it started in.
///
/// Only a `terminal` session of the row's project binds a pending or live row no agent
/// run owns, and only while the row is unbound, already its own, or still bound to
/// `previous`: the holder the caller found no longer owns it. A bound session's other
/// settled gobby rows are detached in the same transaction. A bind that takes the row
/// from the session it was last bound to clears its pane label in the same transaction.
pub async fn bind_session(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
    session_id: Uuid,
    project_id: Uuid,
    previous: Option<Uuid>,
) -> Result<BindOutcome, RepositoryError> {
    let terminal = terminal_id.to_string();
    let session = session_id.to_string();
    // In-place web-chat continuation locks this row first. Take the session
    // lock before the terminal lock and re-evaluate the type after a wait.
    if tx
        .query_opt(
            "SELECT id FROM sessions WHERE id = $1::text::uuid
               AND session_type = 'terminal' FOR KEY SHARE",
            &[&session],
        )
        .await?
        .is_none()
    {
        return Ok(BindOutcome::Refused);
    }
    let bound = tx
        .query_opt(
            "WITH prior AS (
                 SELECT id, last_bound_session_id FROM terminals
                 WHERE id = $1::text::uuid FOR UPDATE
             )
             UPDATE terminals t
             SET session_id = s.id, last_bound_session_id = s.id, updated_at = now()
             FROM sessions s, prior
             WHERE t.id = prior.id AND s.id = $2::text::uuid
               AND t.agent_run_id IS NULL
               AND t.project_id = $3::text::uuid
               AND t.state IN ('pending', 'live')
               AND s.session_type = 'terminal'
               AND (t.session_id IS NOT DISTINCT FROM $4::text::uuid OR t.session_id = s.id)
             RETURNING prior.last_bound_session_id",
            &[
                &terminal,
                &session,
                &project_id.to_string(),
                &previous.map(|id| id.to_string()),
            ],
        )
        .await?;
    let Some(bound) = bound else {
        return Ok(BindOutcome::Refused);
    };
    let prior: Option<Uuid> = bound.try_get(0).map_err(TransactionError::from)?;
    let cleared_pane = match prior {
        Some(prior) if prior != session_id => crate::clear_pane_label(tx, terminal_id).await?,
        _ => None,
    };
    tx.execute(
        "UPDATE terminals SET session_id = NULL, updated_at = now()
         WHERE session_id = $1::text::uuid AND id <> $2::text::uuid
           AND ownership = 'gobby' AND agent_run_id IS NULL
           AND state NOT IN ('pending', 'live')",
        &[&session, &terminal],
    )
    .await?;
    Ok(BindOutcome::Bound { cleared_pane })
}

/// Lock `terminal_id` together with the open gobby panes `session_id` holds on this machine
/// and return the row of `terminal_id`, or none when an agent run owns it.
///
/// Callers hold the session row's lock. One statement takes every pane in id order and leaves
/// run-owned panes unlocked, so two binds cannot wait for each other's panes.
pub async fn lock_open_panes(
    tx: &Transaction<'_>,
    terminal_id: Uuid,
    session_id: Uuid,
    machine_id: Uuid,
) -> Result<Option<Terminal>, RepositoryError> {
    let locked = tx
        .query(
            "SELECT to_jsonb(t)::text AS terminal FROM terminals t
             WHERE t.agent_run_id IS NULL
               AND (t.id = $1::text::uuid
                    OR (t.session_id = $2::text::uuid AND t.machine_id = $3::text::uuid
                        AND t.ownership = 'gobby' AND t.state IN ('pending', 'live')))
             ORDER BY t.id
             FOR UPDATE",
            &[
                &terminal_id.to_string(),
                &session_id.to_string(),
                &machine_id.to_string(),
            ],
        )
        .await?;
    for row in locked {
        let encoded: String = row.try_get("terminal").map_err(TransactionError::from)?;
        let terminal: Terminal = serde_json::from_str(&encoded)?;
        if terminal.id == terminal_id {
            return Ok(Some(terminal));
        }
    }
    Ok(None)
}

/// Release every other open gobby pane `session_id` holds on this machine, after its CLI was
/// proven to sit in `bound` and [`bind_session`] bound it. A CLI sits in one pane, and a pane
/// left bound here would refuse its real owner. Panes an agent run owns stay bound.
pub async fn release_other_open_panes(
    tx: &Transaction<'_>,
    bound: Uuid,
    session_id: Uuid,
    machine_id: Uuid,
) -> Result<(), RepositoryError> {
    tx.execute(
        "UPDATE terminals SET session_id = NULL, updated_at = now()
         WHERE session_id = $1::text::uuid AND id <> $2::text::uuid
           AND machine_id = $3::text::uuid AND ownership = 'gobby'
           AND agent_run_id IS NULL AND state IN ('pending', 'live')",
        &[
            &session_id.to_string(),
            &bound.to_string(),
            &machine_id.to_string(),
        ],
    )
    .await?;
    Ok(())
}

/// The newest orphaned terminal bound to `session_id` that no agent run owns: a row an
/// earlier expiry fenced, or one Python could not kill. Expiry treats it as tracked, so a
/// retry refuses it instead of signalling the recorded CLI process.
pub async fn orphaned_for_session(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<Uuid>, RepositoryError> {
    tx.query_opt(
        "SELECT to_jsonb(id)::text FROM terminals
         WHERE session_id = $1::text::uuid AND state = 'orphaned' AND agent_run_id IS NULL
         ORDER BY updated_at DESC
         LIMIT 1",
        &[&session_id.to_string()],
    )
    .await?
    .map(|row| {
        let encoded: String = row.try_get(0).map_err(TransactionError::from)?;
        Ok(serde_json::from_str(&encoded)?)
    })
    .transpose()
}

/// Fence a live terminal `session_id` holds for expiry: live becomes orphaned, which every
/// bind refuses, on the attempt the caller read. True when this row changed.
pub async fn fence_expiry(
    tx: &Transaction<'_>,
    terminal: &Terminal,
    session_id: Uuid,
) -> Result<bool, RepositoryError> {
    Ok(tx
        .execute(
            "UPDATE terminals SET state = 'orphaned', updated_at = now()
             WHERE id = $1::text::uuid AND state = 'live' AND session_id = $2::text::uuid
               AND agent_run_id IS NULL AND backend = 'native'
               AND host_epoch IS NOT DISTINCT FROM $3 AND attempt_generation = $4",
            &[
                &terminal.id.to_string(),
                &session_id.to_string(),
                &terminal.host_epoch,
                &terminal.attempt_generation,
            ],
        )
        .await?
        == 1)
}

/// Settle a fenced terminal exited after its kill was proven: orphaned becomes exited on
/// the attempt [`fence_expiry`] fenced. False when it was already settled.
pub async fn settle_fenced_expiry(
    tx: &Transaction<'_>,
    terminal: &Terminal,
) -> Result<bool, RepositoryError> {
    Ok(tx
        .execute(
            "UPDATE terminals SET state = 'exited', updated_at = now()
             WHERE id = $1::text::uuid AND state = 'orphaned' AND backend = 'native'
               AND host_epoch IS NOT DISTINCT FROM $2 AND attempt_generation = $3",
            &[
                &terminal.id.to_string(),
                &terminal.host_epoch,
                &terminal.attempt_generation,
            ],
        )
        .await?
        == 1)
}

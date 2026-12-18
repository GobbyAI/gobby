//! Who may stop or kill another seat's agent run, ported from
//! `src/gobby/agents/termination_authority.py`. Daemon-internal terminations do not pass
//! through it. Dormant: no production caller yet.

use gobby_core::capabilities::holds_capability;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::messaging::admission::{DefinitionSource, SeatRow, seat_rows, seat_rows_in};

/// Declared in a definition's `capabilities` to stop or kill any seat's run.
pub const STOP_ANY_SEAT: &str = "stop_any_seat";

/// The refusal code returned before any signal or cancel.
pub const NOT_OWNED_ERROR: &str = "agent_stop_not_owned";

/// Spawner hops walked from a run upward, the default agent depth limit. A deeper chain is
/// refused.
const MAX_SPAWNER_HOPS: usize = 5;

/// Whether `caller` may stop or kill a run.
///
/// Admits, in order: a request with no caller session, which only an operator-authenticated
/// request can be; the run's own session; a caller on the spawner chain, starting at the
/// run's recorded spawner; an unspawned operator terminal; and a caller whose definition
/// holds [`STOP_ANY_SEAT`]. Only that last step reads a definition. `Err` is a storage
/// failure and admits nobody.
///
/// `None` is admitted unchecked: the request boundary must first refuse a wrapper request
/// without a session and a caller whose identity it could not establish.
pub async fn caller_may_terminate(
    pool: &Pool,
    definitions: &dyn DefinitionSource,
    caller: Option<Uuid>,
    spawner: Uuid,
    run_session: Option<Uuid>,
) -> Result<bool, DomainError> {
    let Some(caller) = caller else {
        return Ok(true);
    };
    if run_session == Some(caller) || on_spawner_chain(pool, caller, spawner).await? {
        return Ok(true);
    }
    let seats = seat_rows(pool, &[caller]).await?;
    seat_may_terminate(definitions, seats.first(), None).await
}

/// [`caller_may_terminate`] read inside the caller's transaction, so a run row it holds
/// stays held while the authority is decided.
pub(crate) async fn caller_may_terminate_in(
    tx: &Transaction<'_>,
    definitions: &dyn DefinitionSource,
    caller: Option<Uuid>,
    spawner: Uuid,
    run_session: Option<Uuid>,
) -> Result<bool, DomainError> {
    let Some(caller) = caller else {
        return Ok(true);
    };
    if run_session == Some(caller)
        || spawner_chain_in(tx, caller, spawner)
            .await
            .map_err(DomainError::internal)?
    {
        return Ok(true);
    }
    let seats = seat_rows_in(tx, &[caller]).await?;
    seat_may_terminate(definitions, seats.first(), Some(tx)).await
}

/// The seat steps; the definition is read in `tx` when there is one.
async fn seat_may_terminate(
    definitions: &dyn DefinitionSource,
    seat: Option<&SeatRow>,
    tx: Option<&Transaction<'_>>,
) -> Result<bool, DomainError> {
    let Some(seat) = seat else {
        return Ok(false);
    };
    if seat.operator_terminal {
        return Ok(true);
    }
    let definition = match tx {
        Some(tx) => seat.definition_in(tx, definitions).await?,
        None => seat.definition(definitions).await?,
    };
    Ok(definition.is_some_and(|facts| holds_capability(&facts.capabilities, STOP_ANY_SEAT)))
}

/// Whether the caller spawned the run, or spawned one of its spawner's spawners.
async fn on_spawner_chain(pool: &Pool, caller: Uuid, spawner: Uuid) -> Result<bool, DomainError> {
    pool.transaction(None, async |tx| spawner_chain_in(tx, caller, spawner).await)
        .await
        .map_err(DomainError::internal)
}

async fn spawner_chain_in(
    tx: &Transaction<'_>,
    caller: Uuid,
    spawner: Uuid,
) -> Result<bool, TransactionError> {
    let mut seen = Vec::with_capacity(MAX_SPAWNER_HOPS);
    let mut current = Some(spawner);
    for _ in 0..MAX_SPAWNER_HOPS {
        let Some(session) = current.filter(|session| !seen.contains(session)) else {
            return Ok(false);
        };
        if session == caller {
            return Ok(true);
        }
        seen.push(session);
        current = match tx
            .query_opt(
                "SELECT parent_session_id FROM sessions WHERE id = $1",
                &[&session],
            )
            .await?
        {
            Some(row) => row.try_get(0)?,
            None => None,
        };
    }
    Ok(false)
}

/// The refusal both termination tools return for a run the caller does not own.
pub fn not_owned_refusal(run_id: &str) -> Value {
    not_owned(&format!("Agent run {run_id}"), "run_id", run_id)
}

/// The refusal for a parent session's helper runs the caller does not own.
pub fn helpers_not_owned_refusal(parent_session_id: &str) -> Value {
    not_owned(
        &format!("Helper runs of parent session {parent_session_id}"),
        "parent_session_id",
        parent_session_id,
    )
}

fn not_owned(subject: &str, target: &str, id: &str) -> Value {
    json!({
        "success": false,
        "error_code": NOT_OWNED_ERROR,
        target: id,
        "error": format!(
            "{subject} can only be stopped by its spawner chain \
             or a seat whose definition declares {STOP_ANY_SEAT}."
        ),
    })
}

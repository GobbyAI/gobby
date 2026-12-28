//! Owner interface for fresh-session retirement.

use chrono::Utc;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableTransfer, mutate_in};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::events::StatusEffects;
use crate::handoff_state::{retire_session_handoff, retire_session_handoff_in};
use crate::hook_rows::HookMutationScope;
use crate::model::{SessionRow, TERMINAL_OWNER_STATUSES, terminal_context};
use crate::mutate::{
    StatusMutationError, StatusSink, status_transition, update_status, update_status_in,
};
use crate::recorded_process::same_process;
use crate::store::{RowLock, SessionSelector, session_row, session_rows};

const FRESH_SESSION_RETIRED: &str = "fresh_session_retired";

/// Releases a still-open claim through the tasks owner.
pub trait ClearSuccessorClaims: Send + Sync {
    fn release_if_owned(
        &self,
        task_id: Uuid,
        predecessor_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>>;
}

pub async fn bind_native_clear_successor(
    pool: &Pool,
    successor_id: Uuid,
    claims: &dyn ClearSuccessorClaims,
    status: &StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    let Some((predecessor_id, previous_status)) = predecessor(pool, successor_id)
        .await
        .map_err(DomainError::internal)?
    else {
        return Ok(None);
    };
    let updated = update_status(pool, predecessor_id, "expired", status).await?;
    if updated.is_none() {
        return Ok(None);
    }
    retire_session_handoff(pool, predecessor_id).await?;
    pool.transaction(None, async |tx| {
        mutate_in(
            tx,
            predecessor_id,
            &[FRESH_SESSION_RETIRED],
            false,
            |variables| {
                variables.insert(FRESH_SESSION_RETIRED.to_owned(), Value::Bool(true));
                ((), true)
            },
        )
        .await
    })
    .await
    .map_err(DomainError::internal)?;

    finish_clear_retirement(pool, predecessor_id, &previous_status, claims, status).await
}

/// Both identities come from the same admitted clear operation.
pub struct VerifiedClearSuccessor<'a> {
    pub scope: HookMutationScope,
    pub source: &'a str,
    pub predecessor_id: Uuid,
    pub predecessor_external_id: &'a str,
    pub successor_id: Uuid,
    pub successor_external_id: &'a str,
}

pub async fn bind_verified_clear_successor(
    pool: &Pool,
    clear: VerifiedClearSuccessor<'_>,
    claims: &dyn ClearSuccessorClaims,
    status: &StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    if clear.predecessor_id == clear.successor_id {
        return Ok(None);
    }
    let ids = [clear.predecessor_id, clear.successor_id];
    let lock = SessionVariableTransfer::new(ids);
    let previous_status = pool
        .transaction(Some(&lock), async |tx| -> Result<_, StatusMutationError> {
            // A message between the two holds one row's key while it waits for the other, so no
            // lock taken here, or later on the predecessor, may refuse a foreign key check.
            let rows = session_rows(
                tx,
                SessionSelector::SessionIds(&ids),
                RowLock::ForNoKeyUpdate,
            )
            .await?;
            let find = |id, external: &str| {
                rows.iter().find(|row| {
                    row.id == id
                        && clear.scope.matches(row)
                        && row.source == clear.source
                        && row.external_id == external
                        && row.session_type == "terminal"
                })
            };
            let Some(previous) = find(clear.predecessor_id, clear.predecessor_external_id) else {
                return Ok(None);
            };
            let Some(successor) = find(clear.successor_id, clear.successor_external_id) else {
                return Ok(None);
            };
            let Some(
                previous_status @ ("active" | "paused" | "waiting" | "idle" | "awaiting_handoff"
                | "expired"),
            ) = previous.status.as_deref()
            else {
                return Ok(None);
            };
            if successor.parent_session_id.is_some()
                || successor.agent_depth != previous.agent_depth
                || successor.created_at < previous.created_at
                || !successor
                    .status
                    .as_deref()
                    .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
            {
                return Ok(None);
            }
            let (Some(Value::Object(previous_context)), Some(Value::Object(successor_context))) = (
                terminal_context(previous.terminal_context.as_ref()),
                terminal_context(successor.terminal_context.as_ref()),
            ) else {
                return Ok(None);
            };
            if !same_process(&successor_context, &previous_context) {
                return Ok(None);
            }
            if update_status_in(tx, previous.id, "expired", None, status.clone())
                .await?
                .is_none()
            {
                return Ok(None);
            }
            retire_session_handoff_in(tx, previous.id).await?;
            mutate_in(
                tx,
                previous.id,
                &[FRESH_SESSION_RETIRED],
                false,
                |variables| {
                    variables.insert(FRESH_SESSION_RETIRED.to_owned(), Value::Bool(true));
                    ((), true)
                },
            )
            .await
            .map_err(DomainError::internal)?;
            Ok(Some(previous_status.to_owned()))
        })
        .await
        .map_err(|error| error.0)?;
    let Some(previous_status) = previous_status else {
        return Ok(None);
    };
    finish_clear_retirement(pool, clear.predecessor_id, &previous_status, claims, status).await
}

async fn finish_clear_retirement(
    pool: &Pool,
    predecessor_id: Uuid,
    previous_status: &str,
    claims: &dyn ClearSuccessorClaims,
    status: &StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    let candidates = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query(
                "SELECT id FROM tasks WHERE claimed_by_session_id = $1 AND closed_at IS NULL",
                &[&predecessor_id],
            )
            .await?
            .into_iter()
            .map(|row| Ok(row.try_get::<_, Uuid>(0)?))
            .collect::<Result<Vec<_>, _>>()
        })
        .await
        .map_err(DomainError::internal)?;
    for task_id in candidates {
        if claims.release_if_owned(task_id, predecessor_id).await? {
            release_claim_variables(pool, predecessor_id, task_id).await?;
        }
    }

    let ended = pool
        .transaction(None, async |tx| session_row(tx, predecessor_id).await)
        .await
        .map_err(DomainError::internal)?;
    if let Some(row) = &ended
        && previous_status == "expired"
    {
        status(StatusEffects {
            session_id: row.id,
            project_id: row.project_id,
            event: "",
            transition: Some(status_transition(row, "expired", Utc::now())),
        });
    }
    Ok(ended)
}

async fn predecessor(
    pool: &Pool,
    successor_id: Uuid,
) -> Result<Option<(Uuid, String)>, TransactionError> {
    pool.transaction(None, async |tx| {
        let Some(successor) = session_row(tx, successor_id).await? else {
            return Ok(None);
        };
        if successor.session_type != "terminal"
            || successor.parent_session_id.is_some()
            || !successor
                .status
                .as_deref()
                .is_some_and(|s| TERMINAL_OWNER_STATUSES.contains(&s))
        {
            return Ok(None);
        }
        let Some(Value::Object(context)) = terminal_context(successor.terminal_context.as_ref())
        else {
            return Ok(None);
        };
        let parent_pid = match context.get("parent_pid") {
            Some(Value::Number(pid)) => pid.to_string(),
            Some(Value::String(pid)) if !pid.is_empty() => pid.clone(),
            _ => return Ok(None),
        };
        let candidates = tx
            .query(
                "SELECT id, status, terminal_context FROM sessions
             WHERE project_id = $1 AND machine_id = $2 AND source = $3
               AND session_type = 'terminal' AND agent_depth = $4
               AND status IN ('active', 'paused', 'waiting', 'idle', 'awaiting_handoff', 'expired')
               AND id <> $5 AND created_at <= $6 AND terminal_context ->> 'parent_pid' = $7
             ORDER BY last_activity DESC, id DESC LIMIT 250",
                &[
                    &successor.project_id,
                    &successor.machine_id,
                    &successor.source,
                    &successor.agent_depth,
                    &successor.id,
                    &successor.created_at,
                    &parent_pid,
                ],
            )
            .await?;
        for candidate in candidates {
            let stored: Option<Value> = candidate.try_get("terminal_context")?;
            if let Some(Value::Object(stored)) = terminal_context(stored.as_ref())
                && same_process(&context, &stored)
            {
                return Ok(Some((
                    candidate.try_get("id")?,
                    candidate.try_get("status")?,
                )));
            }
        }
        Ok(None)
    })
    .await
}

async fn release_claim_variables(
    pool: &Pool,
    session_id: Uuid,
    task_id: Uuid,
) -> Result<(), DomainError> {
    pool.transaction(None, async |tx| {
        mutate_in(
            tx,
            session_id,
            &["claimed_tasks", "task_claimed", "task_has_commits"],
            false,
            |variables| {
                let mut tasks = variables
                    .get("claimed_tasks")
                    .and_then(Value::as_object)
                    .map(|tasks| {
                        tasks
                            .iter()
                            .map(|(key, value)| {
                                (
                                    key.clone(),
                                    Value::String(crate::variables::python_str(value)),
                                )
                            })
                            .collect::<Map<_, _>>()
                    })
                    .unwrap_or_default();
                tasks.remove(&task_id.to_string());
                let has_claims = !tasks.is_empty();
                let active = variables
                    .get("active_task_id")
                    .and_then(Value::as_str)
                    .filter(|id| tasks.contains_key(*id))
                    .map_or(Value::Null, |id| Value::String(id.to_owned()));
                let mut changed = false;
                for (key, value) in [
                    ("claimed_tasks", Value::Object(tasks)),
                    ("task_claimed", Value::Bool(has_claims)),
                    ("active_task_id", active),
                ] {
                    changed |= variables.get(key) != Some(&value);
                    variables.insert(key.to_owned(), value);
                }
                if !has_claims {
                    changed |= variables.get("task_has_commits") != Some(&Value::Bool(false));
                    variables.insert("task_has_commits".to_owned(), Value::Bool(false));
                }
                ((), changed)
            },
        )
        .await
    })
    .await
    .map_err(DomainError::internal)
}

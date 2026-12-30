//! Scoped status and transcript settlement for an already-bound SessionStart.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation};

use super::compact_recovery::{empty, ended, retained};
use super::ghost_locks::{Attempt, Halt, rows_held};
use super::preparation_reads::matches_process;
use super::{
    DomainError, HookCacheRefresh, HookMutationScope, HookRows, Map, Row, SessionRow,
    TERMINAL_OWNER_STATUSES, Utc, Uuid, Value, locked_row, mutate_in, terminal_backfill,
    terminal_context,
};
use crate::{
    compact_continuation::confirmed_compact_wait,
    handoff_state::{FOUND_WORK_GATE, found_work_gate_is_armed},
    model::isoformat,
    register::past_revival_horizon,
};

const COMPACT_MARKER: &str = "handoff_source";

pub enum StartRefreshKind<'a> {
    PreCreated {
        terminal_context: Option<&'a Map<String, Value>>,
    },
    CanonicalCompact,
}

/// Settled identity rechecked before a SessionStart write.
#[derive(Clone, Copy)]
pub struct HookStartTarget<'a> {
    pub session_id: Uuid,
    pub scope: HookMutationScope,
    pub source: &'a str,
    pub external_id: &'a str,
    pub session_type: &'a str,
}

impl HookStartTarget<'_> {
    fn matches(&self, row: &SessionRow) -> bool {
        self.scope.matches(row)
            && row.source == self.source
            && row.external_id == self.external_id
            && row.session_type == self.session_type
    }
}

/// Refreshes an already bound row without changing its external ID.
pub struct HookStartRefresh<'a> {
    pub target: HookStartTarget<'a>,
    pub accepted_transcript_path: Option<&'a str>,
    pub kind: StartRefreshKind<'a>,
}

#[derive(Clone, Copy)]
pub enum StartFact {
    FreshIdentity,
    IndexAvailable,
    ParentTurn,
    RestoreFoundWork,
}

/// What a compact start did to the canonical row it names. Every outcome but `Activated`
/// leaves the row as it was.
#[derive(Debug)]
pub enum CompactRefresh {
    Activated(Box<SessionRow>),
    /// No row answers for the target any more.
    NotFound,
    Deleted,
    /// Another session on the same CLI did work of its own.
    Conflict,
    /// An expired row that no compaction marked.
    Unreconciled,
}

impl HookRows<'_> {
    /// Brings back the canonical row of a compacted session, or says why it stays as it is.
    pub async fn refresh_compact_start(
        &self,
        target: HookStartTarget<'_>,
        accepted_transcript_path: Option<&str>,
    ) -> Result<CompactRefresh, DomainError> {
        self.refresh_start(HookStartRefresh {
            target,
            accepted_transcript_path,
            kind: StartRefreshKind::CanonicalCompact,
        })
        .await
    }

    pub fn is_local_session_start(&self, machine: Uuid) -> bool {
        machine == self.local_machine
    }

    pub async fn refresh_session_start(&self, input: HookStartRefresh<'_>) -> Row {
        Ok(match self.refresh_start(input).await? {
            CompactRefresh::Activated(row) => Some(*row),
            _ => None,
        })
    }

    async fn refresh_start(
        &self,
        input: HookStartRefresh<'_>,
    ) -> Result<CompactRefresh, DomainError> {
        let target = input.target;
        if !self.is_local_session_start(target.scope.machine_id) || target.external_id.is_empty() {
            return Ok(CompactRefresh::NotFound);
        }
        let mut attempt = Attempt::First;
        let refreshed = loop {
            match self.refresh_once(&input, attempt).await {
                Ok(refreshed) => break refreshed,
                Err(Halt::InUse(row)) => row.wait(self.pool, self.ghost_wait).await?,
                Err(Halt::Conflict(_)) => break CompactRefresh::Conflict,
                Err(Halt::Failed(error)) => return Err(error),
            }
            attempt = Attempt::Last;
        };
        if matches!(input.kind, StartRefreshKind::CanonicalCompact)
            && let CompactRefresh::Activated(row) = &refreshed
        {
            self.apply_cache_refresh(HookCacheRefresh::for_row(row))
                .await;
        }
        Ok(refreshed)
    }

    /// Decides and writes the refresh under the row's lock.
    async fn refresh_once(
        &self,
        input: &HookStartRefresh<'_>,
        attempt: Attempt,
    ) -> Result<CompactRefresh, Halt> {
        let target = input.target;
        let lock = SessionVariableMutation {
            session_id: target.session_id,
        };
        self.pool
            .transaction(Some(&lock), async |tx| -> Result<_, Halt> {
                let Some(row) = rows_held(tx, &[target.session_id]).await?.pop().filter(|row| target.matches(row)) else {
                    return Ok(CompactRefresh::NotFound);
                };
                let status = row.status.as_deref();
                let mut ghosts = Vec::new();
                let (patch, compact) = match input.kind {
                    StartRefreshKind::PreCreated { terminal_context }
                        if !matches!(status, Some("expired" | "deleted")) =>
                    {
                        (terminal_backfill(terminal_context, &row), false)
                    }
                    StartRefreshKind::CanonicalCompact
                        if row.session_type == "terminal" && status.is_some_and(|status|
                            TERMINAL_OWNER_STATUSES.contains(&status) || status == "expired") =>
                    {
                        if past_revival_horizon(&row, Utc::now()) {
                            return Ok(CompactRefresh::Unreconciled);
                        }
                        let Some(found) = compact_ghosts(tx, target.scope, &row).await? else {
                            return Ok(CompactRefresh::Conflict);
                        };
                        ghosts = found;
                        let marked = mutate_in(tx, row.id, &[COMPACT_MARKER], false, |vars| {
                            let marked = vars.get(COMPACT_MARKER).and_then(Value::as_str) == Some("compact");
                            if marked {
                                vars.remove(COMPACT_MARKER);
                            }
                            (marked, marked)
                        }).await?;
                        if status == Some("expired") && !marked {
                            return Ok(CompactRefresh::Unreconciled);
                        }
                        let new_transcript = input.accepted_transcript_path.is_some_and(|path|
                            row.transcript_path.as_deref() != Some(path));
                        if status == Some("active") && !marked && !new_transcript {
                            self.mark_start(tx, row.id).await?;
                            self.delete_free_ghosts(tx, &ghosts, attempt).await?;
                            return Ok(CompactRefresh::Activated(Box::new(row)));
                        }
                        (None, true)
                    }
                    _ if status == Some("deleted") => return Ok(CompactRefresh::Deleted),
                    _ => return Ok(CompactRefresh::Unreconciled),
                };

                let settled_status = if compact && status == Some("awaiting_handoff")
                    && confirmed_compact_wait(tx, row.id).await?.is_some()
                {
                    "awaiting_handoff"
                } else {
                    "active"
                };
                let now = Utc::now();
                tx.execute(
                    "UPDATE sessions SET status = $6,
                        transcript_path = COALESCE($2, transcript_path),
                        terminal_context = CASE WHEN $3::jsonb IS NULL THEN terminal_context
                            ELSE COALESCE(terminal_context, '{}'::jsonb) || $3 END,
                        transcript_processed = CASE WHEN $4 THEN FALSE ELSE transcript_processed END,
                        last_activity = CASE WHEN $4 THEN $5 ELSE last_activity END,
                        updated_at = $5 WHERE id = $1",
                    &[&row.id, &input.accepted_transcript_path, &patch, &compact, &now, &settled_status],
                ).await?;
                let updated = self.updated_status_row(tx, &row, Some(settled_status), now).await?;
                // A row the update missed was deleted under the lock (session_activity.py:172-176).
                let Some(updated) = updated else {
                    return Ok(CompactRefresh::Deleted);
                };
                self.mark_start(tx, row.id).await?;
                self.delete_free_ghosts(tx, &ghosts, attempt).await?;
                Ok(CompactRefresh::Activated(Box::new(updated)))
            })
            .await
    }

    /// Reads the fact and updates variables under the same session fence.
    pub async fn settle_start_fact(
        &self,
        target: HookStartTarget<'_>,
        fact: StartFact,
    ) -> Result<(), DomainError> {
        self.settle_fact_for(target, fact, "active").await
    }

    /// Settles a fact on the start's own row that materialize accepted already expired. Under
    /// the lock the row must still be `expired`; it stays expired (`activate_materialized_session`
    /// in Python writes no status either).
    pub async fn settle_expired_start_fact(
        &self,
        target: HookStartTarget<'_>,
        fact: StartFact,
    ) -> Result<(), DomainError> {
        self.settle_fact_for(target, fact, "expired").await
    }

    async fn settle_fact_for(
        &self,
        target: HookStartTarget<'_>,
        fact: StartFact,
        status: &str,
    ) -> Result<(), DomainError> {
        if !self.is_local_session_start(target.scope.machine_id) || target.external_id.is_empty() {
            return Ok(());
        }
        let session_id = target.session_id;
        let lock = SessionVariableMutation { session_id };
        self.pool
            .transaction(Some(&lock), async |tx| -> Result<_, SessionVariableError> {
                let Some(row) = locked_row(tx, session_id)
                    .await?
                    .filter(|row| target.matches(row) && row.status.as_deref() == Some(status))
                else {
                    return Ok(());
                };
                match fact {
                    StartFact::FreshIdentity if row.agent_run_id.is_none() => {
                        const KEYS: &[&str] = &["_agent_type", "_clear_identity_reset"];
                        mutate_in(tx, session_id, KEYS, true, |vars| {
                            let changed = vars.get(KEYS[0]).and_then(Value::as_str)
                                != Some("default")
                                || vars.get(KEYS[1]) != Some(&Value::Bool(true));
                            if changed {
                                vars.insert(KEYS[0].into(), Value::String("default".into()));
                                vars.insert(KEYS[1].into(), Value::Bool(true));
                            }
                            ((), changed)
                        })
                        .await?;
                    }
                    StartFact::FreshIdentity => {}
                    StartFact::IndexAvailable => {
                        let indexed = tx
                            .query_opt(
                                "SELECT 1 FROM code_indexed_project_states
                             WHERE machine_id = $1 AND project_id = $2 AND total_symbols > 0",
                                &[&target.scope.machine_id, &target.scope.project_id],
                            )
                            .await?
                            .is_some();
                        if indexed {
                            let key = "code_index_available";
                            mutate_in(tx, session_id, &[key], true, |vars| {
                                let changed = vars.get(key) != Some(&Value::Bool(true));
                                if changed {
                                    vars.insert(key.into(), Value::Bool(true));
                                }
                                ((), changed)
                            })
                            .await?;
                        }
                    }
                    StartFact::ParentTurn => {
                        let key = "parent_turn_seq";
                        mutate_in(tx, session_id, &[key], true, |vars| {
                            let absent = !vars.contains_key(key);
                            if absent {
                                vars.insert(key.into(), Value::from(0));
                            }
                            ((), absent)
                        })
                        .await?;
                    }
                    StartFact::RestoreFoundWork => {
                        let earliest = tx
                            .query_one(
                                "SELECT MIN(created_at) FROM session_tasks
                             WHERE session_id = $1 AND action IN ('claimed', 'closed')",
                                &[&session_id],
                            )
                            .await?
                            .try_get::<_, Option<chrono::DateTime<Utc>>>(0)
                            .map_err(super::TransactionError::from)?;
                        mutate_in(
                            tx,
                            session_id,
                            &[FOUND_WORK_GATE],
                            earliest.is_some(),
                            |vars| {
                                let value = match earliest {
                                    Some(at) if !found_work_gate_is_armed(vars) => {
                                        Some(Value::String(isoformat(&at)))
                                    }
                                    None if vars.contains_key(FOUND_WORK_GATE) => Some(Value::Null),
                                    _ => None,
                                };
                                let changed = value
                                    .as_ref()
                                    .is_some_and(|value| vars.get(FOUND_WORK_GATE) != Some(value));
                                if changed && let Some(value) = value {
                                    vars.insert(FOUND_WORK_GATE.into(), value);
                                }
                                ((), changed)
                            },
                        )
                        .await?;
                    }
                }
                Ok(())
            })
            .await
            .map_err(DomainError::internal)
    }
}

/// The rows a compact start of `current` competes with (session_activity.py:113-158): later
/// terminal rows of its machine on the same CLI process, locked. An empty, unreferenced row of
/// the admitted project and CLI is a ghost to delete; one outside them is left alone. Any other
/// row that has not ended is a conflict, answered `None`. A row with no terminal context has
/// no competitors.
async fn compact_ghosts(
    tx: &Transaction<'_>,
    scope: HookMutationScope,
    current: &SessionRow,
) -> Result<Option<Vec<SessionRow>>, TransactionError> {
    let Some(Value::Object(context)) = terminal_context(current.terminal_context.as_ref()) else {
        return Ok(Some(Vec::new()));
    };
    // Read without a lock, so that a session on another process is never held.
    let later = tx
        .query(
            "SELECT id, terminal_context FROM sessions
             WHERE machine_id = $1 AND session_type = 'terminal'
               AND status IS DISTINCT FROM 'deleted' AND (created_at, id) > ($3, $2)",
            &[&scope.machine_id, &current.id, &current.created_at],
        )
        .await?;
    let mut ids: Vec<Uuid> = Vec::new();
    for row in &later {
        let stored: Option<Value> = row.try_get("terminal_context")?;
        if matches_process(stored.as_ref(), &context) {
            ids.push(row.try_get("id")?);
        }
    }
    let mut ghosts = Vec::new();
    for row in rows_held(tx, &ids).await? {
        // The row may have changed before the lock.
        if row.machine_id != scope.machine_id
            || row.session_type != "terminal"
            || row.status.as_deref() == Some("deleted")
            || !matches_process(row.terminal_context.as_ref(), &context)
        {
            continue;
        }
        if empty(&row) && !retained(tx, row.id).await? {
            if scope.matches(&row) && row.source == current.source {
                ghosts.push(row);
            }
        } else if !ended(row.status.as_deref()) {
            return Ok(None);
        }
    }
    Ok(Some(ghosts))
}

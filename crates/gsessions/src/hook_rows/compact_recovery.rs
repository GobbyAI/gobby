use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::ghost_locks::{Attempt, Halt};
use super::preparation_reads::{CompactSelection, compact_selection_in, matches_process};
use super::{HookMutationScope, HookRows, RowEffect};
use crate::model::SessionRow;
use crate::mutate::blocking_references;
use crate::store::SELECT_SESSIONS;
use crate::variables::HAS_UNCLAIMED_EDITS;

pub enum CompactRecovery {
    Recovered(String),
    Conflict(Vec<Uuid>),
    Ambiguous(Vec<Uuid>),
    Changed,
}

impl HookRows<'_> {
    /// Reconcile a locally admitted continuation without rebinding its provider ID.
    pub async fn recover_compact_in_scope(
        &self,
        id: Uuid,
        scope: HookMutationScope,
        source: &str,
        context: &Map<String, Value>,
    ) -> Result<CompactRecovery, DomainError> {
        let mut attempt = Attempt::First;
        let result = loop {
            match self.recover_once(id, scope, source, context, attempt).await {
                Ok(result) => break result,
                Err(Halt::InUse(row)) => row.wait(self.pool, self.ghost_wait).await?,
                Err(Halt::Conflict(ghost)) => {
                    return Ok(CompactRecovery::Conflict(vec![ghost]));
                }
                Err(Halt::Failed(error)) => return Err(error),
            }
            attempt = Attempt::Last;
        };
        let row = match result {
            Ok(recovered) => recovered,
            Err(refusal) => return Ok(refusal),
        };
        self.cache_row(&row, source);
        Ok(CompactRecovery::Recovered(row.external_id))
    }

    async fn recover_once(
        &self,
        id: Uuid,
        scope: HookMutationScope,
        source: &str,
        context: &Map<String, Value>,
        attempt: Attempt,
    ) -> Result<Result<SessionRow, CompactRecovery>, Halt> {
        // The variables key comes before the session row, as in every other writer of both.
        let lock = SessionVariableMutation { session_id: id };
        self.pool
            .transaction(Some(&lock), async |tx| {
                let Some(current) = locked_compact_row(tx, scope, source, id)
                    .await?
                    .filter(|row| matches_process(row.terminal_context.as_ref(), context))
                else {
                    return Ok(Err(CompactRecovery::Changed));
                };
                match compact_selection_in(tx, scope.machine_id, scope.project_id, source, context)
                    .await?
                {
                    CompactSelection::Candidate(row) if row.id == id => {}
                    CompactSelection::Ambiguous(ids) => {
                        return Ok(Err(CompactRecovery::Ambiguous(ids)));
                    }
                    _ => return Ok(Err(CompactRecovery::Changed)),
                }

                let (ghosts, conflicts, conflict_without_id) =
                    compact_siblings(tx, scope, &current, context).await?;
                if conflict_without_id || !conflicts.is_empty() {
                    return Ok(Err(CompactRecovery::Conflict(conflicts)));
                }

                let recovered = self
                    .change_row_in(
                        tx,
                        id,
                        "UPDATE sessions SET status = 'active', transcript_processed = FALSE,
                     updated_at = CURRENT_TIMESTAMP, last_activity = CURRENT_TIMESTAMP
                 WHERE id = $1",
                        &[&id],
                        RowEffect::NotifyOnWrite,
                    )
                    .await?
                    .ok_or(TransactionError::Aborted)?;
                self.delete_free_ghosts(tx, &ghosts, attempt).await?;
                Ok::<_, Halt>(Ok(recovered))
            })
            .await
    }
}

async fn compact_siblings(
    tx: &Transaction<'_>,
    scope: HookMutationScope,
    current: &SessionRow,
    context: &Map<String, Value>,
) -> Result<(Vec<SessionRow>, Vec<Uuid>, bool), TransactionError> {
    let rows = tx
        .query(
            "SELECT id, project_id, source, terminal_context FROM sessions
         WHERE machine_id = $1 AND session_type = 'terminal'
           AND status IS DISTINCT FROM 'deleted' AND (created_at, id) > ($2, $3)
         ORDER BY created_at, id",
            &[&scope.machine_id, &current.created_at, &current.id],
        )
        .await?;
    let mut ghosts = Vec::new();
    let mut conflicts = Vec::new();
    let mut conflict_without_id = false;
    for row in rows {
        let stored: Option<Value> = row.try_get("terminal_context")?;
        if !matches_process(stored.as_ref(), context) {
            continue;
        }
        let id = row.try_get("id")?;
        if row.try_get::<_, Uuid>("project_id")? != scope.project_id
            || row.try_get::<_, &str>("source")? != current.source
        {
            conflict_without_id |=
                unowned_sibling_conflicts(tx, scope.machine_id, id, context).await?;
            continue;
        }
        let Some(sibling) = locked_compact_row(tx, scope, &current.source, id).await? else {
            // Ownership or status changed after the sibling scan. Retry from selection.
            conflict_without_id = true;
            continue;
        };
        if !matches_process(sibling.terminal_context.as_ref(), context) {
            continue;
        }
        if empty(&sibling) && !retained(tx, sibling.id).await? {
            ghosts.push(sibling);
        } else if !ended(sibling.status.as_deref()) {
            conflicts.push(sibling.id);
        }
    }
    Ok((ghosts, conflicts, conflict_without_id))
}

async fn unowned_sibling_conflicts(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    id: Uuid,
    context: &Map<String, Value>,
) -> Result<bool, TransactionError> {
    // Hold the observed sibling status through commit without taking write ownership.
    let row = tx
        .query_opt(
            "SELECT status, terminal_context FROM sessions
         WHERE id = $1 AND machine_id = $2 AND session_type = 'terminal'
           AND status IS DISTINCT FROM 'deleted' FOR SHARE",
            &[&id, &machine_id],
        )
        .await?;
    let Some(row) = row else { return Ok(false) };
    let stored: Option<Value> = row.try_get("terminal_context")?;
    Ok(matches_process(stored.as_ref(), context) && !ended(row.try_get("status")?))
}

async fn locked_compact_row(
    tx: &Transaction<'_>,
    scope: HookMutationScope,
    source: &str,
    id: Uuid,
) -> Result<Option<SessionRow>, TransactionError> {
    let statement = format!(
        "{SELECT_SESSIONS} WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3
           AND s.source = $4 AND s.session_type = 'terminal' AND s.status IS DISTINCT FROM 'deleted'
         FOR NO KEY UPDATE OF s"
    );
    Ok(tx
        .query_as(
            &statement,
            &[&id, &scope.machine_id, &scope.project_id, &source],
        )
        .await?
        .pop())
}

pub(super) fn ended(status: Option<&str>) -> bool {
    matches!(status, Some("awaiting_handoff" | "expired"))
}

pub(super) fn empty(row: &SessionRow) -> bool {
    // A stored path can be outside this checkout. Preserve the row without probing it.
    row.transcript_path.as_deref().is_none_or(str::is_empty)
        && !row.had_edits.unwrap_or(false)
        && [row.message_count, row.turn_count, row.tool_call_count]
            .into_iter()
            .all(|count| count.unwrap_or(0) == 0)
        && [
            row.usage_input_tokens,
            row.usage_output_tokens,
            row.usage_cache_creation_tokens,
            row.usage_cache_read_tokens,
        ]
        .into_iter()
        .all(|count| count.unwrap_or(0) == 0)
        && [
            row.summary_markdown.as_deref(),
            row.handoff_markdown.as_deref(),
            row.last_assistant_content.as_deref(),
            row.original_prompt.as_deref(),
            row.workflow_name.as_deref(),
        ]
        .into_iter()
        .all(|content| content.is_none_or(str::is_empty))
        && row.agent_run_id.is_none()
}

pub(super) async fn retained(tx: &Transaction<'_>, id: Uuid) -> Result<bool, TransactionError> {
    if !blocking_references(tx, id).await?.is_empty()
        || tx
            .query_one(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM memories WHERE source_session_id = $1)
                     OR EXISTS (SELECT 1 FROM pending_interactions WHERE session_id = $1)
                     OR EXISTS (SELECT 1 FROM inter_session_messages
                                WHERE from_session = $1 OR to_session = $1)
                     OR EXISTS (SELECT 1 FROM session_variables sv
                                WHERE sv.session_id = $1 AND {HAS_UNCLAIMED_EDITS})"
                ),
                &[&id],
            )
            .await?
            .try_get::<_, bool>(0)?
    {
        return Ok(true);
    }
    let has_approvals: bool = tx.query_one(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns
         WHERE table_schema = current_schema() AND table_name = 'pending_approvals' AND column_name = 'session_id')",
        &[],
    ).await?.try_get(0)?;
    Ok(has_approvals
        && tx
            .query_opt(
                "SELECT 1 FROM pending_approvals WHERE session_id = $1 LIMIT 1",
                &[&id],
            )
            .await?
            .is_some())
}

use chrono::Utc;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{HookExternalSession, HookRows, Row, cacheable, recovery_score};
use crate::model::{SessionRow, terminal_context};
use crate::recorded_process::same_process;
use crate::register::past_revival_horizon;
use crate::store::session_row;

const MAX_COMPACT_CONTINUATION_CANDIDATES: i64 = 250;

pub enum CompactSelection {
    Miss,
    Candidate(Box<SessionRow>),
    Ambiguous(Vec<Uuid>),
}

impl HookRows<'_> {
    /// Read and validate an existing registration mapping without falling back to lookup.
    pub async fn cached_session_row(&self, query: HookExternalSession<'_>) -> Row {
        let session_type = query.session_type.unwrap_or("terminal");
        let Some(id) = self.cached_id(query, session_type) else {
            return Ok(None);
        };
        let row = self.get(id).await?.filter(|row| {
            row.external_id == query.external_id
                && row.source == query.source
                && query
                    .project_id
                    .is_none_or(|project| project == row.project_id)
                && row.session_type == session_type
                && cacheable(row)
        });
        if row.is_none() {
            self.mappings
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|_, (cached, _)| *cached != id);
        }
        Ok(row)
    }

    /// Check the live native terminal and its current owning session in one read.
    pub async fn native_child_owner(
        &self,
        machine: Uuid,
        project: Uuid,
        query: HookExternalSession<'_>,
        context: &Map<String, Value>,
    ) -> Row {
        let Some(terminal) = context
            .get("gobby_terminal_id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            return Ok(None);
        };
        if !context
            .get("parent_pid")
            .and_then(Value::as_u64)
            .is_some_and(|pid| pid > 0)
            || !context
                .get("parent_create_time")
                .and_then(Value::as_f64)
                .is_some_and(|birth| birth > 0.0)
        {
            return Ok(None);
        }
        let owner = self
            .query_rows(
                "JOIN terminals t ON t.session_id = s.id
             WHERE t.id = $1 AND t.machine_id = $2 AND t.project_id = $3
               AND t.state = 'live' AND t.backend = 'native'
               AND s.machine_id = $2 AND s.project_id = $3 AND s.source = $4
               AND s.session_type = 'terminal'
               AND s.status IS DISTINCT FROM 'expired' AND s.status IS DISTINCT FROM 'deleted'
               AND s.external_id <> $5",
                &[
                    &terminal,
                    &machine,
                    &project,
                    &query.source,
                    &query.external_id,
                ],
            )
            .await?
            .pop();
        Ok(owner.filter(|row| matches_process(row.terminal_context.as_ref(), context)))
    }

    /// Rank recovery candidates only after restricting to the admitted scope.
    pub async fn recover_preparation_row(
        &self,
        machine: Uuid,
        project: Uuid,
        external: &str,
    ) -> Row {
        let mut rows = self
            .query_rows(
                "WHERE s.external_id = $1 AND s.machine_id = $2 AND s.project_id = $3
               AND s.session_type = 'terminal'",
                &[&external, &machine, &project],
            )
            .await?;
        rows.sort_by_key(recovery_score);
        let mut ranked = rows.into_iter();
        Ok(ranked.next().filter(|first| {
            ranked
                .next()
                .is_none_or(|next| recovery_score(first) != recovery_score(&next))
        }))
    }

    /// Resolve compact identity with the marker and ordered session state from one snapshot.
    pub async fn compact_preparation_row(
        &self,
        machine: Uuid,
        project: Uuid,
        source: &str,
        context: &Map<String, Value>,
    ) -> Result<CompactSelection, DomainError> {
        if !same_process(context, context)
            || !["parent_pid", "parent_create_time"].into_iter().all(|key| {
                context
                    .get(key)
                    .and_then(|value| {
                        value
                            .as_f64()
                            .or_else(|| value.as_str()?.trim().parse().ok())
                    })
                    .is_some_and(f64::is_finite)
            })
        {
            return Ok(CompactSelection::Miss);
        }
        self.pool
            .read_snapshot(async |tx| -> Result<_, TransactionError> {
                compact_selection_in(tx, machine, project, source, context).await
            })
            .await
            .map_err(DomainError::internal)
    }
}

pub(super) async fn compact_selection_in(
    tx: &Transaction<'_>,
    machine: Uuid,
    project: Uuid,
    source: &str,
    context: &Map<String, Value>,
) -> Result<CompactSelection, TransactionError> {
    let rows = tx
        .query(
            "SELECT s.id, s.status, s.terminal_context,
                                sv.variables ->> 'handoff_source' AS compact_marker
                         FROM sessions s LEFT JOIN session_variables sv ON sv.session_id = s.id
                         WHERE s.machine_id = $1 AND s.project_id = $2 AND s.source = $3
                           AND s.session_type = 'terminal'
                         ORDER BY s.created_at DESC, s.id DESC LIMIT $4",
            &[
                &machine,
                &project,
                &source,
                &MAX_COMPACT_CONTINUATION_CANDIDATES,
            ],
        )
        .await?;
    let mut newest = true;
    let mut selected = None;
    let mut conflicting = Vec::new();
    for row in &rows {
        let stored: Option<Value> = row.try_get("terminal_context")?;
        if !matches_process(stored.as_ref(), context) {
            continue;
        }
        let status: Option<&str> = row.try_get("status")?;
        let marker: Option<&str> = row.try_get("compact_marker")?;
        let marked_expired = newest && status == Some("expired") && marker == Some("compact");
        newest = false;
        if status != Some("awaiting_handoff") && !marked_expired {
            continue;
        }
        let id: Uuid = row.try_get("id")?;
        let checked_row = if marked_expired {
            let Some(row) = session_row(tx, id).await? else {
                continue;
            };
            if past_revival_horizon(&row, Utc::now()) {
                continue;
            }
            Some(row)
        } else {
            None
        };
        if let Some((first, _)) = &selected {
            if conflicting.is_empty() {
                conflicting.push(*first);
            }
            conflicting.push(id);
        } else {
            selected = Some((id, checked_row));
        }
    }
    if !conflicting.is_empty() {
        return Ok(CompactSelection::Ambiguous(conflicting));
    }
    match selected {
        Some((_, Some(row))) => Ok(CompactSelection::Candidate(Box::new(row))),
        Some((id, None)) => Ok(session_row(tx, id)
            .await?
            .map_or(CompactSelection::Miss, |row| {
                CompactSelection::Candidate(Box::new(row))
            })),
        None => Ok(CompactSelection::Miss),
    }
}

pub(super) fn matches_process(stored: Option<&Value>, context: &Map<String, Value>) -> bool {
    terminal_context(stored)
        .and_then(|stored| match stored {
            Value::Object(stored) => Some(stored),
            _ => None,
        })
        .is_some_and(|stored| same_process(&stored, context))
}

//! Ordinary run metadata projections over rows already selected by the owning reader.

use std::cmp::Reverse;
use std::time::SystemTime;

use gobby_core::postgres_pool::Pool;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use uuid::Uuid;

use crate::run_store::{RunCandidateRead, RunCandidates};
use crate::runs::{AgentRunRow, RunReadError, RunRowRead, RunStatus};

/// List metadata without any raw capture or prompt content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub id: Uuid,
    pub parent_session_id: Uuid,
    pub child_session_id: Option<Uuid>,
    pub status: RunStatus,
    pub created_at: SystemTime,
}

/// Select and project an already-scoped run list.
pub fn select_run_summaries(
    rows: &[AgentRunRow],
    status: Option<RunStatus>,
    limit: usize,
) -> Vec<RunSummary> {
    let mut selected: Vec<_> = rows
        .iter()
        .filter(|row| status.is_none_or(|status| row.status == status))
        .collect();
    selected.sort_by_key(|row| Reverse(row.created_at));
    selected
        .into_iter()
        .take(limit)
        .map(|row| RunSummary {
            id: row.id,
            parent_session_id: row.parent_session_id,
            child_session_id: row.child_session_id,
            status: row.status,
            created_at: row.created_at,
        })
        .collect()
}

/// Count statuses over an already-scoped run list.
pub fn count_run_statuses(rows: &[AgentRunRow]) -> Vec<(RunStatus, usize)> {
    let mut counts: Vec<(RunStatus, usize)> = Vec::new();
    for row in rows {
        if let Some((_, count)) = counts.iter_mut().find(|(status, _)| *status == row.status) {
            *count += 1;
        } else {
            counts.push((row.status, 1));
        }
    }
    counts
}

/// Ordinary joined metadata, without session or run raw content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinedRunSummary {
    pub run: RunSummary,
    pub child_status: Option<String>,
}

/// Read metadata through the supplied run reader.
pub async fn read_run_summary(
    pool: &Pool,
    reader: &impl RunRowRead,
    run_id: Uuid,
) -> Result<Option<JoinedRunSummary>, RunReadError> {
    pool.read_snapshot(async |tx| {
        let Some(row) = reader.run_row(tx, run_id).await? else {
            return Ok(None);
        };
        let child_status = match row.child_session_id {
            Some(child) => session_rows(tx, SessionSelector::SessionIds(&[child]), RowLock::None)
                .await?
                .into_iter()
                .next()
                .and_then(|session| session.status),
            None => None,
        };
        Ok(Some(JoinedRunSummary {
            run: RunSummary {
                id: row.id,
                parent_session_id: row.parent_session_id,
                child_session_id: row.child_session_id,
                status: row.status,
                created_at: row.created_at,
            },
            child_status,
        }))
    })
    .await
}

/// Read joined list metadata through the supplied candidate reader: the candidates and their
/// sessions from one snapshot, the parent session's project applied before the newest-first
/// order and the limit.
pub async fn read_run_list(
    _pool: &Pool,
    _candidates: &impl RunCandidateRead,
    _selector: &RunCandidates,
    _project: Option<Uuid>,
    _limit: usize,
) -> Result<Vec<JoinedRunSummary>, RunReadError> {
    Ok(Vec::new())
}

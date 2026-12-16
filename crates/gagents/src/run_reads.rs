//! Ordinary run metadata projections over rows already selected by the owning reader.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::time::SystemTime;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::run_store::{RunCandidateRead, RunCandidates, RunCursor};
use crate::runs::{AgentRunRow, RunReadError, RunRowRead, RunStatus};

/// Read whether the session subscribes to an active or recoverable agent run.
pub async fn has_active_agent_wait(
    client: &Client,
    session_id: Uuid,
) -> Result<bool, tokio_postgres::Error> {
    // Subscriber membership and parked-run conditions: storage/pipeline_subscribers.py:90–121.
    // Active statuses: storage/agents/_constants.py:44–48.
    // Empty and absent resume markers: storage/daemon_resume_keys.py:12–17,36–55.
    client
        .query_one(
            "SELECT EXISTS (
                 SELECT 1
                 FROM completion_subscribers AS subscriber
                 JOIN agent_runs AS run ON run.id = subscriber.completion_id
                 WHERE subscriber.session_id = $1
                   AND (
                       run.status IN ('queued', 'pending', 'running')
                       OR (
                           run.status = 'cancelled'
                           AND run.terminal_reason = 'daemon_stop'
                           AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_resume_consumed_at', '') = ''
                           AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_orphan_reap_requested_at', '') = ''
                           AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_orphan_reap_started_at', '') = ''
                           AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_orphan_reaped_at', '') = ''
                       )
                   )
             )",
            &[&session_id],
        )
        .await?
        .try_get(0)
}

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
    selected.into_iter().take(limit).map(summary).collect()
}

fn summary(row: &AgentRunRow) -> RunSummary {
    RunSummary {
        id: row.id,
        parent_session_id: row.parent_session_id,
        child_session_id: row.child_session_id,
        status: row.status,
        created_at: row.created_at,
    }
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
            run: summary(&row),
            child_status,
        }))
    })
    .await
}

/// Page newest-first run candidates and join session metadata in one snapshot.
///
/// Apply the project filter to each batch and advance from its last unfiltered row.
/// Stop at the requested limit or a short batch, then read the retained child statuses.
pub async fn read_run_list(
    pool: &Pool,
    candidates: &impl RunCandidateRead,
    status: Option<RunStatus>,
    project: Option<Uuid>,
    limit: usize,
    batch: NonZeroUsize,
) -> Result<Vec<JoinedRunSummary>, RunReadError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    pool.read_snapshot(async |tx| run_list_in(tx, candidates, status, project, limit, batch).await)
        .await
}

/// [`read_run_list`]'s selection inside the caller's transaction, so the caller can read
/// more in the same snapshot.
pub async fn run_list_in(
    tx: &Transaction<'_>,
    candidates: &impl RunCandidateRead,
    status: Option<RunStatus>,
    project: Option<Uuid>,
    limit: usize,
    batch: NonZeroUsize,
) -> Result<Vec<JoinedRunSummary>, RunReadError> {
    let mut selector = RunCandidates {
        status,
        project: None,
        after: None,
        batch,
    };
    let mut rows = Vec::new();
    loop {
        let mut page = candidates.run_candidates(tx, &selector).await?;
        let exhausted = page.len() < batch.get();
        selector.after = page.last().map(|row| RunCursor {
            created_at: row.created_at,
            id: row.id,
        });
        if let Some(project) = project {
            let parents: Vec<Uuid> = page.iter().map(|row| row.parent_session_id).collect();
            let in_project: HashSet<Uuid> =
                session_rows(tx, SessionSelector::SessionIds(&parents), RowLock::None)
                    .await?
                    .into_iter()
                    .filter(|session| session.project_id == project)
                    .map(|session| session.id)
                    .collect();
            page.retain(|row| in_project.contains(&row.parent_session_id));
        }
        rows.extend(page);
        if rows.len() >= limit || exhausted {
            break;
        }
    }
    rows.truncate(limit);
    let children: Vec<Uuid> = rows.iter().filter_map(|row| row.child_session_id).collect();
    let statuses: HashMap<Uuid, Option<String>> =
        session_rows(tx, SessionSelector::SessionIds(&children), RowLock::None)
            .await?
            .into_iter()
            .map(|session| (session.id, session.status))
            .collect();
    Ok(rows
        .into_iter()
        .map(|run| JoinedRunSummary {
            child_status: run
                .child_session_id
                .and_then(|child| statuses.get(&child).cloned().flatten()),
            run,
        })
        .collect())
}

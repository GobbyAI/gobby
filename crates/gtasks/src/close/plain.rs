//! Operator HTTP close, behind `POST /api/tasks/{id}/close`
//! (`src/gobby/storage/tasks/_transitions_facade.py:187-285`). An already linked candidate
//! uses the explicit close envelope's Git evidence. A new link is proposed in the close.

use std::path::Path;

use gobby_core::daemon_git::DaemonGit;
use gobby_core::postgres_pool::Pool;
use serde_json::Value;

use super::envelope::{CloseCaller, CloseEnvelope, hydrate};
use super::envelope_git::{Git, extend_linked};
use super::{CloseRefusal, CloseRequest, Closed, Terms, commit_close_on, row_error};
use crate::closure::ClosureEvaluator;

/// The commit a close links, already resolved in the project's checkout.
pub(crate) struct ClosingCommit<'a> {
    /// The SHA as the caller gave it, which `closed_commit_sha` keeps.
    pub given: &'a str,
    /// Git's canonical short SHA, which the task's links keep.
    pub short: &'a str,
    pub root: &'a Path,
    pub machine_id: &'a str,
}

/// Close `request`'s task and link `commit` in the same transaction. A closed task is left
/// as it is and answers `None`; a close answers with its time.
pub(crate) async fn close_plain(
    pool: &Pool,
    mut request: CloseRequest,
    commit: Option<ClosingCommit<'_>>,
    evaluator: &dyn ClosureEvaluator,
) -> Result<Option<(Closed, String)>, CloseRefusal> {
    let mut before = None;
    let mut prelinked = None;
    if let Some(commit) = &commit {
        let Some(linked) = open_links(pool, &request.task_id).await? else {
            return Ok(None);
        };
        let backend = DaemonGit::new();
        let repo = Git {
            backend: &backend,
            root: commit.root,
        };
        let mut proposed = linked.clone();
        extend_linked(&repo, &mut proposed, commit.short).await?;
        if proposed.len() == linked.len() {
            let envelope = CloseEnvelope {
                task_id: &request.task_id,
                session_id: request.session_id.as_deref(),
                machine_id: commit.machine_id,
                reason: &request.reason,
                commit_sha: Some(commit.given),
                project_path: None,
                superseded_by: None,
                expected_closure_revision: None,
            };
            let observed = hydrate(pool, &envelope, CloseCaller::OperatorHttp, None).await?;
            request.facts.clone_from(&observed.request.facts);
            prelinked = Some((envelope, observed));
        }
        request.prospective_commits = Some(proposed);
        before = Some(linked);
    }
    let terms = Terms {
        evidence: prelinked
            .as_ref()
            .and_then(|(_, observed)| observed.evidence.as_ref()),
        commit: commit.as_ref().map(|commit| commit.given),
        check_protections: false,
    };
    // Python holds the row lock from its read of the links to the close. Here a link written
    // before the first capture shows in this recheck, and a later one in the recapture, which
    // compares `updated_at`.
    commit_close_on(pool, &request, evaluator, terms, async || {
        if before.is_some() && open_links(pool, &request.task_id).await? != before {
            return Err(CloseRefusal::Stale(request.task_id.clone()));
        }
        if let Some((envelope, observed)) = &prelinked {
            observed
                .recheck(pool, envelope, CloseCaller::OperatorHttp)
                .await?;
        }
        Ok(())
    })
    .await
}

/// The links of an open task; `None` when it is closed.
async fn open_links(pool: &Pool, task_id: &str) -> Result<Option<Vec<String>>, CloseRefusal> {
    pool.transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "SELECT closed_at IS NULL, commits FROM tasks WHERE id = $1::text::uuid",
                &[&task_id],
            )
            .await?
            .ok_or_else(|| CloseRefusal::NotFound(task_id.to_owned()))?;
        if !row.try_get::<_, bool>(0).map_err(row_error)? {
            return Ok(None);
        }
        row.try_get::<_, Option<Value>>(1)
            .map_err(row_error)?
            .filter(|links| !links.is_null())
            .map_or_else(|| Ok(Vec::new()), serde_json::from_value)
            .map(Some)
            .map_err(|_| CloseRefusal::SnapshotUnavailable("invalid linked commit list"))
    })
    .await
}

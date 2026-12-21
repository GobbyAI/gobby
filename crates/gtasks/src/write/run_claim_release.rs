//! The claims of an agent run's sessions (#26002). They are released only once the agent is
//! proven gone, so the stale-claim sweep leaves them alone. This module holds the one definition
//! of "a session of a run" that the sweep's guard and run recovery share, and the locked release
//! run recovery performs.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Transaction;
use gobby_core::session_variables::SessionVariableTransfer;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::claims::release_projection;
use super::dispatch_mutex::clear_dispatch_mutex_by_run_in;
use super::sweep::{LIVE_STATUSES, RELEASE, ResumeBinds, owner_may_resume, python_now};
use super::{WriteError, column};

/// The runs a session belongs to: every run that names it as its child session, and the run its
/// own `sessions.agent_run_id` names, whatever their status. `session` is an SQL expression for
/// the session id. Yields `id`, `status` and `created_at` of `agent_runs`.
pub fn runs_of_session(session: &str) -> String {
    format!(
        "SELECT r.id, r.status, r.created_at FROM agent_runs r
         WHERE r.child_session_id = {session}
            OR r.id = (SELECT s.agent_run_id FROM sessions s WHERE s.id = {session})"
    )
}

/// How a run's session holds the task recovery is about to clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimKind {
    /// The session owns the task. `owner_may_resume` applies the sweep's exceptions, which a
    /// successful run's claim gets: a live session, the `live-session` label, a fresh
    /// compaction handoff, a contested end's revival window and an operator hold keep it.
    Owned { owner_may_resume: bool },
    /// A cancelled run's session still names the task in its claim variables, and another
    /// session or none owns it. Only those variables are cleared.
    Leftover,
}

/// One claim recovery releases once the run's agent is proven gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunClaim {
    /// The run whose dispatch leases go with the claim.
    pub run_id: Uuid,
    pub task_id: Uuid,
    pub session_id: Uuid,
    /// The session that claimed the task for the run, `agent_runs.claimed_session_id`.
    pub claimer: Option<Uuid>,
    pub kind: ClaimKind,
}

impl RunClaim {
    fn sessions(&self) -> impl Iterator<Item = Uuid> + '_ {
        std::iter::once(self.session_id).chain(self.claimer.filter(|c| *c != self.session_id))
    }
}

/// The task row lock and the owner and state it was read with.
const LOCK_TASK: &str = "SELECT claimed_by_session_id,
        closed_at IS NULL AND escalated_at IS NULL AND NOT COALESCE(is_escalated, FALSE)
     FROM tasks WHERE id = $1 FOR UPDATE";

/// The release of a claim no exception keeps.
const PLAIN_RELEASE: &str = "UPDATE tasks SET claimed_by_session_id = NULL, updated_at = $1
     WHERE id = $2 AND claimed_by_session_id = $3
       AND closed_at IS NULL AND escalated_at IS NULL
       AND COALESCE(is_escalated, FALSE) IS FALSE";

/// The successful runs among `$1` whose session's claim the sweep's exceptions keep.
const KEPT: &str = concat!(
    "SELECT DISTINCT r.id FROM agent_runs r
     JOIN sessions owner ON owner.id = r.child_session_id OR owner.agent_run_id = r.id
     JOIN tasks ON tasks.claimed_by_session_id = owner.id
     WHERE r.id = ANY($1)
       AND tasks.closed_at IS NULL AND tasks.escalated_at IS NULL
       AND COALESCE(tasks.is_escalated, FALSE) IS FALSE
       AND (COALESCE((tasks.labels @> '[\"live-session\"]'::jsonb), FALSE)
            OR owner.status = ANY($2)
            OR NOT (TRUE",
    owner_may_resume!("$3", "$4", "$5", "$6", "$7", "$8"),
    "))"
);

/// Lock `claim`'s task row, the session-variable transfer of its sessions and the session row,
/// and recheck the claim under them. `None` means locked and still as read; otherwise the reason
/// the claim is dropped.
pub async fn lock_run_claim_in(
    tx: &Transaction<'_>,
    claim: &RunClaim,
) -> Result<Option<&'static str>, WriteError> {
    let Some(row) = tx.query_opt(LOCK_TASK, &[&claim.task_id]).await? else {
        return Ok(Some("task_missing"));
    };
    let owner: Option<Uuid> = column(&row, 0)?;
    match claim.kind {
        ClaimKind::Owned { .. } => {
            if owner != Some(claim.session_id) {
                return Ok(Some("claim_moved"));
            }
            if !column::<bool>(&row, 1)? {
                return Ok(Some("task_settled"));
            }
        }
        ClaimKind::Leftover if owner == Some(claim.session_id) => {
            return Ok(Some("claim_returned"));
        }
        ClaimKind::Leftover => {}
    }
    tx.acquire_lock(&SessionVariableTransfer::new(claim.sessions()))
        .await?;
    if tx
        .query_opt(
            "SELECT 1 FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
            &[&claim.session_id],
        )
        .await?
        .is_none()
    {
        return Ok(Some("session_missing"));
    }
    if claim.kind == ClaimKind::Leftover
        && tx
            .query_opt(
                "SELECT 1 FROM session_variables WHERE session_id = $1
                   AND jsonb_typeof(variables -> 'claimed_tasks') = 'object'
                   AND variables -> 'claimed_tasks' ? $2",
                &[&claim.session_id, &claim.task_id.to_string()],
            )
            .await?
            .is_none()
    {
        return Ok(Some("projection_cleared"));
    }
    Ok(None)
}

/// Release `claim` under the locks [`lock_run_claim_in`] took. An owned claim is cleared with
/// the run's dispatch leases and the claim variables of its session and claimer; a leftover
/// clears only the variables of those that do not own the task. Answers whether anything was
/// released.
pub async fn release_run_claim_in(
    tx: &Transaction<'_>,
    claim: &RunClaim,
    now: DateTime<Utc>,
) -> Result<bool, WriteError> {
    let now = python_now(now);
    let task = claim.task_id.to_string();
    match claim.kind {
        ClaimKind::Owned { owner_may_resume } => {
            let changed = if owner_may_resume {
                let binds = ResumeBinds::new(now);
                let mut params: Vec<&(dyn ToSql + Sync)> =
                    vec![&now, &claim.task_id, &claim.session_id, &LIVE_STATUSES];
                params.extend(binds.params());
                tx.execute(RELEASE, &params).await?
            } else {
                tx.execute(PLAIN_RELEASE, &[&now, &claim.task_id, &claim.session_id])
                    .await?
            };
            if changed != 1 {
                return Ok(false);
            }
            clear_dispatch_mutex_by_run_in(tx, claim.run_id).await?;
            for session in claim.sessions() {
                release_projection(tx, session, &[task.as_str()]).await?;
            }
            Ok(true)
        }
        ClaimKind::Leftover => {
            let owner: Option<Uuid> = column(
                &tx.query_one(
                    "SELECT claimed_by_session_id FROM tasks WHERE id = $1",
                    &[&claim.task_id],
                )
                .await?,
                0,
            )?;
            let mut released = false;
            for session in claim.sessions().filter(|s| Some(*s) != owner) {
                release_projection(tx, session, &[task.as_str()]).await?;
                released = true;
            }
            Ok(released)
        }
    }
}

/// The successful runs among `runs` whose session's claim the sweep's exceptions keep as of
/// `now`, so recovery neither stops their terminal nor releases their claim.
pub async fn runs_with_kept_claims(
    tx: &Transaction<'_>,
    runs: &[Uuid],
    now: DateTime<Utc>,
) -> Result<HashSet<Uuid>, WriteError> {
    let binds = ResumeBinds::new(python_now(now));
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&runs, &LIVE_STATUSES];
    params.extend(binds.params());
    tx.query(KEPT, &params)
        .await?
        .iter()
        .map(|row| column(row, 0))
        .collect()
}

//! The host questions close and recover share, under one budget per pass.

use std::time::{Duration, Instant};

use chrono::Utc;
use gobby_tasks::write::WriteError;
use gobby_tasks::write::run_claim_release::runs_with_kept_claims;
use uuid::Uuid;

use super::{Pass, PassOutcome, settled_row};
use crate::capture::{HOST_DEADLINE, Held, StopOutcome, TerminalIncarnation};

/// The other runs of the run's sessions: a run that is not ended, or is parked, still holds
/// them.
const OTHER_RUNS: &str = "SELECT o.status, o.terminal_reason, o.resume_metadata_json
     FROM agent_runs o
     WHERE o.id <> $1
       AND EXISTS (
           SELECT 1 FROM sessions s
           WHERE (s.id = (SELECT r.child_session_id FROM agent_runs r WHERE r.id = $1)
                  OR s.agent_run_id = $1)
             AND (o.child_session_id = s.id OR o.id = s.agent_run_id))";

/// What the host's answers came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer {
    /// The budget ran out before the question.
    Unasked,
    /// The host no longer holds the attempt, or a stop of it was confirmed.
    Absent,
    /// The host holds it, did not answer in time, failed, holds another attempt, or the stop
    /// did not confirm.
    Held,
}

pub(super) struct Host<'p, 'a> {
    pub(super) pass: &'p Pass<'a>,
    pub(super) deadline: Instant,
}

impl Host<'_, '_> {
    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Ask the host whether it still holds `terminal`'s attempt, and stop it when it does,
    /// unless [`Self::kept`] keeps the run.
    pub(super) async fn settle(
        &self,
        run_id: Uuid,
        success: bool,
        terminal: &TerminalIncarnation,
        outcome: &mut PassOutcome,
    ) -> Answer {
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Answer::Unasked;
        }
        let port = self.pass.ports.terminal(run_id, terminal.terminal_id);
        match tokio::time::timeout(remaining, port.present(Some(terminal))).await {
            Ok(Ok(Held::Attempt(false))) => return Answer::Absent,
            Ok(Ok(Held::Attempt(true))) => {}
            _ => return Answer::Held,
        }
        match self.kept(run_id, success).await {
            Ok(false) => {}
            Ok(true) => return Answer::Held,
            Err(error) => {
                outcome.fail(error);
                return Answer::Held;
            }
        }
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Answer::Held;
        }
        if !matches!(
            tokio::time::timeout(remaining, port.quiesce(Some(terminal))).await,
            Ok(Ok(()))
        ) {
            return Answer::Held;
        }
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Answer::Held;
        }
        match tokio::time::timeout(
            remaining,
            port.stop(Some(terminal), remaining.min(HOST_DEADLINE)),
        )
        .await
        {
            Ok(Ok(Held::Attempt(StopOutcome::Confirmed))) => Answer::Absent,
            _ => Answer::Held,
        }
    }

    /// Whether the run's live terminal must keep running: another run that is not ended, or is
    /// parked, holds one of its sessions, or the run succeeded and the sweep's exceptions keep
    /// its session's claim.
    async fn kept(&self, run_id: Uuid, success: bool) -> Result<bool, WriteError> {
        self.pass
            .pool
            .transaction(None, async |tx| {
                for row in tx.query(OTHER_RUNS, &[&run_id]).await? {
                    if !settled_row(&row, 0)? {
                        return Ok(true);
                    }
                }
                if !success {
                    return Ok(false);
                }
                Ok(runs_with_kept_claims(tx, &[run_id], Utc::now())
                    .await?
                    .contains(&run_id))
            })
            .await
    }
}

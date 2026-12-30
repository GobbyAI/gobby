//! The reap of runs a daemon stop parked, as `reap_daemon_stop_orphans` in
//! `src/gobby/agents/lifecycle_monitor.py`, and the kill that follows with it, as
//! `kill_agent`. Dormant: the periodic caller and the kill tool come with their activation.
//!
//! Its claim makes the run an ordinary finished one, so two other owners do the rest. Nothing
//! may bind the reap before both are active:
//! - The run recovery step (`gobby_agents::run_recovery`) closes the terminal the run left on
//!   this machine and releases its claimed task.
//! - The startup recovery of completion subscribers (`completion_delivery/native.rs`) tells the
//!   waiters whose hand-off was refused. Their notice then has the stored ending.

use gobby_agents::runs::completion::ComposedResult;
use gobby_agents::runs::relaunch::reap::{Orphan, claim, finish, orphans};

use super::*;

/// How long a parked run waits for its relaunch, and how many runs one reap takes, as Python's
/// listing has them by default.
const RECOVERY_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
const REAP_LIMIT: i64 = 100;
/// The start of the error a refused relaunch stores.
const DEFINITION_UNAVAILABLE: &str = "resume_agent_definition_unavailable:";

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "dormant until native kill activation")
)]
impl RunCleanup {
    /// Reaps the parked runs of `machine` that ended longer than `max_age` ago or whose reap
    /// was requested, at most `limit`, and answers how many it reaped. A run that fails is
    /// logged, keeps its claim and is repeated by the next pass.
    pub(crate) async fn reap_daemon_stop_orphans(
        &self,
        sessions: &StatusSink,
        machine: Uuid,
        max_age: Duration,
        limit: i64,
    ) -> Result<usize, RelaunchError> {
        let mut reaped = 0;
        for orphan in orphans(&self.pool, machine, max_age, limit).await? {
            match self.reap_orphan(sessions, &orphan).await {
                Ok(true) => reaped += 1,
                Ok(false) => {}
                Err(_) => tracing::warn!(run_id = %orphan.run, "a parked run could not be reaped"),
            }
        }
        Ok(reaped)
    }

    /// Reaps one run in Python's order. The claim comes first: it keeps a relaunch away and
    /// lets the hand-off and the task recovery take the run as a finished one. `false` when
    /// the run moved on.
    async fn reap_orphan(&self, sessions: &StatusSink, orphan: &Orphan) -> anyhow::Result<bool> {
        let &Orphan {
            run, child_session, ..
        } = orphan;
        if !claim(&self.pool, run, child_session).await? {
            return Ok(false);
        }
        // A refused hand-off keeps the subscriber rows; the next daemon start delivers them.
        let _ = self.delivery.deliver_completion(handoff(orphan)).await;
        self.clear_attention(run).await;
        if let Some((session_id, scope)) = self.ended_run(run).await?.and_then(|run| run.session) {
            let releases =
                OwnerSessionEndReleases::for_run(&self.pool, scope, run, session_id, &self.sandbox);
            release_in_order(&releases, &terminated_releases(run, session_id)).await;
        }
        finish(&self.pool, run, child_session, sessions).await?;
        Ok(true)
    }

    /// Kills a run and then reaps the parked runs whose window is over, this one included. The
    /// answer is the kill's: a failed reap is only logged.
    pub(crate) async fn kill(
        &self,
        execution: Execution<'_>,
        reach: Option<Reach<'_>>,
        processes: Processes<'_>,
        caller: Option<Uuid>,
        kill: &AdmittedKill,
        mode: KillMode,
    ) -> Stopped {
        let stopped = kill_run(execution, reach, processes, caller, kill, mode).await;
        if mode.stop && matches!(stopped, Ok(Ok(_))) {
            let (sessions, machine) = (execution.sessions, execution.machine_id);
            let reaped = self
                .reap_daemon_stop_orphans(sessions, machine, RECOVERY_WINDOW, REAP_LIMIT)
                .await;
            if reaped.is_err() {
                tracing::warn!(run_id = %kill.run.id, "the parked runs could not be reaped after a kill");
            }
        }
        stopped
    }
}

/// What the waiters of a reaped run get: that its window is over, or why its relaunch was
/// refused.
fn handoff(orphan: &Orphan) -> CompletionHandoff {
    let run_id = orphan.run;
    let refusal = orphan
        .error
        .as_ref()
        .filter(|error| error.starts_with(DEFINITION_UNAVAILABLE));
    let (reason, message) = match refusal {
        Some(error) => ("agent_definition_unavailable", error.clone()),
        None => (
            "daemon_stop",
            format!("Agent {run_id} recovery window expired"),
        ),
    };
    CompletionHandoff::Composed {
        run_id,
        result: Some(ComposedResult {
            status: "cancelled".into(),
            run_id,
            dirty_paths: None,
            terminal_reason: Some(reason.into()),
            incomplete_step: None,
            remediation: None,
            signoff_message: None,
            error: None,
        }),
        message,
    }
}

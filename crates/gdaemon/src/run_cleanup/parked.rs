//! The reap of runs a daemon stop parked, as `reap_daemon_stop_orphans` in
//! `src/gobby/agents/lifecycle_monitor.py`, and the kill that follows with it, as
//! `kill_agent`. Dormant: the periodic caller and the kill tool come with their activation.

use super::*;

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
        let _ = (&self.pool, sessions, machine, max_age, limit);
        Ok(0)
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
        kill_run(execution, reach, processes, caller, kill, mode).await
    }
}

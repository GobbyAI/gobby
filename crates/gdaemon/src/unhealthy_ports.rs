//! The daemon's ports for the native unhealthy-run sweep ([`gobby_agents::unhealthy`]).
//!
//! `terminal` is the run's terminal through the daemon's one shared [`RunTerminals`].
//! `dead_terminal` is Python's `_dead_terminal_reason` (`agent_health.py:250-310`): it reads
//! the run's own row, its bound child session and that session's turn lifecycle in one
//! transaction, as the remote reconcile reads them (`dead_terminal_run`), and decides with
//! [`select_dead_terminal_reason`]. A run whose provider exited cleanly after a completed last
//! turn is completed through the session-end completion with the ids, attempt and scope of
//! that same read (sec-23402-5140-item3-c, C2), and answers `Completing`. Every other reason
//! is the failure text Python stores.
//!
//! A completion that fails is logged by its run id only and answers `Completing`, so the run,
//! still active, has one more pass to settle, as Python's swallowed `complete_agent_run` has.
//! No log line carries a pid, an argument, the environment or a payload.

use std::sync::Arc;

use gobby_agents::capture::RunTerminal;
use gobby_agents::runs::RunReadError;
use gobby_agents::termination::EndedRunOutcome;
use gobby_agents::unhealthy::{DeadTerminal, UnhealthyPorts};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::hook_rows::HookMutationScope;
use uuid::Uuid;

use crate::hook_session_end::RowEndedRun;
use crate::nodes::remote_reconcile::select_dead_terminal_reason;
use crate::run_terminal::RunTerminals;

/// The session-end completion of a run whose provider exited after a completed last turn.
pub(crate) trait DeadRunCompletion: Send + Sync {
    /// Complete `run`, read with its child session's `scope` in the sweep's pass.
    fn complete(
        &self,
        run: RowEndedRun,
        scope: HookMutationScope,
        attested_turns: u32,
    ) -> BoxFut<'_, anyhow::Result<EndedRunOutcome>>;
}

/// The ports the daemon gives the sweep.
pub(crate) struct DaemonUnhealthyPorts {
    pool: Arc<Pool>,
    /// This machine: a run of any other machine attests the turns its child began.
    hub: Uuid,
    terminals: Arc<RunTerminals>,
    completion: Arc<dyn DeadRunCompletion>,
    /// Whether a stored provider source ends turns through Stop and has no SessionEnd hook;
    /// `provider_exits_without_session_end` in production.
    exits_without_session_end: fn(&str) -> bool,
}

impl DaemonUnhealthyPorts {
    pub(crate) fn new(
        pool: Arc<Pool>,
        hub: Uuid,
        terminals: Arc<RunTerminals>,
        completion: Arc<dyn DeadRunCompletion>,
        exits_without_session_end: fn(&str) -> bool,
    ) -> Self {
        Self {
            pool,
            hub,
            terminals,
            completion,
            exits_without_session_end,
        }
    }
}

impl UnhealthyPorts for DaemonUnhealthyPorts {
    fn terminal(&self, run_id: Uuid, terminal_id: Uuid) -> Box<dyn RunTerminal + '_> {
        let _ = (run_id, terminal_id, &self.terminals);
        unimplemented!("GREEN 5140")
    }

    fn dead_terminal(
        &self,
        run_id: Uuid,
        unsettled: bool,
    ) -> BoxFut<'_, Result<DeadTerminal, RunReadError>> {
        Box::pin(async move {
            let _ = (
                run_id,
                unsettled,
                &self.pool,
                self.hub,
                &self.completion,
                self.exits_without_session_end,
                select_dead_terminal_reason,
            );
            unimplemented!("GREEN 5140")
        })
    }
}

#[cfg(test)]
mod tests;

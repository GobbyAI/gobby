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

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use gobby_agents::capture::RunTerminal;
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::termination::{EndedRunOutcome, RunAttempt};
use gobby_agents::unhealthy::{DeadTerminal, UnhealthyPorts};
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::process_identity::group::System;
use gobby_core::route_family::BoxFut;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::processor::Processor;
use gobby_sessions::status_sink_from;
use uuid::Uuid;

use crate::front_door::hook_execution::lanes::{LaneHandles, complete_dead_run};
use crate::hook_handlers::composer::end_ports::EndDecisionError;
use crate::hook_session_end::{OwnerSessionEndReleases, RowEndedRun, SessionEndScope};
use crate::lifecycle::ownership::ProcessorOwner;
use crate::nodes::agents::sandbox::reaper::SandboxReaper;
use crate::nodes::remote_reconcile::{
    DeadTerminalReason, provider_exits_without_session_end, select_dead_terminal_reason,
};
use crate::nodes::remote_reconcile_effects::{DeadReasonInputs, dead_terminal_run};
use crate::periodic::unhealthy_agents::SweepHost;
use crate::run_terminal::{GtermRunHost, RunTerminals};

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
    processor: Option<Arc<Processor>>,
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
        processor: Option<Arc<Processor>>,
    ) -> Self {
        Self {
            pool,
            hub,
            terminals,
            completion,
            processor,
            exits_without_session_end,
        }
    }
}

/// What one read of the run's row decides on.
struct DeadRead {
    reason: DeadTerminalReason,
    /// The run as a completion settles it, with its child session's scope; `None` when the
    /// run names no child or the child's row is gone.
    completion: Option<(RowEndedRun, HookMutationScope)>,
}

impl DaemonUnhealthyPorts {
    async fn read(
        &self,
        tx: &Transaction<'_>,
        run_id: Uuid,
        unsettled: bool,
    ) -> Result<DeadRead, RunReadError> {
        let inputs = DeadReasonInputs {
            hub_machine_id: self.hub,
            completion_unsettled: unsettled,
            exits_without_session_end: self.exits_without_session_end,
        };
        let reason = select_dead_terminal_reason(&dead_terminal_run(tx, run_id, &inputs).await?);
        // The ids, attempt and child scope of the same row, in the same transaction.
        let row = tx
            .query_opt(
                "SELECT ar.child_session_id, ar.terminal_id, ar.started_at,
                        child.machine_id, child.project_id
                 FROM agent_runs ar
                 JOIN sessions child ON child.id = ar.child_session_id
                 WHERE ar.id = $1",
                &[&run_id],
            )
            .await?;
        let completion = row.map(|row| {
            let run = RowEndedRun {
                run_id,
                session_id: row.get(0),
                attempt: RunAttempt {
                    terminal_id: row.get(1),
                    started_at: row.get::<_, Option<SystemTime>>(2),
                },
            };
            let scope = HookMutationScope {
                machine_id: row.get(3),
                project_id: row.get(4),
            };
            (run, scope)
        });
        Ok(DeadRead { reason, completion })
    }
}

impl UnhealthyPorts for DaemonUnhealthyPorts {
    fn prepare_session_retirement(
        &self,
        session_id: Uuid,
    ) -> Option<Box<dyn FnOnce() + Send + '_>> {
        let processor = self.processor.as_ref()?;
        let registration = processor.registration_snapshot(session_id)?;
        Some(Box::new(move || {
            processor.unregister_if_current(&registration);
        }))
    }

    fn terminal(&self, run_id: Uuid, terminal_id: Uuid) -> Box<dyn RunTerminal + '_> {
        Box::new(self.terminals.terminal(run_id, terminal_id))
    }

    fn dead_terminal(
        &self,
        run_id: Uuid,
        unsettled: bool,
    ) -> BoxFut<'_, Result<DeadTerminal, RunReadError>> {
        Box::pin(async move {
            let read = self
                .pool
                .transaction(None, async |tx| self.read(tx, run_id, unsettled).await)
                .await?;
            if let Some(reason) = read.reason.dead_reason() {
                return Ok(DeadTerminal::Ended(reason));
            }
            let DeadTerminalReason::CompleteRun { attested_turns } = read.reason else {
                // A termination owner has recorded its action: it settles the run.
                return Ok(DeadTerminal::Completing);
            };
            // The reason completes only a run with a bound child, which this read names.
            let Some((run, scope)) = read.completion else {
                return Ok(DeadTerminal::Ended(
                    DeadTerminalReason::Died.dead_reason().unwrap_or_default(),
                ));
            };
            match self
                .completion
                .complete(run, scope, attested_turns.unwrap_or(0))
                .await
            {
                Err(error)
                    if matches!(
                        error.downcast_ref::<EndDecisionError>(),
                        Some(EndDecisionError::InvalidStepSnapshot)
                    ) =>
                {
                    return Ok(DeadTerminal::Ended(
                        DeadTerminalReason::Died.dead_reason().unwrap_or_default(),
                    ));
                }
                Err(_) => tracing::warn!(%run_id, "the dead run's completion failed"),
                Ok(_) => {}
            }
            Ok(DeadTerminal::Completing)
        })
    }
}

/// The production completion: the hook lanes' session-end decision and ending, with the
/// release owners of the run's own row and the daemon's sandbox reaper.
struct LaneCompletion {
    handles: LaneHandles,
    delivery: Arc<dyn CompletionDelivery>,
    sessions: StatusSink,
    sandbox: SandboxReaper,
    processor: Option<Arc<Processor>>,
}

impl DeadRunCompletion for LaneCompletion {
    fn complete(
        &self,
        run: RowEndedRun,
        scope: HookMutationScope,
        attested_turns: u32,
    ) -> BoxFut<'_, anyhow::Result<EndedRunOutcome>> {
        Box::pin(async move {
            let registration = self
                .processor
                .as_ref()
                .and_then(|processor| processor.registration_snapshot(run.session_id));
            let releases = OwnerSessionEndReleases::for_run(
                &self.handles.pool,
                SessionEndScope {
                    machine_id: scope.machine_id,
                    project_id: scope.project_id,
                },
                run.run_id,
                run.session_id,
                &self.sandbox,
            );
            let outcome = complete_dead_run(
                &self.handles,
                self.delivery.as_ref(),
                self.sessions.clone(),
                run,
                scope,
                attested_turns,
                &releases,
            )
            .await?;
            if matches!(&outcome, EndedRunOutcome::Terminated { .. })
                && let (Some(processor), Some(registration)) = (&self.processor, &registration)
            {
                processor.unregister_if_current(registration);
            }
            Ok(outcome)
        })
    }
}

/// Inserts the [`SweepHost`] over the installed [`LaneHandles`]: the run terminals over this
/// machine's gterm host and the lanes' session-end completion. Without the lane handles or
/// serve's completion delivery nothing is inserted, and the sweep's step refuses to build.
pub(crate) fn install(extensions: &mut Extensions) {
    let Some(handles) = extensions
        .get::<LaneHandles>()
        .map(|handles| LaneHandles::clone(&handles))
    else {
        tracing::warn!("the unhealthy-run sweep stays unbound: no lane handles");
        return;
    };
    let Some(delivery) = extensions.get::<Arc<dyn CompletionDelivery>>() else {
        tracing::warn!("the unhealthy-run sweep stays unbound: no completion delivery");
        return;
    };
    let pool = Arc::clone(&handles.pool);
    let terminals = extensions.get::<RunTerminals>().unwrap_or_else(|| {
        let host = GtermRunHost::new(Arc::clone(&pool), handles.home.clone(), handles.hub);
        let terminals = RunTerminals::new(Arc::clone(&pool), Arc::new(host), Arc::new(System));
        extensions.insert_shared(Arc::clone(&terminals));
        terminals
    });
    let sessions = status_sink_from(
        Arc::clone(&handles.publisher),
        Some(Arc::clone(&handles.status)),
        Some(Arc::clone(&handles.activity)),
    );
    let environment: BTreeMap<String, String> = std::env::vars().collect();
    let hub = handles.hub;
    let sandbox = SandboxReaper::new(handles.home.clone(), &environment);
    let processor = extensions
        .get::<ProcessorOwner>()
        .and_then(|owner| match owner.as_ref() {
            ProcessorOwner::Native(processor) => Some(Arc::clone(processor)),
            _ => None,
        });
    let completion = LaneCompletion {
        handles,
        delivery: Arc::clone(&*delivery),
        sessions: sessions.clone(),
        sandbox,
        processor: processor.clone(),
    };
    let ports = DaemonUnhealthyPorts::new(
        pool,
        hub,
        terminals,
        Arc::new(completion),
        provider_exits_without_session_end,
        processor,
    );
    extensions.insert(SweepHost {
        ports: Arc::new(ports),
        sessions,
    });
}

#[cfg(test)]
mod tests;

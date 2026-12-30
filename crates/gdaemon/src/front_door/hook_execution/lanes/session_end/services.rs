//! The session-end lane's end services. Every step reads and writes only inside the admitted
//! owner's session, machine and project, and a failure names the step without the store's text.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::ensure;
use gobby_agents::step_instances::delete_step_instances;
use gobby_agents::turn::current_turn;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableMutation, mutate_locked_in};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::{transcript_service::TranscriptHost, variables::StepInstanceMutation};
use gobby_tasks::commits::{AutoLinkRequest, auto_link_commits};
use gobby_terminals::repository::mark_exited_in;
use gobby_voice::attached::AttachedSpeech;
use tokio::sync::watch;
use uuid::Uuid;

use super::super::tool_attribution::settlement_cutoff;
use super::super::{LaneHandles, SummaryScheduler, compaction};
use super::decision::{FactSources, decide};
use crate::front_door::hook_execution::replay::{detached_replay, replay_deadline};
use crate::hook_handlers::compaction::CompactionTarget;
use crate::hook_handlers::composer::end_ports::{
    EndDecision, EndDecisionError, EndRun, EndServices,
};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::session_end::{SessionEndStep, SessionEndTerminal};
use crate::hook_session_end::durable;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::registry_hook::NativeToolsSlot;

#[cfg(test)]
#[path = "tests/step_lock_order.rs"]
mod step_lock_order;

const EPIC_DIR: &str = "_agent_workspace_epic_dir";

pub(super) struct LaneEnd {
    pool: Arc<Pool>,
    hub: Uuid,
    home: PathBuf,
    config: watch::Receiver<ConfigEpoch>,
    transcripts: Arc<TranscriptHost>,
    worker_ops: Arc<WorkerOps>,
    tools: Arc<NativeToolsSlot>,
    summaries: Arc<dyn SummaryScheduler>,
    speech: Option<Arc<AttachedSpeech>>,
}

impl LaneEnd {
    pub(super) fn new(handles: &LaneHandles) -> Self {
        Self {
            summaries: compaction::summary_scheduler(),
            pool: Arc::clone(&handles.pool),
            hub: handles.hub,
            home: handles.home.clone(),
            config: handles.config.clone(),
            transcripts: Arc::clone(&handles.transcripts),
            worker_ops: Arc::clone(&handles.worker_ops),
            tools: Arc::clone(&handles.tools),
            speech: handles.attached_speech.clone(),
        }
    }

    /// Links off the answer, as Python's worker does. The task authority resolves `cwd` to a
    /// registered checkout of the session's project before it runs git.
    async fn enqueue_auto_link(
        &self,
        owner: WakeBinding<'_>,
        cwd: Option<&str>,
    ) -> anyhow::Result<()> {
        // Git runs on this machine's checkouts only; a node's own daemon links its sessions.
        if owner.scope.machine_id != self.hub {
            return Ok(());
        }
        let since: String = self
            .pool
            .get()
            .await?
            .query_one(
                "SELECT to_char(created_at AT TIME ZONE 'UTC',
                     'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"')
                 FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3",
                &[
                    &owner.session,
                    &owner.scope.machine_id,
                    &owner.scope.project_id,
                ],
            )
            .await?
            .try_get(0)?;
        let pool = Arc::clone(&self.pool);
        let (session, project, machine) = (
            owner.session,
            owner.scope.project_id,
            owner.scope.machine_id,
        );
        let cwd = cwd.map(str::to_owned);
        // The task keeps this end's fence, so one left from before an in-process restart
        // writes nothing under the next lease.
        tokio::spawn(FenceCapture::carry(async move {
            let (session_id, project_id) = (session.to_string(), project.to_string());
            let request = AutoLinkRequest {
                session_id: &session_id,
                project_id: &project_id,
                machine_id: &machine.to_string(),
                task_id: None,
                since: Some(&since),
                cwd: cwd.as_deref().map(Path::new),
            };
            if auto_link_commits(&pool, &request).await.is_err() {
                tracing::warn!(%session, "SessionEnd could not link the session's commits");
            }
        }));
        Ok(())
    }

    /// A live end schedules the summary off its answer; a detached replay generates it inside
    /// its own deadline, as the agent host does.
    async fn dispatch_summary(&self, owner: WakeBinding<'_>) -> anyhow::Result<()> {
        let target = CompactionTarget {
            id: owner.session,
            scope: owner.scope,
        };
        let dispatched = if detached_replay() {
            self.summaries.generate_owned(target).await
        } else {
            self.summaries.schedule(target)
        };
        dispatched.map_err(|_| anyhow::anyhow!("the summary was not dispatched"))
    }

    async fn unbind_epic_workspace(&self, owner: WakeBinding<'_>) -> anyhow::Result<()> {
        self.pool
            .fenced_transaction(None, async |txn| {
                // Status mutations lock session variables before taking the session row.
                if !durable::guard(txn, owner).await? {
                    txn.acquire_lock(&SessionVariableMutation {
                        session_id: owner.session,
                    })
                    .await?;
                    require_scope(txn, owner).await?;
                }
                mutate_locked_in(txn, owner.session, &[EPIC_DIR], false, |variables| {
                    ((), variables.remove(EPIC_DIR).is_some())
                })
                .await?;
                Ok(())
            })
            .await
    }

    async fn delete_step_instances(&self, owner: WakeBinding<'_>) -> anyhow::Result<()> {
        self.pool
            .fenced_transaction(None, async |txn| {
                txn.acquire_lock(&StepInstanceMutation::new(owner.session))
                    .await?;
                if !durable::guard(txn, owner).await? {
                    require_scope(txn, owner).await?;
                }
                delete_step_instances(txn, owner.session).await?;
                Ok(())
            })
            .await
    }

    async fn release_planning_locks(&self, owner: WakeBinding<'_>) -> anyhow::Result<()> {
        let label = format!("interactive:planning-in-progress:{}", owner.session);
        self.pool
            .fenced_transaction(None, async |txn| {
                if durable::END_DEBT.try_with(|_| ()).is_ok() {
                    let rows = txn
                        .query(
                            "SELECT id, claimed_by_session_id FROM tasks
                         WHERE project_id = $1 AND labels @> jsonb_build_array($2::text)
                         ORDER BY id FOR UPDATE",
                            &[&owner.scope.project_id, &label],
                        )
                        .await?;
                    durable::guard(txn, owner).await?;
                    for row in rows {
                        let id: Uuid = row.try_get(0)?;
                        let claim: Option<Uuid> = row.try_get(1)?;
                        txn.execute(
                            "UPDATE tasks SET labels = labels - $1::text, updated_at = now()
                             WHERE id = $2 AND project_id = $3
                               AND claimed_by_session_id IS NOT DISTINCT FROM $4
                               AND labels @> jsonb_build_array($1::text)",
                            &[&label, &id, &owner.scope.project_id, &claim],
                        )
                        .await?;
                    }
                    return Ok(());
                }
                require_scope(txn, owner).await?;
                txn.execute(
                    "UPDATE tasks SET labels = labels - $1::text, updated_at = now()
                     WHERE project_id = $2 AND labels @> jsonb_build_array($1::text)",
                    &[&label, &owner.scope.project_id],
                )
                .await?;
                Ok(())
            })
            .await
    }

    /// The pane outlives the CLI. A pane already bound to another session is left alone.
    async fn release_terminal(
        &self,
        owner: WakeBinding<'_>,
        terminal_id: Uuid,
    ) -> anyhow::Result<()> {
        self.pool
            .fenced_transaction(None, async |txn| {
                durable::guard_with_terminal(txn, owner, Some(terminal_id)).await?;
                txn.execute(
                    "UPDATE terminals SET session_id = NULL, updated_at = now()
                     WHERE id = $1 AND session_id = $2 AND machine_id = $3 AND project_id = $4
                       AND ownership = 'gobby' AND agent_run_id IS NULL",
                    &[
                        &terminal_id,
                        &owner.session,
                        &owner.scope.machine_id,
                        &owner.scope.project_id,
                    ],
                )
                .await?;
                Ok(())
            })
            .await
    }

    async fn mark_terminal_exited(
        &self,
        owner: WakeBinding<'_>,
        terminal_id: Uuid,
    ) -> anyhow::Result<()> {
        self.pool
            .fenced_transaction(None, async |txn| {
                durable::guard_with_terminal(txn, owner, Some(terminal_id)).await?;
                let held = txn
                    .query_opt(
                        "SELECT id FROM terminals WHERE id = $1 AND session_id = $2
                         AND machine_id = $3 AND project_id = $4 FOR UPDATE",
                        &[
                            &terminal_id,
                            &owner.session,
                            &owner.scope.machine_id,
                            &owner.scope.project_id,
                        ],
                    )
                    .await?;
                if held.is_some() {
                    mark_exited_in(txn, terminal_id).await?;
                }
                Ok(())
            })
            .await
    }

    async fn turns(&self, owner: WakeBinding<'_>) -> anyhow::Result<u32> {
        self.pool
            .transaction(None, async |txn| require_scope(txn, owner).await)
            .await?;
        let turn = current_turn(&self.pool, owner.session)
            .await
            .map_err(|_| anyhow::anyhow!("the turn generation is unreadable"))?;
        Ok(turn.map_or(Ok(0), |turn| u32::try_from(turn.generation))?)
    }

    async fn terminal(&self, owner: WakeBinding<'_>) -> anyhow::Result<Option<SessionEndTerminal>> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT id, ownership = 'gobby', agent_run_id IS NOT NULL FROM terminals
                 WHERE session_id = $1 AND machine_id = $2 AND project_id = $3
                   AND state IN ('pending', 'live')
                 ORDER BY updated_at DESC LIMIT 1",
                &[
                    &owner.session,
                    &owner.scope.machine_id,
                    &owner.scope.project_id,
                ],
            )
            .await?;
        row.map(|row| {
            Ok(SessionEndTerminal {
                id: row.try_get(0)?,
                owned_by_gobby: row.try_get(1)?,
                has_agent_run: row.try_get(2)?,
            })
        })
        .transpose()
    }
}

impl EndServices for LaneEnd {
    fn release_speech(&self, session: Uuid) {
        if let Some(speech) = &self.speech {
            speech.release(&session.to_string());
        }
    }

    fn apply<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        step: SessionEndStep<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let (name, applied) = match step {
                // The liveness monitor's in-memory mark has no native owner.
                SessionEndStep::MarkRecentlyHandled => return Ok(()),
                SessionEndStep::EnqueueAutoLink { cwd } => (
                    "enqueue the commit link",
                    self.enqueue_auto_link(owner, cwd).await,
                ),
                SessionEndStep::UnbindEpicWorkspace => (
                    "release the epic folder",
                    self.unbind_epic_workspace(owner).await,
                ),
                SessionEndStep::DeleteStepInstances => (
                    "delete the step instances",
                    self.delete_step_instances(owner).await,
                ),
                SessionEndStep::ReleasePlanningLocks => (
                    "release the planning labels",
                    self.release_planning_locks(owner).await,
                ),
                SessionEndStep::ReleaseTerminal { terminal_id } => (
                    "release the terminal",
                    self.release_terminal(owner, terminal_id).await,
                ),
                SessionEndStep::MarkTerminalExited { terminal_id } => (
                    "mark the terminal exited",
                    self.mark_terminal_exited(owner, terminal_id).await,
                ),
                SessionEndStep::DispatchSummary => {
                    ("dispatch the summary", self.dispatch_summary(owner).await)
                }
                SessionEndStep::CancelSpawnedClear
                | SessionEndStep::ResetOperatorIdentity
                | SessionEndStep::SettleGracefulOwner
                | SessionEndStep::CompleteAdmittedRun { .. }
                | SessionEndStep::UnregisterProcessor => {
                    return Err(failed("apply a composer step"));
                }
            };
            applied.map_err(|_| failed(name))
        })
    }

    fn attested_turns<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<u32, HandlerError>> {
        Box::pin(async move {
            self.turns(owner)
                .await
                .map_err(|_| failed("read the turn generation"))
        })
    }

    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError> {
        Ok(true)
    }

    fn live_terminal<'a>(
        &'a self,
        owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<SessionEndTerminal>, HandlerError>> {
        Box::pin(async move {
            self.terminal(owner)
                .await
                .map_err(|_| failed("read the live terminal"))
        })
    }

    /// The door admits the ended run from its event, where the event's run is checked against
    /// the session's current run; the lane holds no event and admits none.
    fn admit_run<'a>(
        &'a self,
        _owner: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<Option<EndRun<'a>>, HandlerError>> {
        Box::pin(async { Ok(None) })
    }

    fn decision<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        run_id: Uuid,
        attested_turns: Option<u32>,
    ) -> BoxFut<'a, Result<EndDecision, EndDecisionError>> {
        Box::pin(async move {
            let config = self.config.borrow().clone();
            let sources = FactSources {
                pool: &self.pool,
                home: &self.home,
                transcripts: &self.transcripts,
                config: &config,
                spawns: &*self.worker_ops,
                tool_classes: &self.tools.tool_class_policy(),
                cutoff: self.wait_cutoff(),
            };
            decide(sources, owner, run_id, attested_turns.unwrap_or(0))
                .await
                .map_err(|error| {
                    error
                        .downcast::<EndDecisionError>()
                        .unwrap_or(EndDecisionError::Unavailable)
                })
        })
    }

    fn wait_cutoff(&self) -> Option<Instant> {
        replay_deadline()
            .map(|deadline| settlement_cutoff(deadline, &self.config.borrow().active_values))
    }
}

/// Holds the admitted session's row through the write.
async fn require_scope(txn: &Transaction<'_>, owner: WakeBinding<'_>) -> anyhow::Result<()> {
    let held = txn
        .query_opt(
            "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3
             FOR SHARE",
            &[
                &owner.session,
                &owner.scope.machine_id,
                &owner.scope.project_id,
            ],
        )
        .await?;
    ensure!(held.is_some(), "the session is outside the admitted scope");
    Ok(())
}

fn failed(step: &str) -> HandlerError {
    HandlerError::SeamUnavailable {
        message: format!("the session-end lane could not {step}"),
    }
}

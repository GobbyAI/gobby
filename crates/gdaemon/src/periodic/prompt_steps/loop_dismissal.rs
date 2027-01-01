//! Loop-prompt answers and the bound run ending at the persisted dismissal threshold.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_agents::capture::{RunTermination, TerminalIncarnation};
use gobby_agents::monitor_checkout::monitor_checkout;
use gobby_agents::monitor_end::{MonitorBinding, end_monitor_run};
use gobby_agents::runs::TerminalAction;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_agents::termination::TerminationIntent;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::TransactionError;
use gobby_terminals::write::{Kind, Origin, Outcome, Step, WriteRequest};

use super::{ProbeError, PromptDetector, Prompts, Run, TARGET};
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::periodic::stuck_steps::MonitorCheckpoint;
use crate::periodic::unhealthy_agents::{SweepHost, SweepOwners, held_terminals, sweep_owners};

const MIN_INTERVAL: Duration = Duration::from_secs(60);
const DISMISSAL_LIMIT: i32 = 3;
const DOOM_LOOP: &str = "doom loop: dismissed loop prompt 3+ times";

pub(super) struct Effects {
    endings: Arc<SweepHost>,
    checkpoint: Option<Arc<MonitorCheckpoint>>,
    completion: Option<Arc<Arc<dyn CompletionDelivery>>>,
    owners: Option<SweepOwners<WorkerOps<WorkerLink>>>,
}

impl Effects {
    pub(super) fn new(family: &FamilyContext) -> Option<Self> {
        Some(Self {
            endings: family.extension::<SweepHost>()?,
            // The active mount requires the held checkout and protected Git metadata authority.
            checkpoint: family.extension::<MonitorCheckpoint>(),
            completion: family.extension::<Arc<dyn CompletionDelivery>>(),
            owners: sweep_owners(
                family
                    .extension::<WorkerOps<WorkerLink>>()
                    .as_deref()
                    .cloned(),
                family.extension::<SpawnOccupancy>(),
            ),
        })
    }
}

impl Prompts {
    pub(super) async fn answer_loop(
        &self,
        run: &Run,
        detector: &PromptDetector<'_>,
        now: Instant,
    ) -> Result<bool, ProbeError> {
        let Some(effects) = &self.loop_effects else {
            return Err(ProbeError::Row);
        };
        let Some(route) = self.host.route.resolve() else {
            return Ok(false);
        };
        let hold = route.leases.lock(run.terminal_id).await;
        let Some(binding) = self.loop_binding(run).await? else {
            return Ok(false);
        };
        let Some(screen) = self.read(run, "text", 15).await? else {
            return Ok(false);
        };
        if !detector.detect_loop_prompt(&screen)
            || self.recall(run, |memory| {
                memory.detected.was_loop_prompt_dismissed(&screen)
                    || memory
                        .last_loop_answer
                        .is_some_and(|last| now.duration_since(last) < MIN_INTERVAL)
            })
        {
            return Ok(false);
        }
        let outcome = route
            .coordinator
            .write_held(
                &hold,
                WriteRequest {
                    terminal_id: run.terminal_id,
                    action_key: format!("loop-dismiss:{}", run.id),
                    origin: Origin::Automatic,
                    step: Step {
                        kind: Kind::Text,
                        payload: "y".into(),
                        submit: true,
                    },
                    lease: None,
                    idempotency_key: None,
                    fence: None,
                },
            )
            .await
            .map_err(|_| ProbeError::Write)?;
        if outcome != Outcome::Delivered {
            return Ok(false);
        }
        {
            let mut memory = self.host.memory.lock();
            let memory = memory.entry(run.id).or_default();
            memory.last_key = Some(now);
            memory.last_loop_answer = Some(now);
            memory.detected.mark_loop_prompt_dismissed(&screen);
        }
        let count = self.count_loop_dismissal(run, &binding).await?;
        drop(hold);
        if let Some(count) = count {
            tracing::info!(target: TARGET, run_id = %run.id, count, "auto-dismissed a loop prompt");
            if count >= DISMISSAL_LIMIT {
                self.end_doom_loop(effects, run, &binding).await;
            }
        }
        Ok(count.is_some())
    }

    async fn loop_binding(&self, run: &Run) -> Result<Option<MonitorBinding>, ProbeError> {
        self.pool.transaction::<_, TransactionError, _>(None, async |tx| {
            let row = tx.query_opt(
                "SELECT run.started_at, run.child_session_id, pane.attempt_generation, pane.host_epoch
                 FROM agent_runs run JOIN terminals pane ON pane.id = run.terminal_id
                 WHERE run.id = $1 AND run.terminal_id = $2 AND run.machine_id = $3
                   AND run.status IN ('queued', 'pending', 'running')
                   AND run.pending_terminal_action IS NULL
                   AND (run.resume_metadata_json -> 'reconciliation_pending') IS DISTINCT FROM 'true'::jsonb
                   AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_resume_phase', '')
                       NOT IN ('prepared', 'launch_requested', 'runtime_persisted')
                   AND pane.machine_id = run.machine_id AND pane.agent_run_id = run.id
                   AND pane.state IN ('pending', 'live')",
                &[&run.id, &run.terminal_id, &self.machine_id],
            ).await?;
            row.map(|row| Ok(MonitorBinding {
                machine_id: self.machine_id,
                started_at: row.try_get(0)?,
                child_session_id: row.try_get(1)?,
                terminal: TerminalIncarnation {
                    terminal_id: run.terminal_id,
                    attempt_generation: row.try_get(2)?,
                    host_epoch: row.try_get(3)?,
                },
            })).transpose()
        }).await.map_err(|_| ProbeError::Row)
    }

    async fn count_loop_dismissal(
        &self,
        run: &Run,
        binding: &MonitorBinding,
    ) -> Result<Option<i32>, ProbeError> {
        self.pool.fenced_transaction::<_, TransactionError, _>(None, async |tx| {
            let row = tx.query_opt(
                "UPDATE agent_runs run SET resume_metadata_json = jsonb_set(
                    COALESCE(run.resume_metadata_json, '{}'::jsonb), '{loop_dismissal_count}',
                    to_jsonb(COALESCE((run.resume_metadata_json ->> 'loop_dismissal_count')::integer, 0) + 1))
                 FROM terminals pane
                 WHERE run.id = $1 AND run.machine_id = $2 AND run.terminal_id = pane.id
                   AND run.started_at IS NOT DISTINCT FROM $3
                   AND run.child_session_id IS NOT DISTINCT FROM $4
                   AND run.status IN ('queued', 'pending', 'running') AND run.pending_terminal_action IS NULL
                   AND pane.id = $5 AND pane.attempt_generation = $6
                   AND pane.machine_id = run.machine_id AND pane.agent_run_id = run.id
                 RETURNING (run.resume_metadata_json ->> 'loop_dismissal_count')::integer",
                &[&run.id, &binding.machine_id, &binding.started_at, &binding.child_session_id,
                    &binding.terminal.terminal_id, &binding.terminal.attempt_generation],
            ).await?;
            row.map(|row| row.try_get(0).map_err(TransactionError::from)).transpose()
        }).await.map_err(|_| ProbeError::Row)
    }

    async fn end_doom_loop(&self, effects: &Effects, run: &Run, binding: &MonitorBinding) {
        let checkpoint = async {
            let Some(checkout) = monitor_checkout(&self.pool, run.id, binding).await? else {
                return Ok::<_, anyhow::Error>(());
            };
            let effect = effects
                .checkpoint
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("checkout authority is unavailable"))?;
            let path = tokio::fs::canonicalize(checkout.path).await?;
            (effect.0)(
                &self.pool,
                &path,
                checkout.task_id,
                checkout.child_session_id,
                run.id,
            )
            .await
        }
        .await;
        if checkpoint.is_err() {
            tracing::warn!(target: TARGET, run_id = %run.id, "loop checkpoint failed");
        }
        let held = held_terminals(effects.owners.as_ref(), &[run.terminal_id]).await;
        let terminal = effects.endings.ports.terminal(run.id, run.terminal_id);
        let retire = binding
            .child_session_id
            .and_then(|id| effects.endings.ports.prepare_session_retirement(id));
        let request = RunTermination {
            intent: TerminationIntent {
                run_id: run.id,
                action: TerminalAction::Fail,
                reason: Some(DOOM_LOOP),
                result_prefix: None,
            },
            terminal_reason: Some(DOOM_LOOP),
            close_details: None,
            counters: [0, 0],
            sandbox_violations: None,
            held_terminals: &held,
        };
        match end_monitor_run(
            &self.pool,
            terminal.as_ref(),
            Arc::clone(&effects.endings.sessions),
            binding,
            &request,
        )
        .await
        {
            Ok(Some(_)) => {
                if let Some(retire) = retire {
                    retire();
                }
                if let Some(delivery) = &effects.completion
                    && delivery
                        .deliver_completion(CompletionHandoff::Existing {
                            run_id: run.id,
                            message: None,
                        })
                        .await
                        .is_err()
                {
                    tracing::warn!(target: TARGET, run_id = %run.id, "loop completion handoff was refused");
                }
            }
            Ok(None) => {}
            Err(_) => {
                tracing::warn!(target: TARGET, run_id = %run.id, "the looping run could not be ended")
            }
        }
    }
}

//! Fenced recovery for the interval between credential issuance and settled startup.

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use gobby_agents::capture::TerminalIncarnation;
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::session_variables::SessionVariableTransfer;
use gobby_terminals::repository;
use gobby_terminals::workspace_placement::{PlacementAttempt, rollback_failed_start};
use serde_json::Value;
use tokio::time::timeout;
#[cfg(unix)]
use tokio::time::{MissedTickBehavior, interval};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::hub_launch::composition::LaunchIdentity;

use super::admission::{Attempt, Seat};
use super::{SpawnHost, TerminalHealth, settle};

const RETIREMENT_INTERVAL: Duration = Duration::from_secs(5);

impl SpawnHost {
    #[cfg(unix)]
    pub(super) fn start_retirement_sweep(self: &Arc<Self>) {
        let host = Arc::downgrade(self);
        let mut stop = self.stop.subscribe();
        self.work
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .spawn(async move {
                let mut tick = interval(RETIREMENT_INTERVAL);
                tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = stop.wait_for(|stopping| *stopping) => return,
                        _ = tick.tick() => {}
                    }
                    let Some(host) = host.upgrade() else { return };
                    host.fence
                        .clone()
                        .scope(async {
                            host.retry_retirements().await;
                            host.recover_unsettled(false).await;
                        })
                        .await;
                }
            });
    }

    pub(super) async fn record_dispatch(&self, attempt: &Attempt) -> bool {
        let identity = &attempt.identity;
        self.pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                       || '{\"native_spawn_phase\":\"requested\"}'::jsonb, updated_at = now()
                     WHERE id = $1 AND machine_id = $2 AND child_session_id = $3
                       AND status = 'pending'
                       AND resume_metadata_json ->> 'spawn_host_generation' = $4
                       AND resume_metadata_json ->> 'native_spawn_phase' = 'prepare'",
                    &[
                        &identity.run_id,
                        &self.machine,
                        &identity.child_session_id,
                        &self.generation.to_string(),
                    ],
                )
                .await
            })
            .await
            .is_ok_and(|changed| changed == 1)
    }

    pub(super) async fn record_uncertain(&self, attempt: &Attempt) {
        let run = attempt.identity.run_id;
        tracing::warn!(run_id = %run, stage = "dispatch", "Agent launch outcome is uncertain");
        if attempt.identity.machine_id == self.machine {
            let _ = self
                .pool
                .transaction(None, async |tx| {
                    tx.execute(
                        "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                       || '{\"native_spawn_phase\":\"uncertain\"}'::jsonb, updated_at = now()
                     WHERE id = $1 AND machine_id = $2
                       AND resume_metadata_json ->> 'native_spawn_phase' = 'requested'
                       AND resume_metadata_json ->> 'spawn_host_generation' = $3",
                        &[&run, &self.machine, &self.generation.to_string()],
                    )
                    .await
                })
                .await;
        }
    }

    pub(super) async fn stop_after_refused_start(
        &self,
        run: Uuid,
        terminal: Uuid,
        clean: bool,
    ) -> bool {
        let _guard = self.retirement_lock.lock().await;
        if !self.reserve_stop(run, terminal).await {
            return false;
        }
        self.stop_and_retire(run, terminal, clean, None).await;
        true
    }

    async fn reserve_stop(&self, run: Uuid, terminal: Uuid) -> bool {
        self.pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                   || '{\"native_spawn_phase\":\"stop\"}'::jsonb, updated_at = now()
                 WHERE id = $1 AND machine_id = $2 AND terminal_id = $3
                   AND status IN ('cancelled', 'error', 'timeout', 'success')
                   AND resume_metadata_json ->> 'native_spawn_phase' IN ('requested', 'uncertain')",
                    &[&run, &self.machine, &terminal],
                )
                .await
            })
            .await
            .is_ok_and(|count| count == 1)
    }

    pub(super) async fn stop_and_retire(
        &self,
        run: Uuid,
        terminal: Uuid,
        clean: bool,
        captured: Option<TerminalIncarnation>,
    ) {
        if !self.holds_lease().await {
            return;
        }
        let bound = match captured {
            Some(bound) => Some(bound),
            None => self
                .pool
                .read_snapshot(async |tx| {
                    let Some(row) = repository::get(tx, terminal).await? else {
                        return Ok(None);
                    };
                    let Some(run_row) = tx.query_opt(
                    "SELECT resume_metadata_json -> 'native_spawn_prompt_terminal_generation'
                     FROM agent_runs WHERE id = $1 AND terminal_id = $2 AND machine_id = $3",
                    &[&run, &terminal, &self.machine],
                ).await? else { return Ok(None); };
                    let generation: Option<serde_json::Value> = run_row.try_get(0)?;
                    Ok::<_, anyhow::Error>(
                        (row.agent_run_id == Some(run)
                            && row.machine_id == self.machine
                            && generation.is_none_or(|value| {
                                value.as_i64() == Some(i64::from(row.attempt_generation))
                            }))
                        .then(|| TerminalIncarnation::from(&row)),
                    )
                })
                .await
                .ok()
                .flatten(),
        };
        if let Some(bound) = bound {
            let generation = bound.attempt_generation;
            if self.holds_lease().await && self.io.stop_unsettled_launch(run, bound).await {
                self.retire_terminal(run, terminal, clean, Some(generation))
                    .await;
                return;
            }
        }
        tracing::warn!(run_id = %run, stage = "stop", "Agent terminal stop remains uncertain");
        let _ = self
            .pool
            .transaction(None, async |tx| {
                tx.execute(
                    "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                       || '{\"native_spawn_phase\":\"stop_retry\"}'::jsonb, updated_at = now()
                     WHERE id = $1 AND machine_id = $2 AND terminal_id = $3
                       AND status IN ('cancelled', 'error', 'timeout', 'success')
                       AND resume_metadata_json ->> 'native_spawn_phase' IN ('stop', 'stop_retry')",
                    &[&run, &self.machine, &terminal],
                )
                .await
            })
            .await;
    }

    pub(super) async fn retire_prompt_launch(
        &self,
        attempt: &Attempt,
        bound: Option<TerminalIncarnation>,
        reason: &'static str,
        clean: bool,
        recovered: bool,
    ) {
        use gobby_terminals::write::verified_submit::{LaunchPromptMarker, launch_prompt_marker};

        let guard = self.retirement_lock.lock().await;
        let id = &attempt.identity;
        let Some(terminal) = id.terminal_id else {
            return;
        };
        let reserved = self.pool.fenced_transaction(None, async |tx| {
            tx.acquire_lock(&SessionVariableTransfer::new([id.child_session_id])).await?;
            let Some(run) = tx.query_opt(
                "SELECT resume_metadata_json -> 'native_spawn_prompt_terminal_generation'
                 FROM agent_runs WHERE id = $1 AND child_session_id = $2 AND machine_id = $3
                   AND terminal_id = $4 AND status = 'running'
                   AND resume_metadata_json ->> 'native_spawn_phase' = 'prompt' FOR UPDATE",
                &[&id.run_id, &id.child_session_id, &id.machine_id, &id.terminal_id],
            ).await? else { return Ok(None); };
            let generation: Option<serde_json::Value> = run.try_get(0)?;
            let row = repository::get_for_update(tx, terminal).await?.filter(|row| {
                row.agent_run_id == Some(id.run_id) && row.session_id == Some(id.child_session_id)
                    && row.machine_id == id.machine_id && row.project_id == id.project_id
                    && generation.as_ref().and_then(serde_json::Value::as_i64) == Some(i64::from(row.attempt_generation))
                    && bound.as_ref().is_none_or(|bound| bound.terminal_id == terminal
                        && bound.attempt_generation == row.attempt_generation)
            });
            let key = format!("launch:{}", id.attempt_id);
            let marker = row.as_ref().and_then(|row| launch_prompt_marker(row, &key));
            let preserve = recovered && marker == Some(LaunchPromptMarker::Reserved);
            let stopped = row.as_ref().filter(|_| marker.is_some() && !preserve)
                .map(TerminalIncarnation::from);
            let stop = stopped.is_some();
            let reason = if preserve { super::LAUNCH_PROMPT_RECOVERED } else { reason };
            tx.execute(
                "UPDATE agent_runs SET status = 'error', error = $2, completed_at = now(), updated_at = now(),
                   resume_metadata_json = CASE WHEN $3 THEN resume_metadata_json || '{\"native_spawn_phase\":\"stop\"}'::jsonb
                     WHEN $4 THEN resume_metadata_json || '{\"native_spawn_phase\":\"prompt_attention\"}'::jsonb
                     ELSE resume_metadata_json - 'native_spawn_phase' - 'native_spawn_prompt_terminal_generation' END
                 WHERE id = $1",
                &[&id.run_id, &reason, &stop, &preserve],
            ).await?;
            tx.query_opt("SELECT id FROM sessions WHERE id = $1 FOR UPDATE", &[&id.child_session_id]).await?;
            settle::release_failed_seat(tx, attempt, true).await?;
            if !stop {
                settle::report_start(tx, id.run_id, id.child_session_id, id.parent_session_id, false, Some(reason)).await?;
            }
            Ok::<_, anyhow::Error>(Some((stopped, preserve)))
        }).await;
        if let Ok(Some((Some(bound), _))) = reserved {
            self.stop_and_retire(id.run_id, terminal, clean, Some(bound))
                .await;
        } else if matches!(reserved, Ok(Some((None, true)))) {
            drop(guard);
            self.complete_launch_attention(attempt).await;
        }
    }

    pub(super) async fn complete_launch_attention(&self, attempt: &Attempt) {
        use gobby_terminals::write::verified_submit::{
            LaunchPromptMarker, clear_launch_reservation_in, launch_prompt_marker,
        };

        let id = &attempt.identity;
        let (Some(attention), Some(terminal)) = (&self.launch_attention, id.terminal_id) else {
            return;
        };
        let read_pending = async |tx: &gobby_core::postgres_pool::Transaction<'_>| {
            tx.query_opt(
                "SELECT error, resume_metadata_json -> 'native_spawn_prompt_terminal_generation',
                        resume_metadata_json ? 'native_spawn_last_probe' FROM agent_runs
                 WHERE id = $1 AND machine_id = $2 AND child_session_id = $3 AND terminal_id = $4
                   AND resume_metadata_json ->> 'native_spawn_phase' = 'prompt_attention'",
                &[&id.run_id, &id.machine_id, &id.child_session_id, &terminal],
            )
            .await
        };
        let Ok(Some(pending)) = self.pool.read_snapshot(read_pending).await else {
            return;
        };
        let Ok(reason) = pending.try_get::<_, String>(0) else {
            return;
        };
        if !matches!(
            reason.as_str(),
            super::LAUNCH_PROMPT_DRAFT | super::LAUNCH_PROMPT_RECOVERED
        ) {
            return;
        }
        let Ok(Some(generation)) = pending.try_get::<_, Option<serde_json::Value>>(1) else {
            return;
        };
        let key = format!("launch:{}", id.attempt_id);
        let owns_reservation = |row: &repository::Terminal| {
            row.agent_run_id == Some(id.run_id)
                && row.session_id == Some(id.child_session_id)
                && row.machine_id == id.machine_id
                && row.project_id == id.project_id
                && generation.as_i64() == Some(i64::from(row.attempt_generation))
                && launch_prompt_marker(row, &key) == Some(LaunchPromptMarker::Reserved)
        };
        let Ok(row) = self
            .pool
            .read_snapshot(async |tx| repository::get(tx, terminal).await)
            .await
        else {
            return;
        };
        if row.as_ref().is_some_and(owns_reservation)
            && !tokio::time::timeout(
                Duration::from_secs(2),
                attention.publish_launch_prompt_attention(id, &reason),
            )
            .await
            .unwrap_or(false)
        {
            if matches!(pending.try_get::<_, bool>(2), Ok(false)) {
                tracing::warn!(run_id = %id.run_id, reason = "launch_prompt_attention_pending", "Launch attention will be retried");
            }
            self.rotate_recovery(id.run_id, "prompt_attention").await;
            return;
        }
        let _ = self.pool.fenced_transaction(None, async |tx| {
            let changed = tx.execute(
                "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                   - 'native_spawn_phase' - 'native_spawn_prompt_terminal_generation' - 'native_spawn_last_probe'
                 WHERE id = $1 AND machine_id = $2 AND child_session_id = $3 AND terminal_id = $4
                   AND resume_metadata_json ->> 'native_spawn_phase' = 'prompt_attention'
                   AND resume_metadata_json -> 'native_spawn_prompt_terminal_generation' = $5",
                &[&id.run_id, &id.machine_id, &id.child_session_id, &terminal, &generation],
            ).await?;
            if changed == 1
                && let Some(row) = repository::get_for_update(tx, terminal).await?.filter(owns_reservation)
            {
                clear_launch_reservation_in(tx, &row, &key).await?;
            }
            Ok::<_, anyhow::Error>(())
        }).await;
    }

    async fn retire_terminal(
        &self,
        run: Uuid,
        terminal: Uuid,
        clean: bool,
        stopped_generation: Option<i32>,
    ) {
        let never_dispatched = stopped_generation.is_none();
        let committed = self.pool.transaction(None, async |tx| {
            let changed = tx.query_opt(
                "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                   || '{\"native_spawn_phase\":\"retire\"}'::jsonb, updated_at = now()
                 WHERE id = $1 AND machine_id = $2 AND terminal_id = $3
                   AND status IN ('cancelled', 'error', 'timeout', 'success')
                   AND (CASE WHEN $4 THEN resume_metadata_json ->> 'native_spawn_phase' = 'prepare'
                         OR (resume_metadata_json ->> 'native_spawn_phase' = 'requested'
                            AND resume_metadata_json ->> 'spawn_host_generation' = $5)
                         ELSE resume_metadata_json ->> 'native_spawn_phase' IN ('stop', 'stop_retry') END)
                 RETURNING resume_metadata_json -> 'native_spawn_prompt_terminal_generation',
                           child_session_id, parent_session_id, error",
                &[&run, &self.machine, &terminal, &never_dispatched, &self.generation.to_string()],
            ).await?;
            let Some(changed) = changed else {
                return Ok(None);
            };
            let row = repository::get_for_update(tx, terminal).await?
                .ok_or_else(|| anyhow::anyhow!("retiring terminal disappeared"))?;
            anyhow::ensure!(row.agent_run_id == Some(run) && row.machine_id == self.machine,
                "stopped terminal changed owner");
            anyhow::ensure!(stopped_generation.is_none_or(|generation| row.attempt_generation == generation),
                "stopped terminal changed incarnation");
            match row.state {
                repository::State::Orphaned => {
                    repository::mark_exited_in(tx, terminal).await?;
                }
                repository::State::Pending | repository::State::Live => {
                    repository::exit_run_terminal_in(tx, terminal, &[]).await?;
                }
                repository::State::Exited => {}
            }
            let prompt_generation: Option<serde_json::Value> = changed.try_get(0)?;
            if let Some(stopped) = stopped_generation
                && prompt_generation.and_then(|value| value.as_i64()) == Some(i64::from(stopped))
            {
                gobby_terminals::write::Coordinator::clear_launch_prompt_on_exit_in(tx, terminal, stopped).await?;
                let reason: String = changed.try_get(3)?;
                settle::report_start(tx, run, changed.try_get(1)?, changed.try_get(2)?, false, Some(&reason)).await?;
                tx.execute("UPDATE agent_runs SET resume_metadata_json =
                    resume_metadata_json - 'native_spawn_prompt_terminal_generation' WHERE id = $1", &[&run]).await?;
            }
            let placement = row.spawn_key.as_deref()
                .and_then(|key| PlacementAttempt::from_key(terminal, key).ok());
            if let Some(placement) = placement
                && let Some(exited) = repository::get(tx, terminal).await?
            {
                rollback_failed_start(tx, placement, &exited).await?;
            }
            Ok::<_, anyhow::Error>(Some(placement))
        }).await;
        match committed {
            Ok(Some(placement)) => {
                if let Some(placement) = placement {
                    self.release_placement(placement);
                }
                self.retire_and_offer(run, clean).await;
            }
            Ok(None) => {}
            Err(_) => {
                tracing::warn!(run_id = %run, stage = "stop", "Agent stop settlement was not committed");
            }
        }
    }

    pub(super) async fn finish_retirement(&self, run: Uuid, clean: bool) {
        let _guard = self.retirement_lock.lock().await;
        self.retire_and_offer(run, clean).await;
    }

    /// The owner reached a definite no-launch result after a different operation ended the run.
    pub(super) async fn retire_finished_preparation(&self, run: Uuid, terminal: Uuid, clean: bool) {
        let _guard = self.retirement_lock.lock().await;
        self.retire_terminal(run, terminal, clean, None).await;
    }

    async fn retire_and_offer(&self, run: Uuid, clean: bool) {
        self.retire(run, clean).await;
        self.offer_stopped_completion(run).await;
    }

    async fn retire(&self, run: Uuid, clean: bool) {
        if !self.holds_lease().await {
            return;
        }
        let authorized = self
            .pool
            .read_snapshot(async |tx| {
                tx.query_opt(
                    "SELECT id FROM agent_runs WHERE id = $1 AND machine_id = $2
                   AND status IN ('cancelled', 'error', 'timeout', 'success')
                   AND resume_metadata_json ->> 'native_spawn_phase' = 'retire'",
                    &[&run, &self.machine],
                )
                .await
            })
            .await;
        if !matches!(authorized, Ok(Some(_))) {
            return;
        }
        if !self.io.compensate(run, clean).await {
            tracing::warn!(run_id = %run, stage = "retire", "Agent launch retirement will retry");
            let _ =
                self.pool
                    .transaction(None, async |tx| {
                        tx.execute(
                    "UPDATE agent_runs SET updated_at = now() WHERE id = $1 AND machine_id = $2
                       AND resume_metadata_json ->> 'native_spawn_phase' = 'retire'",
                    &[&run, &self.machine],
                ).await
                    })
                    .await;
            return;
        }
        let completed = self.pool.transaction(None, async |tx| {
            settle::release_retired_run_claim(tx, run, self.machine).await?;
            let changed = tx.execute(
                "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                        - 'native_spawn_phase' - 'native_spawn_claim_requested'
                        - 'native_spawn_last_probe',
                        updated_at = now()
                 WHERE id = $1 AND machine_id = $2 AND resume_metadata_json ->> 'native_spawn_phase' = 'retire'",
                &[&run, &self.machine],
            ).await?;
            anyhow::ensure!(changed == 1, "credential retirement reservation changed");
            Ok::<_, anyhow::Error>(())
        }).await;
        if completed.is_err() {
            tracing::warn!(run_id = %run, stage = "retire", "Agent launch retirement was not committed");
        }
    }

    // Call under retirement_lock. Cleanup and completion admission have separate receipts.
    async fn offer_stopped_completion(&self, run: Uuid) {
        if self.completion.is_none() {
            return;
        }
        let pending = self.pool.read_snapshot(async |tx| {
            tx.query_opt(
                "SELECT id FROM agent_runs WHERE id = $1 AND machine_id = $2
                   AND status IN ('cancelled', 'error')
                   AND resume_metadata_json -> 'native_spawn_stop_completion' = 'true'::jsonb
                   AND COALESCE(resume_metadata_json ->> 'native_spawn_phase', 'retire') = 'retire'",
                &[&run, &self.machine],
            ).await
        }).await;
        if !matches!(pending, Ok(Some(_))) {
            return;
        }
        let accepted = self.deliver_failed_completion(run).await;
        let settled = self.pool.transaction(None, async |tx| {
            // Rotate a refused offer so it cannot starve the bounded retirement sweep.
            tx.execute(
                "UPDATE agent_runs SET updated_at = now(), resume_metadata_json =
                   CASE WHEN $3 THEN resume_metadata_json - 'native_spawn_stop_completion'
                        ELSE resume_metadata_json END
                 WHERE id = $1 AND machine_id = $2 AND status IN ('cancelled', 'error')
                   AND resume_metadata_json -> 'native_spawn_stop_completion' = 'true'::jsonb
                   AND COALESCE(resume_metadata_json ->> 'native_spawn_phase', 'retire') = 'retire'",
                &[&run, &self.machine, &accepted],
            ).await
        }).await;
        if settled.is_err() {
            tracing::warn!(run_id = %run, stage = "retire", "Agent completion offer was not recorded");
        }
    }

    async fn retry_retirements(&self) {
        let Ok(_guard) = self.retirement_lock.try_lock() else {
            return;
        };
        if !self.authorized().await {
            return;
        }
        let Ok(rows) = self.pool.read_snapshot(async |tx| {
            tx.query(
                "SELECT id, terminal_id, resume_metadata_json ->> 'native_spawn_phase',
                        COALESCE(resume_metadata_json -> 'native_spawn_cleanup' = 'true'::jsonb, false)
                 FROM agent_runs WHERE machine_id = $1
                   AND status IN ('cancelled', 'error', 'timeout', 'success')
                   AND (resume_metadata_json ->> 'native_spawn_phase' IN ('retire', 'stop', 'stop_retry', 'uncertain')
                     OR (resume_metadata_json ->> 'native_spawn_phase' IN ('prepare', 'requested')
                       AND resume_metadata_json ->> 'spawn_host_generation' <> $2)
                     OR ($3 AND resume_metadata_json ->> 'native_spawn_phase' IS NULL
                       AND status IN ('cancelled', 'error')
                       AND resume_metadata_json -> 'native_spawn_stop_completion' = 'true'::jsonb))
                 ORDER BY updated_at, id LIMIT 8",
                &[&self.machine, &self.generation.to_string(), &self.completion.is_some()],
            ).await
        }).await else { return };
        for row in rows {
            let read = || -> anyhow::Result<(Uuid, Option<Uuid>, Option<String>, bool)> {
                Ok((
                    row.try_get(0)?,
                    row.try_get(1)?,
                    row.try_get(2)?,
                    row.try_get(3)?,
                ))
            };
            let Ok((run, terminal, phase, clean)) = read() else {
                continue;
            };
            match (phase.as_deref(), terminal) {
                (None, _) => self.offer_stopped_completion(run).await,
                (Some("retire"), _) => self.retire_and_offer(run, clean).await,
                (Some("prepare"), Some(terminal)) => {
                    self.retire_terminal(run, terminal, clean, None).await;
                }
                (Some(phase), Some(terminal))
                    if matches!(phase, "stop" | "stop_retry")
                        || self.reserve_stop(run, terminal).await =>
                {
                    self.stop_and_retire(run, terminal, clean, None).await;
                }
                _ => {}
            }
        }
    }

    pub(super) async fn retire_unlaunched(&self) {
        self.recover_unsettled(true).await;
    }

    pub(super) async fn recover_unsettled(&self, stopping: bool) {
        let Ok(_guard) = self.recovery_lock.try_lock() else {
            return;
        };
        let rows = self.recovery_candidates(stopping).await;
        self.recover_candidates(rows, stopping).await;
    }

    pub(super) async fn queue_recovery(self: &Arc<Self>) {
        let Ok(guard) = Arc::clone(&self.recovery_lock).try_lock_owned() else {
            return;
        };
        // Snapshot before reserving the new run so this pass cannot recover its launch.
        let rows = self.recovery_candidates(false).await;
        let mut work = self
            .work
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *self.stop.borrow() {
            return;
        }
        while work.try_join_next().is_some() {}
        let host = Arc::clone(self);
        work.spawn(FenceCapture::carry(async move {
            let _guard = guard;
            host.retry_retirements().await;
            host.recover_candidates(rows, false).await;
        }));
    }

    async fn recovery_candidates(&self, stopping: bool) -> Vec<Row> {
        if !self.holds_lease().await {
            return Vec::new();
        }
        self.pool.read_snapshot(async |tx| {
            tx.query(
                "SELECT r.id, r.child_session_id, r.parent_session_id, s.project_id,
                        r.terminal_id, t.spawn_key, r.resume_metadata_json, r.task_id, r.status,
                        r.claimed_session_id
                 FROM agent_runs r JOIN sessions s ON s.id = r.child_session_id
                 LEFT JOIN terminals t ON t.id = r.terminal_id
                 WHERE r.machine_id = $1
                   AND (r.resume_metadata_json ->> 'daemon_stop_resume_phase' IS NULL
                     OR r.resume_metadata_json ->> 'native_spawn_phase' = 'prompt_attention') AND (
                    r.resume_metadata_json ->> 'native_spawn_phase' = 'prompt_attention'
                    OR (r.status IN ('pending', 'running') AND (
                    ($2 AND r.resume_metadata_json ->> 'spawn_host_generation' = $3
                        AND ((r.status = 'pending' AND r.resume_metadata_json ->> 'native_spawn_phase' = 'prepare')
                            OR r.resume_metadata_json ->> 'native_spawn_phase' = 'prompt'))
                    OR (NOT $2 AND (
                        r.resume_metadata_json ->> 'native_spawn_phase' = 'uncertain'
                        OR (r.resume_metadata_json ->> 'native_spawn_phase' IN ('prepare', 'requested')
                            AND r.resume_metadata_json ->> 'spawn_host_generation' <> $3)
                        OR (r.resume_metadata_json ->> 'native_spawn_phase' = 'prompt'
                            AND (r.resume_metadata_json ->> 'spawn_host_generation' IS DISTINCT FROM $3
                                OR r.updated_at < now() - make_interval(secs => $4))))))))
                 ORDER BY CASE
                     WHEN jsonb_typeof(r.resume_metadata_json -> 'native_spawn_last_probe') = 'number'
                     THEN (r.resume_metadata_json ->> 'native_spawn_last_probe')::numeric
                     ELSE EXTRACT(EPOCH FROM r.updated_at)
                 END, r.id LIMIT 8",
                &[&self.machine, &stopping, &self.generation.to_string(), &super::PROMPT_WINDOW.as_secs_f64()],
            ).await
        }).await.unwrap_or_default()
    }

    async fn recover_candidates(&self, rows: Vec<Row>, stopping: bool) {
        for row in rows {
            let Ok((attempt, metadata, status)) = decode_attempt(self.machine, &row) else {
                continue;
            };
            let run = attempt.identity.run_id;
            let Some(phase) = metadata["native_spawn_phase"].as_str() else {
                continue;
            };
            if phase == "prompt_attention" {
                self.complete_launch_attention(&attempt).await;
                continue;
            }
            if phase == "prompt" {
                if !stopping
                    && self
                        .launch_attention
                        .as_ref()
                        .is_some_and(|host| host.has_active_launch_prompt(&attempt.identity))
                {
                    continue;
                }
                let clean = metadata["native_spawn_cleanup"].as_bool().unwrap_or(false);
                self.retire_prompt_launch(
                    &attempt,
                    None,
                    super::LAUNCH_PROMPT_UNCONFIRMED,
                    clean,
                    true,
                )
                .await;
                continue;
            }
            let recovered_terminal = if phase != "prepare" {
                let Some(terminal) = attempt.identity.terminal_id else {
                    self.rotate_recovery(run, phase).await;
                    continue;
                };
                let observed = self
                    .pool
                    .read_snapshot(async |tx| repository::get(tx, terminal).await)
                    .await;
                let Ok(Some(observed)) = observed else {
                    self.rotate_recovery(run, phase).await;
                    continue;
                };
                if observed.agent_run_id != Some(run)
                    || observed.machine_id != self.machine
                    || observed.session_id != Some(attempt.identity.child_session_id)
                {
                    self.rotate_recovery(run, phase).await;
                    continue;
                }
                let bound = TerminalIncarnation::from(&observed);
                match timeout(RETIREMENT_INTERVAL, self.io.health(run, terminal)).await {
                    Ok(TerminalHealth::Dead { .. }) => Some(bound),
                    Ok(TerminalHealth::Live) => {
                        if observed.state == repository::State::Live {
                            let claim_requested = metadata["native_spawn_claim_requested"]
                                .as_bool()
                                .unwrap_or(attempt.claimed_task.is_some());
                            let started = self
                                .pool
                                .transaction(None, async |tx| {
                                    settle::started(
                                        tx,
                                        &attempt,
                                        claim_requested,
                                        None,
                                        Some(&bound),
                                        false,
                                    )
                                    .await
                                })
                                .await;
                            if started.is_ok_and(|started| started) {
                                self.release_settled_placement(&attempt).await;
                                continue;
                            }
                        }
                        let clean = metadata["native_spawn_cleanup"].as_bool().unwrap_or(false);
                        let _guard = self.retirement_lock.lock().await;
                        if self.reserve_failed_recovery(&attempt, &bound).await {
                            self.stop_and_retire(run, terminal, clean, Some(bound))
                                .await;
                        } else {
                            self.rotate_recovery(run, phase).await;
                        }
                        continue;
                    }
                    _ => {
                        self.rotate_recovery(run, phase).await;
                        continue;
                    }
                }
            } else {
                None
            };
            let ended = if status == "pending" {
                "cancelled"
            } else {
                "error"
            };
            let settled = self
                .pool
                .transaction(None, async |tx| {
                    settle::failed(
                        tx,
                        &attempt,
                        ended,
                        "Recovered agent launch did not survive",
                        true,
                        recovered_terminal.as_ref(),
                    )
                    .await
                })
                .await;
            if settled.is_ok_and(|settled| settled) {
                self.release_settled_placement(&attempt).await;
                let clean = metadata["native_spawn_cleanup"].as_bool().unwrap_or(false);
                if stopping {
                    let _guard = self.retirement_lock.lock().await;
                    // A successor rechecks the durable marker after any in-flight issuer write.
                    let _ = self.io.compensate(run, clean).await;
                    self.offer_stopped_completion(run).await;
                } else {
                    self.finish_retirement(run, clean).await;
                }
            } else if !stopping {
                self.rotate_recovery(run, phase).await;
            }
        }
    }

    // A committed start clears its phase in the same transaction as its receipt. A
    // successful reservation therefore proves that a start with an uncertain result did not commit.
    async fn reserve_failed_recovery(
        &self,
        attempt: &Attempt,
        bound: &TerminalIncarnation,
    ) -> bool {
        let id = &attempt.identity;
        self.pool.transaction(None, async |tx| {
            tx.acquire_lock(&SessionVariableTransfer::new([id.child_session_id])).await?;
            if !settle::lock_recovered_terminal(tx, attempt, bound, None).await? {
                return Ok(false);
            }
            tx.query_opt("SELECT id FROM sessions WHERE id = $1 FOR UPDATE", &[&id.child_session_id]).await?;
            let changed = tx.query_opt(
                "UPDATE agent_runs SET status = 'error', completed_at = now(), updated_at = now(),
                       error = 'Live agent launch could not be finalized',
                       resume_metadata_json = resume_metadata_json
                         || '{\"native_spawn_phase\":\"stop\",\"native_spawn_stop_completion\":true}'::jsonb
                 WHERE id = $1 AND machine_id = $2 AND child_session_id = $3 AND terminal_id = $4
                   AND status IN ('pending', 'running')
                   AND resume_metadata_json ->> 'native_spawn_phase' IN ('requested', 'uncertain')
                 RETURNING started_at IS NOT NULL",
                &[&id.run_id, &id.machine_id, &id.child_session_id, &bound.terminal_id],
            ).await?;
            let Some(changed) = changed else {
                return Ok(false);
            };
            settle::release_failed_seat(tx, attempt, changed.try_get(0)?).await?;
            Ok::<_, anyhow::Error>(true)
        }).await.is_ok_and(|reserved| reserved)
    }

    async fn rotate_recovery(&self, run: Uuid, phase: &str) {
        let _ = self.pool.transaction(None, async |tx| {
            tx.execute(
                "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                   || jsonb_build_object('native_spawn_last_probe', EXTRACT(EPOCH FROM clock_timestamp()))
                 WHERE id = $1 AND machine_id = $2
                   AND (status IN ('pending', 'running') OR $3 = 'prompt_attention')
                   AND resume_metadata_json ->> 'native_spawn_phase' = $3",
                &[&run, &self.machine, &phase],
            ).await
        }).await;
    }
}

fn decode_attempt(machine: Uuid, row: &Row) -> anyhow::Result<(Attempt, Value, String)> {
    let run: Uuid = row.try_get(0)?;
    let child: Uuid = row.try_get(1)?;
    let parent: Uuid = row.try_get(2)?;
    let terminal: Option<Uuid> = row.try_get(4)?;
    let metadata: Value = row.try_get(6)?;
    let retained_claim: Option<Uuid> = row.try_get(9)?;
    let task: Option<Uuid> = row.try_get(7)?;
    let placement = terminal
        .zip(row.try_get::<_, Option<String>>(5)?)
        .and_then(|(terminal, key)| PlacementAttempt::from_key(terminal, &key).ok());
    let seat = if let Some(resumed) = metadata.get("resumed_spawn") {
        Seat::Resumed {
            previous_run: resumed["previous_run"]
                .as_str()
                .and_then(|id| id.parse().ok()),
        }
    } else {
        Seat::Fresh
    };
    let attempt = Attempt {
        identity: LaunchIdentity {
            attempt_id: run,
            machine_id: machine,
            project_id: row.try_get(3)?,
            run_id: run,
            child_session_id: child,
            parent_session_id: parent,
            terminal_id: terminal,
        },
        claimed_task: task.filter(|_| retained_claim == Some(child)),
        docs_task: false,
        actor: metadata["caller_session_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .unwrap_or(parent),
        seat,
        placement,
    };
    Ok((attempt, metadata, row.try_get(8)?))
}

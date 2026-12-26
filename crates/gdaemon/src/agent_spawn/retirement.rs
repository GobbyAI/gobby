//! Fenced recovery for the interval between credential issuance and settled startup.

#[cfg(test)]
mod tests;

#[cfg(unix)]
use std::sync::Arc;
use std::time::Duration;

use gobby_agents::capture::TerminalIncarnation;
use gobby_terminals::repository;
use gobby_terminals::workspace_placement::{PlacementAttempt, rollback_owned};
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
        self.stop_and_retire(run, terminal, clean).await;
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

    async fn stop_and_retire(&self, run: Uuid, terminal: Uuid, clean: bool) {
        if !self.holds_lease().await {
            return;
        }
        let bound = self
            .pool
            .read_snapshot(async |tx| repository::get(tx, terminal).await)
            .await
            .ok()
            .flatten()
            .filter(|row| row.agent_run_id == Some(run) && row.machine_id == self.machine)
            .map(|row| TerminalIncarnation::from(&row));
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

    async fn retire_terminal(
        &self,
        run: Uuid,
        terminal: Uuid,
        clean: bool,
        stopped_generation: Option<i32>,
    ) {
        let never_dispatched = stopped_generation.is_none();
        let committed = self.pool.transaction(None, async |tx| {
            let changed = tx.execute(
                "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                   || '{\"native_spawn_phase\":\"retire\"}'::jsonb, updated_at = now()
                 WHERE id = $1 AND machine_id = $2 AND terminal_id = $3
                   AND status IN ('cancelled', 'error', 'timeout', 'success')
                   AND (CASE WHEN $4 THEN resume_metadata_json ->> 'native_spawn_phase' = 'prepare'
                         AND resume_metadata_json ->> 'spawn_host_generation' <> $5
                         ELSE resume_metadata_json ->> 'native_spawn_phase' IN ('stop', 'stop_retry') END)",
                &[&run, &self.machine, &terminal, &never_dispatched, &self.generation.to_string()],
            ).await?;
            anyhow::ensure!(changed == 1, "stopped run lost its retirement reservation");
            let row = repository::get_for_update(tx, terminal).await?
                .ok_or_else(|| anyhow::anyhow!("retiring terminal disappeared"))?;
            anyhow::ensure!(row.agent_run_id == Some(run) && row.machine_id == self.machine,
                "stopped terminal changed owner");
            anyhow::ensure!(stopped_generation.is_none_or(|generation| row.attempt_generation == generation),
                "stopped terminal changed incarnation");
            repository::exit_run_terminal_in(tx, terminal, &[]).await?;
            let placement = row.spawn_key.as_deref()
                .and_then(|key| PlacementAttempt::from_key(terminal, key).ok());
            if let Some(placement) = placement
                && let Some(exited) = repository::get(tx, terminal).await?
            {
                rollback_owned(tx, placement, &exited).await?;
            }
            Ok::<_, anyhow::Error>(placement)
        }).await;
        if let Ok(placement) = committed {
            if let Some(placement) = placement {
                self.release_placement(placement);
            }
            self.retire(run, clean).await;
        } else {
            tracing::warn!(run_id = %run, stage = "stop", "Agent stop settlement was not committed");
        }
    }

    pub(super) async fn finish_retirement(&self, run: Uuid, clean: bool) {
        let _guard = self.retirement_lock.lock().await;
        self.retire(run, clean).await;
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
                "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json - 'native_spawn_phase',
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

    pub(super) async fn retry_retirements(&self) {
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
                   AND (resume_metadata_json ->> 'native_spawn_phase' IN ('retire', 'stop', 'stop_retry')
                     OR (resume_metadata_json ->> 'native_spawn_phase' IN ('prepare', 'requested', 'uncertain')
                       AND resume_metadata_json ->> 'spawn_host_generation' <> $2))
                 ORDER BY updated_at, id LIMIT 8",
                &[&self.machine, &self.generation.to_string()],
            ).await
        }).await else { return };
        for row in rows {
            let read = || -> anyhow::Result<(Uuid, Option<Uuid>, String, bool)> {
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
            if phase == "retire" {
                self.retire(run, clean).await;
            } else if let Some(terminal) = terminal {
                if phase == "prepare" {
                    self.retire_terminal(run, terminal, clean, None).await;
                } else if matches!(phase.as_str(), "stop" | "stop_retry")
                    || self.reserve_stop(run, terminal).await
                {
                    self.stop_and_retire(run, terminal, clean).await;
                }
            }
        }
    }

    pub(super) async fn retire_unlaunched(&self) {
        self.recover_unsettled(true).await;
    }

    async fn recover_unsettled(&self, stopping: bool) {
        let Ok(_guard) = self.retirement_lock.try_lock() else {
            return;
        };
        if !self.holds_lease().await {
            return;
        }
        let Ok(rows) = self.pool.read_snapshot(async |tx| {
            tx.query(
                "SELECT r.id, r.child_session_id, r.parent_session_id, s.project_id,
                        r.terminal_id, t.spawn_key, r.resume_metadata_json, r.task_id, r.status
                 FROM agent_runs r JOIN sessions s ON s.id = r.child_session_id
                 LEFT JOIN terminals t ON t.id = r.terminal_id
                 WHERE r.machine_id = $1 AND r.status IN ('pending', 'running') AND (
                    ($2 AND r.status = 'pending' AND r.resume_metadata_json ->> 'native_spawn_phase' = 'prepare'
                        AND r.resume_metadata_json ->> 'spawn_host_generation' = $3)
                    OR (NOT $2 AND (
                        r.resume_metadata_json ->> 'native_spawn_phase' = 'uncertain'
                        OR (r.resume_metadata_json ->> 'native_spawn_phase' IN ('prepare', 'requested')
                            AND r.resume_metadata_json ->> 'spawn_host_generation' <> $3))))
                 ORDER BY r.updated_at, r.id LIMIT 8",
                &[&self.machine, &stopping, &self.generation.to_string()],
            ).await
        }).await else { return };
        for row in rows {
            let Ok((attempt, metadata, status)) = decode_attempt(self.machine, &row) else {
                continue;
            };
            let run = attempt.identity.run_id;
            if metadata["native_spawn_phase"] != "prepare" {
                let Some(terminal) = attempt.identity.terminal_id else {
                    continue;
                };
                if !matches!(
                    timeout(RETIREMENT_INTERVAL, self.io.health(run, terminal)).await,
                    Ok(TerminalHealth::Dead { .. })
                ) {
                    continue;
                }
            }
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
                    )
                    .await
                })
                .await;
            if settled.is_ok_and(|settled| settled) {
                self.release_settled_placement(&attempt).await;
                let clean = metadata["native_spawn_cleanup"].as_bool().unwrap_or(false);
                if stopping {
                    // A successor rechecks the durable marker after any in-flight issuer write.
                    let _ = self.io.compensate(run, clean).await;
                } else {
                    self.retire(run, clean).await;
                }
            }
        }
    }
}

fn decode_attempt(machine: Uuid, row: &Row) -> anyhow::Result<(Attempt, Value, String)> {
    let run: Uuid = row.try_get(0)?;
    let parent: Uuid = row.try_get(2)?;
    let terminal: Option<Uuid> = row.try_get(4)?;
    let metadata: Value = row.try_get(6)?;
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
            child_session_id: row.try_get(1)?,
            parent_session_id: parent,
            terminal_id: terminal,
        },
        claimed_task: row.try_get(7)?,
        actor: metadata["caller_session_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .unwrap_or(parent),
        seat,
        placement,
    };
    Ok((attempt, metadata, row.try_get(8)?))
}

//! The daemon's side of an ending that a run's own refusals caused: what
//! [`gobby_agents::blocked_run::BlockedRunEnding`] asks before it stops the agent
//! (`src/gobby/workflows/engine/enforcement_checks.py:285-318`).
//!
//! Dormant. Nothing binds it until the native terminal host owns this machine's terminals.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, anyhow, ensure};
use chrono::Utc;
use gobby_agents::blocked_run::{BlockedRunFacts, BlockedRunHost};
use gobby_agents::capture::RunTerminal;
use gobby_agents::effects::EffectFailure;
use gobby_agents::ending_violation_count;
use gobby_agents::release::{clear_spawn_lease, record_sandbox_retention};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableMutation;
use gobby_sessions::mutate::{StatusSink, update_status_in};
use gobby_tasks::write::dispatch_mutex::clear_dispatch_mutex_by_run_in;
use gobby_tasks::write::run_claim_release::{
    ClaimKind, RunClaim, lock_run_claim_in, release_run_claim_in,
};
use gobby_terminals::SpawnOwners;
use serde_json::Value;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::hook_session_end::{
    OwnerSessionEndReleases, SessionEndRelease, SessionEndSandboxReaping, SessionEndSandboxRequest,
    SessionEndScope, release_in_order,
};
use crate::run_terminal::RunTerminals;

/// A run only this machine may stop.
const FACTS: &str = "SELECT terminal_id, resume_metadata_json -> 'sandbox' AS sandbox
    FROM agent_runs WHERE id = $1 AND machine_id = $2";

/// Python fails the run without counts, which stores its defaults over the stored ones
/// (`src/gobby/agents/capture.py:217`, `src/gobby/storage/agents/_lifecycle.py:470-518`).
const COUNTERS: [i32; 2] = [0, 0];

/// The claim a failed run leaves: its own task while its child holds it open, else the child's
/// oldest open claim (`src/gobby/agents/task_recovery.py:109-145`).
const CLAIM: &str = "SELECT t.id, r.child_session_id, r.claimed_session_id
    FROM agent_runs r JOIN tasks t ON t.claimed_by_session_id = r.child_session_id
    WHERE r.id = $1 AND r.machine_id = $2 AND r.status = 'error' AND t.closed_at IS NULL
    ORDER BY (t.id IS NOT DISTINCT FROM r.task_id AND t.escalated_at IS NULL
              AND NOT COALESCE(t.is_escalated, FALSE)) DESC, t.created_at
    LIMIT 1";

/// The run is still that failed run, no resume took its session over, and the session belongs to
/// no other run. A run row another writer holds is left to the periodic recovery.
const CLAIM_IS_THE_RUNS: &str = "SELECT 1 FROM agent_runs r
    JOIN sessions s ON s.id = r.child_session_id
    WHERE r.id = $1 AND r.machine_id = $2 AND s.id = $3 AND r.status = 'error'
      AND COALESCE(r.resume_metadata_json ->> 'daemon_stop_resume_consumed_by_run_id', '') = ''
      AND (s.agent_run_id IS NULL OR s.agent_run_id = r.id)
    FOR SHARE OF r NOWAIT";

/// The child session of an ended run, with its project.
const ENDED: &str = "SELECT s.id, s.project_id FROM agent_runs r
    JOIN sessions s ON s.id = r.child_session_id
    WHERE r.id = $1 AND r.machine_id = $2
      AND r.status IN ('success', 'error', 'timeout', 'cancelled')";

const LOCK_ENDED: &str = "SELECT 1 FROM agent_runs
    WHERE id = $1 AND machine_id = $2 AND child_session_id = $3
      AND status IN ('success', 'error', 'timeout', 'cancelled')
    FOR NO KEY UPDATE";

const LOCK_BOUND: &str =
    "SELECT 1 FROM sessions WHERE id = $1 AND agent_run_id = $2 FOR NO KEY UPDATE";

const CLEAR_CONTESTED_EXPIRY: &str = "UPDATE session_variables
    SET variables = variables - 'contested_terminal_expiry', updated_at = now()
    WHERE session_id = $1 AND jsonb_exists(variables, 'contested_terminal_expiry')";

/// Reads what the ending of one of this machine's runs needs.
pub struct DaemonBlockedRuns<S> {
    pool: Arc<Pool>,
    hub: Uuid,
    home: PathBuf,
    terminals: Arc<RunTerminals>,
    spawns: S,
    sink: StatusSink,
    sandbox: Arc<dyn SessionEndSandboxReaping>,
}

impl<S: SpawnOwners + Send> DaemonBlockedRuns<S> {
    /// `spawns` answers which terminals an unfinished spawn still holds. `sink` hears of the
    /// sessions the cleanup expires, and `sandbox` reaps the ended runs' sandboxes.
    pub fn new(
        pool: Arc<Pool>,
        hub: Uuid,
        home: PathBuf,
        terminals: Arc<RunTerminals>,
        spawns: S,
        sink: StatusSink,
        sandbox: Arc<dyn SessionEndSandboxReaping>,
    ) -> Self {
        Self {
            pool,
            hub,
            home,
            terminals,
            spawns,
            sink,
            sandbox,
        }
    }

    async fn read(&self, run_id: Uuid) -> anyhow::Result<BlockedRunFacts> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(FACTS, &[&run_id, &self.hub])
            .await?
            .context("this machine has no such run")?;
        let sandbox: Option<Value> = row.try_get("sandbox")?;
        let home = self.home.clone();
        let sandbox_violations =
            tokio::task::spawn_blocking(move || ending_violation_count(&home, sandbox.as_ref()))
                .await?;
        let terminal_id: Option<Uuid> = row.try_get("terminal_id")?;
        let held_terminals = match terminal_id {
            Some(terminal) => self
                .spawns
                .terminal_spawns_in_doubt(&[terminal])
                .await
                .map_err(|_| anyhow!("the terminal's spawn could not be checked"))?,
            None => Vec::new(),
        };
        ensure!(
            held_terminals.iter().all(|held| Some(*held) == terminal_id),
            "the spawn owners answered about another terminal"
        );
        Ok(BlockedRunFacts {
            machine_id: self.hub,
            terminal: terminal_id.map(|terminal| {
                let port: Arc<dyn RunTerminal> =
                    Arc::new(self.terminals.terminal(run_id, terminal));
                (terminal, port)
            }),
            counters: COUNTERS,
            sandbox_violations,
            held_terminals,
        })
    }

    async fn release_claim(&self, run_id: Uuid) -> anyhow::Result<()> {
        self.pool
            .fenced_transaction(None, async |tx| {
                let Some(row) = tx.query_opt(CLAIM, &[&run_id, &self.hub]).await? else {
                    return Ok(());
                };
                let claim = RunClaim {
                    run_id,
                    task_id: row.try_get(0)?,
                    session_id: row.try_get(1)?,
                    claimer: row.try_get(2)?,
                    kind: ClaimKind::Owned {
                        owner_may_resume: false,
                    },
                };
                let proof: [&(dyn ToSql + Sync); 3] = [&run_id, &self.hub, &claim.session_id];
                if lock_run_claim_in(tx, &claim).await?.is_none()
                    && tx.query_opt(CLAIM_IS_THE_RUNS, &proof).await?.is_some()
                {
                    release_run_claim_in(tx, &claim, Utc::now()).await?;
                }
                anyhow::Ok(())
            })
            .await
    }

    /// The child session of the run, while the run has ended.
    async fn ended_child(&self, run_id: Uuid) -> anyhow::Result<Option<(Uuid, SessionEndScope)>> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(ENDED, &[&run_id, &self.hub])
            .await?;
        row.map(|row| {
            let scope = SessionEndScope {
                machine_id: self.hub,
                project_id: row.try_get(1)?,
            };
            Ok((row.try_get(0)?, scope))
        })
        .transpose()
    }

    /// Locks the run's row while the run has ended here with this child session.
    async fn lock_ended(
        &self,
        tx: &Transaction<'_>,
        run_id: Uuid,
        session_id: Uuid,
    ) -> anyhow::Result<bool> {
        let ended = tx
            .query_opt(LOCK_ENDED, &[&run_id, &self.hub, &session_id])
            .await?;
        Ok(ended.is_some())
    }

    /// The dispatch lease and its marker are the run's own, whoever has the session now.
    async fn release_lease(&self, run_id: Uuid, session_id: Uuid) -> anyhow::Result<()> {
        self.pool
            .fenced_transaction(None, async |tx| {
                if self.lock_ended(tx, run_id, session_id).await? {
                    clear_dispatch_mutex_by_run_in(tx, run_id).await?;
                    clear_spawn_lease(tx, run_id).await?;
                }
                anyhow::Ok(())
            })
            .await
    }

    /// The sandbox is the run's own too. It is reaped outside a transaction, so nothing holds
    /// the run's row meanwhile.
    async fn reap(&self, request: SessionEndSandboxRequest) -> anyhow::Result<()> {
        let SessionEndSandboxRequest {
            session_id, run_id, ..
        } = request;
        let ended = self
            .pool
            .fenced_transaction(None, async |tx| {
                self.lock_ended(tx, run_id, session_id).await
            })
            .await?;
        if !ended {
            return Ok(());
        }
        let reaped = self.sandbox.reap(request).await?;
        self.pool
            .fenced_transaction(None, async |tx| {
                if self.lock_ended(tx, run_id, session_id).await? {
                    record_sandbox_retention(tx, run_id, &reaped.retained, reaped.violations)
                        .await?;
                }
                anyhow::Ok(())
            })
            .await
    }

    /// Clears the contested-expiry marker also of a session that had expired before: the ending
    /// is final (`src/gobby/mcp_proxy/tools/agents_termination.py:47-64`). Locks the run, the
    /// session's variables and the session, in that order.
    async fn expire_session(&self, run_id: Uuid, session_id: Uuid) -> anyhow::Result<()> {
        self.pool
            .fenced_transaction(None, async |tx| {
                if !self.lock_ended(tx, run_id, session_id).await? {
                    return Ok(());
                }
                tx.acquire_lock(&SessionVariableMutation { session_id })
                    .await?;
                let bound = tx.query_opt(LOCK_BOUND, &[&session_id, &run_id]).await?;
                if bound.is_none() {
                    return Ok(());
                }
                update_status_in(tx, session_id, "expired", None, Arc::clone(&self.sink)).await?;
                tx.execute(CLEAR_CONTESTED_EXPIRY, &[&session_id]).await?;
                anyhow::Ok(())
            })
            .await
    }
}

fn unavailable() -> EffectFailure {
    EffectFailure {
        code: "facts_unavailable".to_owned(),
        stage: None,
    }
}

impl<S: SpawnOwners + Send> BlockedRunHost for DaemonBlockedRuns<S> {
    /// Answers nothing for a run of another machine, or when any fact cannot be read or proven,
    /// so the ending does not start and the refusal stands.
    fn facts(&self, run_id: Uuid) -> BoxFut<'_, Result<BlockedRunFacts, EffectFailure>> {
        Box::pin(async move { self.read(run_id).await.map_err(|_| unavailable()) })
    }

    fn recover_claim(&self, run_id: Uuid) -> BoxFut<'_, ()> {
        Box::pin(async move {
            if self.release_claim(run_id).await.is_err() {
                tracing::warn!(%run_id, "a blocked run's task claim could not be released");
            }
        })
    }

    /// Python's order (`src/gobby/mcp_proxy/tools/agents_termination.py:24-81`). Each step proves
    /// anew that the run has ended. The step instances and the expiry need the session still
    /// bound to the run; Python takes them from a relaunched session too. A failed step is logged
    /// and the next one still runs. A run another writer parked is cleaned up like any other.
    fn clean_up(&self, run_id: Uuid, reap_sandbox: bool) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let (session_id, scope) = match self.ended_child(run_id).await {
                Ok(Some(child)) => child,
                Ok(None) => return,
                Err(_) => {
                    tracing::warn!(%run_id, "a blocked run could not be read for its cleanup");
                    return;
                }
            };
            if self.release_lease(run_id, session_id).await.is_err() {
                tracing::warn!(%run_id, "a blocked run's dispatch lease could not be released");
            }
            let releases = OwnerSessionEndReleases::for_run(
                &self.pool,
                scope,
                run_id,
                session_id,
                self.sandbox.as_ref(),
            );
            release_in_order(
                &releases,
                &[SessionEndRelease::StepInstances { session_id }],
            )
            .await;
            if self.expire_session(run_id, session_id).await.is_err() {
                tracing::warn!(%run_id, "a blocked run's session could not be expired");
            }
            let request = SessionEndSandboxRequest {
                scope,
                session_id,
                run_id,
            };
            if reap_sandbox && self.reap(request).await.is_err() {
                tracing::warn!(%run_id, "a blocked run's sandbox could not be reaped");
            }
        })
    }
}

#[cfg(test)]
#[path = "blocked_run_host/tests.rs"]
mod tests;

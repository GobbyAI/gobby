//! The daemon's side of an ending that a run's own refusals caused: what
//! [`gobby_agents::blocked_run::BlockedRunEnding`] asks before it stops the agent
//! (`src/gobby/workflows/engine/enforcement_checks.py:285-318`).
//!
//! Dormant. Nothing binds it until the native terminal host owns this machine's terminals.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, anyhow, ensure};
use gobby_agents::blocked_run::{BlockedRunFacts, BlockedRunHost};
use gobby_agents::capture::RunTerminal;
use gobby_agents::effects::EffectFailure;
use gobby_agents::ending_violation_count;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::SpawnOwners;
use serde_json::Value;
use uuid::Uuid;

use crate::hook_session_end::SessionEndSandboxReaping;
use crate::run_terminal::RunTerminals;

/// A run only this machine may stop.
const FACTS: &str = "SELECT terminal_id, resume_metadata_json -> 'sandbox' AS sandbox
    FROM agent_runs WHERE id = $1 AND machine_id = $2";

/// Python fails the run without counts, which stores its defaults over the stored ones
/// (`src/gobby/agents/capture.py:217`, `src/gobby/storage/agents/_lifecycle.py:470-518`).
const COUNTERS: [i32; 2] = [0, 0];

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
}

#[cfg(test)]
#[path = "blocked_run_host/tests.rs"]
mod tests;

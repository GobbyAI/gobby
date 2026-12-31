use std::sync::Arc;

use gobby_agents::capture::RunTerminal;
use gobby_agents::messaging::admission::DefinitionSource;
use gobby_agents::run_process::{Processes, TERM_GRACE};
use gobby_agents::runs::{completion::CompletionDelivery, store::active_children};
use gobby_agents::termination_execution::{Execution, KillMode, kill_run};
use gobby_agents::termination_requests::{KillRequest, check_kill};
use gobby_agents::unhealthy::process::SystemProcesses;
use gobby_core::postgres_pool::{Pool, RowError, TransactionError};
use gobby_pipelines::executor::BoxFuture;
use gobby_pipelines::runs::{ChildRun, RunHost};
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

pub type TerminalSpawnHold = Arc<dyn Fn(Uuid) -> BoxFuture<'static, bool> + Send + Sync>;
pub type PipelineRunTerminal = Arc<dyn Fn(Uuid, Uuid) -> Box<dyn RunTerminal> + Send + Sync>;

/// Existing agent termination services consumed by pipeline cancellation.
pub struct PipelineRunServices {
    pub definitions: Arc<dyn DefinitionSource>,
    pub terminal: PipelineRunTerminal,
    pub delivery: Arc<dyn CompletionDelivery>,
    pub sessions: StatusSink,
    pub machine_id: Uuid,
    /// Checks the current spawn owner, including locally or remotely uncertain spawns.
    /// An unreadable owner must hold the terminal.
    pub terminal_spawn_held: TerminalSpawnHold,
}

pub struct NativePipelineRunHost {
    pool: Arc<Pool>,
    services: PipelineRunServices,
}

impl NativePipelineRunHost {
    pub fn new(pool: Arc<Pool>, services: PipelineRunServices) -> Self {
        Self { pool, services }
    }
}

impl RunHost for NativePipelineRunHost {
    fn lineage(&self, session_id: Uuid) -> BoxFuture<'_, Result<Vec<Uuid>, String>> {
        Box::pin(async move {
            self.pool
                .read_snapshot(async |tx| {
                    let rows = tx
                        .query(
                            "WITH RECURSIVE lineage AS (
                                SELECT id, parent_session_id, ARRAY[id] AS path
                                FROM sessions WHERE id = $1
                                UNION ALL
                                SELECT s.id, s.parent_session_id, lineage.path || s.id
                                FROM sessions s JOIN lineage ON s.id = lineage.parent_session_id
                                WHERE NOT s.id = ANY(lineage.path)
                             )
                             SELECT id FROM lineage ORDER BY cardinality(path) DESC",
                            &[&session_id],
                        )
                        .await?;
                    rows.iter()
                        .map(|row| Ok(row.try_get(0).map_err(RowError::from)?))
                        .collect::<Result<_, TransactionError>>()
                })
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn session_machine(&self, session_id: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, String>> {
        Box::pin(async move {
            self.pool
                .read_snapshot(async |tx| {
                    let row = tx
                        .query_opt(
                            "SELECT machine_id FROM sessions WHERE id = $1",
                            &[&session_id],
                        )
                        .await?;
                    let machine = row.map(|row| row.try_get(0)).transpose();
                    machine.map_err(|error| TransactionError::from(RowError::from(error)))
                })
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn child_runs(&self, session_id: Uuid) -> BoxFuture<'_, Result<Vec<ChildRun>, String>> {
        Box::pin(async move {
            self.pool
                .read_snapshot(async |tx| active_children(tx, session_id).await)
                .await
                .map(|runs| {
                    runs.into_iter()
                        .map(|(id, machine_id)| ChildRun { id, machine_id })
                        .collect()
                })
                .map_err(|error| error.to_string())
        })
    }

    fn kill(&self, run_id: Uuid) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let services = &self.services;
            let lease = self.pool.effective_capture();
            let run = check_kill(
                &self.pool,
                services.definitions.as_ref(),
                None,
                None,
                KillRequest {
                    run_id: Some(&run_id.to_string()),
                    session_id: None,
                    signal: "TERM",
                    force: false,
                    status: Some("cancelled"),
                },
            )
            .await
            .map_err(|_| "Could not read the child agent run".to_owned())?
            .map_err(|_| "Child agent termination was refused".to_owned())?;
            if run.run.machine_id != services.machine_id {
                return Err("Child agent run belongs to another machine".to_owned());
            }
            let terminal_id = run
                .run
                .terminal_id
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| "Child agent run has an invalid terminal ID".to_owned())?
                .ok_or_else(|| "Child agent termination was refused".to_owned())?;
            let held = if (services.terminal_spawn_held)(terminal_id).await {
                std::slice::from_ref(&terminal_id)
            } else {
                &[]
            };
            if !lease.is_current() {
                lease.note_refused();
                return Err("Pipeline runtime lease is no longer active".to_owned());
            }
            let terminal = (services.terminal)(run.run.id, terminal_id);
            kill_run(
                Execution {
                    pool: &self.pool,
                    definitions: services.definitions.as_ref(),
                    terminal: terminal.as_ref(),
                    delivery: services.delivery.as_ref(),
                    sessions: &services.sessions,
                    machine_id: services.machine_id,
                    held_terminals: held,
                },
                None,
                Processes {
                    table: &SystemProcesses,
                    grace: TERM_GRACE,
                },
                None,
                &run,
                KillMode {
                    debug: false,
                    stop: true,
                },
            )
            .await
            .map_err(|_| "Could not stop the child agent run".to_owned())?
            .map_err(|_| "Child agent termination was refused".to_owned())?;
            Ok(())
        })
    }
}

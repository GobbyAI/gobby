use gobby_core::domain_error::DomainError;
use serde_json::{Value, json};
use tokio::task::Id;
use uuid::Uuid;

use crate::executions::{ExecutionStatus, StepStatus, StepUpdate};

use super::{MachineOwner, RunControl, already_ended, internal, refused, terminal};

impl RunControl {
    pub(crate) async fn cancel_bound(
        &self,
        execution_id: Uuid,
        caller: Option<&dyn MachineOwner>,
        origin: Option<Id>,
    ) -> Result<Value, DomainError> {
        // A run never holds its own turn, so it can be joined while this one is held.
        let _turn = self.turn(execution_id).await;
        let Some(execution) = self.store.get_execution(execution_id).await? else {
            return Ok(refused(format!("Execution '{execution_id}' not found")));
        };
        let retrying = execution.status == ExecutionStatus::Cancelled;
        if terminal(execution.status) && !retrying {
            return Ok(already_ended(execution.status));
        }
        let (child, agents) = match self.targets(execution_id).await {
            Ok(targets) => targets,
            Err(error) if caller.is_some() || retrying => return Err(internal(error)),
            Err(_) => (None, Vec::new()),
        };
        if retrying && child.is_none() {
            return Ok(already_ended(execution.status));
        }
        if let Some(caller) = caller
            && let Err(code) = self
                .require_owned(caller, execution.session_id, child, &agents)
                .await?
        {
            return Ok(json!({
                "success": false,
                "error": format!("Pipeline cancel refused: {code}"),
                "error_code": code,
            }));
        }
        if let Err(error) = self.store.check_run_lease() {
            return Ok(refused(error.to_string()));
        }
        if !retrying {
            // Stop writers before settling the execution. A retry only needs the cleanup.
            self.drop_run_from(execution_id, origin).await;
            // Best effort, as in Python: the execution's own status decides.
            if let Ok(steps) = self.store.get_steps_for_execution(execution_id).await {
                for step in steps {
                    if matches!(step.status, StepStatus::Running | StepStatus::Pending) {
                        let update = StepUpdate {
                            status: Some(StepStatus::Cancelled),
                            ..StepUpdate::default()
                        };
                        let _ = self.store.update_step_execution(step.id, update).await;
                    }
                }
            }
            match self
                .store
                .update_execution_status(execution_id, ExecutionStatus::Cancelled, None, None)
                .await
            {
                Ok(Some(_)) => {}
                // The run ended first. Dropping it may have cut off its notice.
                Ok(None) => {
                    self.deliver_if_ended(execution_id).await?;
                    let status = self
                        .store
                        .get_execution(execution_id)
                        .await?
                        .map_or(execution.status, |row| row.status);
                    if status != ExecutionStatus::Cancelled {
                        return Ok(already_ended(status));
                    }
                }
                Err(error) => {
                    return Ok(refused(format!(
                        "Failed to update execution status: {error}"
                    )));
                }
            }
        }

        let mut reply = json!({
            "success": true,
            "status": "cancelled",
            "execution_id": execution_id.to_string(),
            "message": format!(
                "Pipeline '{}' execution {} has been cancelled.",
                execution.pipeline_name,
                &execution_id.to_string()[..8]
            ),
        });
        self.sweep_cancelled(execution_id, child, caller, &mut reply)
            .await?;
        Ok(reply)
    }

    async fn sweep_cancelled(
        &self,
        execution_id: Uuid,
        initial_session: Option<Uuid>,
        caller: Option<&dyn MachineOwner>,
        reply: &mut Value,
    ) -> Result<(), DomainError> {
        // The run may have registered its session or a child during its last poll.
        let active_session = match self.child_session(execution_id).await {
            Ok(session) => session,
            Err(error) => {
                tracing::warn!(%execution_id, %error, "could not resolve cancelled pipeline session");
                reply["session_left_open"] = json!(true);
                return Ok(());
            }
        };
        let Some(session) = active_session.or(initial_session) else {
            return Ok(());
        };
        let agents = match self.host.child_runs(session).await {
            Ok(agents) => agents,
            Err(error) => {
                tracing::warn!(%execution_id, %error, "could not enumerate cancelled pipeline children");
                reply["session_left_open"] = json!(true);
                return Ok(());
            }
        };
        let mut not_owned = 0_usize;
        let mut ownership_unknown = 0_usize;
        let mut not_killed = Vec::new();
        for agent in agents {
            if let Some(caller) = caller {
                match caller.require_owned(agent.machine_id).await {
                    Ok(()) => {}
                    Err("machine_not_owned") => {
                        not_owned += 1;
                        continue;
                    }
                    Err(_) => {
                        ownership_unknown += 1;
                        continue;
                    }
                }
            }
            self.store.check_run_lease()?;
            if self.host.kill(agent.id).await.is_err() {
                not_killed.push(agent.id.to_string());
            }
        }
        let cleanup_pending = not_owned > 0 || ownership_unknown > 0 || !not_killed.is_empty();
        if not_owned > 0 {
            reply["agents_not_owned"] = json!(not_owned);
        }
        if ownership_unknown > 0 {
            reply["agents_ownership_unknown"] = json!(ownership_unknown);
        }
        if !not_killed.is_empty() {
            reply["agents_not_killed"] = json!(not_killed);
        }
        // Keep the active session discoverable so the next cancel can retry unfinished work.
        let Some(session) = active_session else {
            return Ok(());
        };
        if cleanup_pending {
            reply["session_left_open"] = json!(true);
            return Ok(());
        }
        if let Some(caller) = caller
            && let Err(code) = self.require_session_owner(caller, session).await
        {
            reply["session_left_open"] = json!(true);
            if code != "machine_not_owned" {
                reply["session_ownership_unknown"] = json!(true);
            }
            return Ok(());
        }
        self.store.check_run_lease()?;
        if self.sessions.close(session).await.is_err() {
            reply["session_left_open"] = json!(true);
        }
        Ok(())
    }

    async fn require_session_owner(
        &self,
        caller: &dyn MachineOwner,
        session: Uuid,
    ) -> Result<(), &'static str> {
        let machine = self
            .host
            .session_machine(session)
            .await
            .map_err(|_| "machine_lookup_failed")?
            .ok_or("machine_not_found")?;
        caller.require_owned(machine).await
    }

    pub(super) async fn drop_run_from(&self, execution_id: Uuid, origin: Option<Id>) {
        let run = super::lock(&self.active).get(&execution_id).cloned();
        if let Some(run) = run.filter(|run| Some(run.task.id()) != origin) {
            run.task.abort();
            run.gone().await;
        }
    }
}

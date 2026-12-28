//! Restart claims through the same controller as ordinary runs and decisions.

use chrono::{DateTime, Utc};

use crate::executions::launch_scope;

use super::*;

impl RunControl {
    /// Reconcile runs that started before this process and replay durable completions.
    pub async fn recover_previous_runs(&self, cutoff: DateTime<Utc>) -> Result<(), DomainError> {
        self.run_lease()?.scope(async {
            for id in self.store.stale_recovery_candidates(cutoff).await? {
                self.store.check_run_lease()?;
                if let Err(error) = self.recover(id, cutoff, false).await {
                    self.store.check_run_lease()?;
                    tracing::warn!(target: "gobby.workflows", execution_id = %id,
                        error_class = error.class().as_str(), "could not reconcile stale pipeline");
                }
            }
            for id in self.store.recovery_completion_candidates(cutoff).await? {
                self.store.check_run_lease()?;
                if let Err(error) = self.deliver_if_ended(id).await {
                    self.store.check_run_lease()?;
                    tracing::warn!(target: "gobby.workflows", execution_id = %id,
                        error_class = error.class().as_str(), "could not recover pipeline completion");
                }
            }
            self.store.check_run_lease()
        }).await
    }

    /// Find consumed approvals left by a previous daemon lifetime.
    pub async fn approval_recovery_candidates(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<Uuid>, DomainError> {
        self.run_lease()?
            .scope(self.store.approval_recovery_candidates(cutoff))
            .await
    }

    /// Resume a consumed approval only while its durable step is still undispatched.
    pub async fn recover_approved(
        &self,
        id: Uuid,
        cutoff: DateTime<Utc>,
    ) -> Result<bool, DomainError> {
        self.run_lease()?
            .scope(self.recover(id, cutoff, true))
            .await
    }

    async fn recover(
        &self,
        id: Uuid,
        cutoff: DateTime<Utc>,
        approval: bool,
    ) -> Result<bool, DomainError> {
        let _turn = self.turn(id).await;
        if self.is_active(id) {
            return Ok(false);
        }
        let Some(execution) = self.store.get_execution(id).await? else {
            return Ok(false);
        };
        if execution.created_at >= cutoff || execution.updated_at >= cutoff {
            return Ok(false);
        }
        let eligible = match execution.status {
            ExecutionStatus::Running => true,
            ExecutionStatus::WaitingApproval => approval,
            ExecutionStatus::Pending if !approval => {
                self.store
                    .settle_stale_run(&execution, cutoff, false)
                    .await?;
                return Ok(false);
            }
            _ => false,
        };
        if !eligible {
            return Ok(false);
        }
        let live = self
            .loader
            .load_pipeline(&execution.pipeline_name, execution.project_id)
            .await;
        if live.is_err() && !approval {
            tracing::warn!(target: "gobby.workflows", execution_id = %id,
                "could not load pipeline definition for restart");
        }
        let can_resume = live.ok().flatten().is_some_and(|live| {
            live.is_object()
                && live["enabled"] != false
                && (approval || live["resume_on_restart"] == true)
        });
        if !can_resume {
            if approval {
                return Err(recovery_refused());
            }
            self.store
                .settle_stale_run(&execution, cutoff, false)
                .await?;
            return Ok(false);
        }
        let Some(pipeline) = execution
            .definition_json
            .clone()
            .filter(Value::is_object)
            .and_then(|snapshot| model::normalize(snapshot).ok())
        else {
            if approval {
                return Err(recovery_refused());
            }
            self.store
                .settle_stale_run(&execution, cutoff, true)
                .await?;
            return Ok(false);
        };
        let launcher = match self
            .store
            .claim_recovery(&execution, cutoff, approval)
            .await
        {
            Ok(Some(launcher)) => launcher,
            Ok(None) => return Ok(false),
            Err(error) if !approval && launch_scope::is_unavailable(&error) => {
                tracing::warn!(target: "gobby.workflows", execution_id = %id,
                    "pipeline launch scope unavailable for restart");
                self.store
                    .settle_stale_run(&execution, cutoff, false)
                    .await?;
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let inputs = match execution.inputs_json {
            Some(Value::Object(inputs)) => inputs,
            _ => Map::new(),
        };
        self.store.check_run_lease()?;
        let mut request = ExecuteRequest::new(pipeline, inputs, execution.project_id, launcher);
        request.session_id = execution.session_id;
        self.execute(id, request, None);
        Ok(true)
    }
}

fn recovery_refused() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Pipeline recovery is unavailable",
    )
}

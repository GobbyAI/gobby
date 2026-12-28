//! Restart claims through the same controller as ordinary runs and decisions.

use chrono::{DateTime, Utc};

use super::*;

impl RunControl {
    /// Reconcile runs that started before this process and replay durable completions.
    pub async fn recover_previous_runs(&self, cutoff: DateTime<Utc>) -> Result<(), DomainError> {
        self.run_lease()?.scope(async {
            for id in self.store.stale_recovery_candidates(cutoff).await? {
                self.store.check_run_lease()?;
                if let Err(error) = self.reconcile_stale_run(id, cutoff).await {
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

    async fn reconcile_stale_run(
        &self,
        id: Uuid,
        cutoff: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if self.recover(id, cutoff, false).await? {
            return Ok(());
        }
        let _turn = self.turn(id).await;
        if !self.is_active(id)
            && let Some(execution) = self.store.get_execution(id).await?
        {
            self.store
                .interrupt_recovery_run(&execution, cutoff)
                .await?;
        }
        Ok(())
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
        if execution.created_at >= cutoff
            || execution.updated_at >= cutoff
            || !(execution.status == ExecutionStatus::Running
                || approval && execution.status == ExecutionStatus::WaitingApproval)
        {
            return Ok(false);
        }
        let live = self
            .loader
            .load_pipeline(&execution.pipeline_name, execution.project_id)
            .await
            .map_err(|_| recovery_refused())?;
        let Some(live) = live.filter(|live| live["enabled"] != false) else {
            return if approval {
                Err(recovery_refused())
            } else {
                Ok(false)
            };
        };
        if !approval && live["resume_on_restart"] != true {
            return Ok(false);
        }
        let pipeline = execution
            .definition_json
            .clone()
            .filter(Value::is_object)
            .and_then(|snapshot| model::normalize(snapshot).ok())
            .ok_or_else(recovery_refused)?;
        let Some(launcher) = self
            .store
            .claim_recovery(&execution, cutoff, approval)
            .await?
        else {
            return Ok(false);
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

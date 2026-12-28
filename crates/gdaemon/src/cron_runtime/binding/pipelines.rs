use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use gobby_cron::executor::{ActionResult, action_timeout};
use gobby_cron::model::RunStatus;
use gobby_cron::runs::PipelineOccurrence;
use gobby_cron::scheduler::{ClaimedRun, RunOutcome};
use gobby_pipelines::runs::{RunControl, RunStartError};
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

use super::{CronLease, CronSettings, Tries};

impl CronLease {
    pub(super) async fn dispatch_pipeline(
        &self,
        control: &RunControl,
        run_id: Uuid,
        claim: &ClaimedRun,
        settings: &CronSettings,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        let occurrence = Arc::new(PipelineOccurrence::new(claim)?);
        let action = &claim.job.action_config;
        let budget = match action_timeout(action.get("timeout_seconds"), settings.running_timeout) {
            Ok(budget) => budget,
            Err(error) => {
                self.complete(run_id, RunOutcome::Failed(error.to_string()))
                    .await?;
                return Ok(());
            }
        };
        match action.get("overlap_policy") {
            Some(Value::String(policy)) if policy == "allow" => {}
            value if value.is_none() || value.and_then(Value::as_str) == Some("skip_if_active") => {
                if let Some((id, status)) = occurrence.active_child(&self.binding.pool).await? {
                    self.complete(
                        run_id,
                        skipped(format!(
                            "Skipped: active child pipeline_execution {id} is {status}"
                        )),
                    )
                    .await?;
                    return Ok(());
                }
            }
            _ => {
                self.complete(run_id, RunOutcome::Failed(format!(
                    "Invalid overlap_policy for cron job {}: expected 'skip_if_active' or 'allow'",
                    occurrence.job_id
                ))).await?;
                return Ok(());
            }
        }
        let (name, inputs) = match pipeline_inputs(action) {
            Ok(input) => input,
            Err(error) => {
                self.complete(run_id, RunOutcome::Failed(error.to_string()))
                    .await?;
                return Ok(());
            }
        };
        self.require_authority()?;
        if *stop.borrow() {
            return Ok(());
        }
        let link = Arc::clone(&occurrence);
        let external_id = format!("cron-{}-{}-{name}", occurrence.job_id, occurrence.run_id);
        let mut started = match control
            .launch_scheduled(
                name.to_owned(),
                inputs,
                occurrence.project_id,
                external_id,
                Box::new(move |tx, execution| {
                    Box::pin(async move { link.link(tx, execution, Utc::now()).await })
                }),
            )
            .await
        {
            Ok(started) => started,
            Err(RunStartError::Disabled(name)) => {
                self.complete(
                    run_id,
                    skipped(format!("Skipped: pipeline '{name}' is disabled")),
                )
                .await?;
                return Ok(());
            }
            Err(error) => {
                // If the link already committed, the occurrence is no longer running and
                // the ordinary scheduler finish cannot replace it or start a second child.
                self.complete(run_id, RunOutcome::Failed(error.to_string()))
                    .await?;
                return Ok(());
            }
        };
        let execution_id = started.execution_id();
        if self.require_authority().is_ok() {
            (self.binding.emit)(run_id).await;
        }
        tokio::select! {
            biased;
            () = async { let _ = stop.wait_for(|stopping| *stopping).await; } => {
                control.stop_scheduled(&started).await;
                return Ok(());
            }
            result = control.wait_scheduled(&mut started) => {
                if let Err(gobby_pipelines::executor::ExecError::ApprovalRequired(_)) = result {
                    return Ok(());
                }
            }
            _ = tokio::time::sleep(budget) => {
                self.require_authority()?;
                let error = format!("pipeline cron action timed out after {}s", budget.as_secs_f64());
                control.timeout_scheduled(&started, &error).await?;
            }
        }

        let ended = Utc::now();
        let mut attempts = Tries::new("native cron pipeline completion", Some(run_id));
        loop {
            self.require_authority()?;
            if self.stop.is_requested() {
                return Ok(());
            }
            match occurrence
                .settle(&self.binding.pool, execution_id, ended)
                .await
            {
                Ok(committed) => {
                    attempts.stored();
                    if committed {
                        (self.binding.emit)(run_id).await;
                    }
                    return Ok(());
                }
                Err(error) => {
                    if !attempts.again(&self.stop, &error).await {
                        attempts.ended(&error);
                        return Err(error.into());
                    }
                }
            }
        }
    }
}

fn pipeline_inputs(action: &Map<String, Value>) -> Result<(&str, Map<String, Value>)> {
    let name = action
        .get("pipeline_name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .context("pipeline action requires 'pipeline_name' in action_config")?;
    let inputs = match action.get("inputs") {
        None => Map::new(),
        Some(Value::Object(inputs)) => inputs.clone(),
        Some(_) => bail!("action_config.inputs must be an object"),
    };
    Ok((name, inputs))
}

fn skipped(output: String) -> RunOutcome {
    RunOutcome::Action(ActionResult {
        status: RunStatus::Skipped,
        output: Some(output),
        error: None,
    })
}

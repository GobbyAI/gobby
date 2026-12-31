//! The run log lines of a compile, as Python writes them.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_plans::expansion::ManifestRefusal;
use gobby_plans::expansion_runs::{self, ExpansionStatus};
use serde_json::{Value, json};
use uuid::Uuid;

use super::publication::lock_run;

const DETECTED: &str = "Detected Plan-Coverage Contract plan; compiling deterministically";

/// The lines of a published plan file; `spec` is the compiled spec unless the run already ended.
pub(super) async fn published(
    tx: &Transaction<'_>,
    run_id: Uuid,
    plan_file: &Path,
    spec: Option<&Value>,
) -> Result<(), TransactionError> {
    expansion_runs::append_log(
        tx,
        run_id,
        "info",
        "Synthesized missing Plan-Coverage Contract manifest",
        json!({"plan_file": plan_file, "outcome": "fresh"}),
    )
    .await?;
    if let Some(spec) = spec {
        let extra = json!({"plan_file": plan_file});
        expansion_runs::append_log(tx, run_id, "info", DETECTED, extra).await?;
        completed(tx, run_id, spec).await?;
    }
    Ok(())
}

pub(super) async fn completed(
    tx: &Transaction<'_>,
    run_id: Uuid,
    spec: &Value,
) -> Result<(), TransactionError> {
    let count = |field: &str| spec[field].as_array().map_or(0, Vec::len);
    let extra = json!({"task_count": count("tasks"), "phase_count": count("phases")});
    expansion_runs::append_log(tx, run_id, "info", "Expansion compile completed", extra).await
}

/// Writes lines that belong to no other change of the run.
pub(super) struct RunLog {
    pub pool: Arc<Pool>,
    pub fence: FenceCapture,
    pub run_id: Uuid,
}

impl RunLog {
    pub(super) async fn detected(&self, plan_file: &Path) {
        self.write("info", DETECTED, json!({"plan_file": plan_file}))
            .await;
    }

    /// Names the lines only: the refusal's own text quotes the plan.
    pub(super) async fn refused(&self, plan_file: &Path, refusal: &ManifestRefusal) {
        let lines: Vec<_> = refusal
            .lines
            .iter()
            .map(|line| format!("line {line}"))
            .collect();
        let known = if lines.is_empty() { "" } else { ": " };
        let error = format!(
            "Plan file is not contract-conforming{known}{}; run validate_plan_file for the details",
            lines.join(", ")
        );
        self.write(
            "error",
            "Plan file did not parse as Plan-Coverage Contract",
            json!({"plan_file": plan_file, "error": error}),
        )
        .await;
    }

    /// Only a running run under the captured fence gets the line. A line that cannot be written
    /// does not change the compile's own result.
    async fn write(&self, level: &str, message: &str, extra: Value) {
        let work = self
            .pool
            .fenced_transaction(None, async |tx| -> Result<()> {
                let run = lock_run(tx, self.run_id).await?;
                if run.status == ExpansionStatus::Running {
                    expansion_runs::append_log(tx, self.run_id, level, message, extra).await?;
                }
                Ok(())
            });
        if self.fence.clone().scope(work).await.is_err() {
            tracing::warn!(run_id = %self.run_id, "Expansion run log line was not written");
        }
    }
}

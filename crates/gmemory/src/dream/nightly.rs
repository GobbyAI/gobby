use serde_json::{Value, json};

use super::{DreamRun, DreamServiceError, DreamStoreError, DreamSweepConfig};

// Allow the final admitted work unit and its durable finalization to finish.
const FINALIZE_GRACE_SECONDS: f64 = 300.0;

#[derive(Debug, thiserror::Error)]
pub enum NightlyDreamError {
    #[error("nightly memory dream requires a bounded admission window")]
    Unbounded,
    #[error(transparent)]
    Admission(#[from] DreamServiceError),
    #[error(transparent)]
    Store(#[from] DreamStoreError),
    #[error("the nightly memory dream was stopped")]
    Stopped,
    #[error("{0}")]
    Failed(String),
}

pub(super) fn action_config(config: &DreamSweepConfig) -> Result<Value, NightlyDreamError> {
    let window = config.max_runtime.ok_or(NightlyDreamError::Unbounded)?;
    let timeout =
        window.as_secs_f64() + config.work_unit_timeout.as_secs_f64() + FINALIZE_GRACE_SECONDS;
    Ok(json!({
        "handler": "memory.dream",
        "timeout_seconds": timeout,
        "restart_protected": true,
    }))
}

pub(super) fn outcome(run: &DreamRun) -> Result<String, NightlyDreamError> {
    let summary = run.summary.as_ref().unwrap_or(&Value::Null);
    let count = |key: &str| summary[key].as_u64().unwrap_or_default();
    let stop = text(summary, "stop_reason").unwrap_or("drained");
    let failed = count("failed");
    let mut tail = String::new();
    if failed > 0 {
        tail.push_str(&format!(", {failed} failed"));
    }
    if stop != "drained" {
        tail.push_str(&format!(", stopped: {stop}"));
    }
    let mut output = format!(
        "memory dream: {} target(s), {} mutation(s) total{tail}; {} noops, {} skipped, {} errors",
        count("completed"),
        count("mutations"),
        count("noops"),
        count("skipped"),
        count("errors"),
    );
    if let Some(scopes) = summary["runs"].as_array() {
        for scope in scopes {
            let name = text(scope, "project_id").unwrap_or("global");
            let status = text(scope, "status").unwrap_or("failed");
            let decisions = &scope["decision_summary"];
            let narrative = text(decisions, "narrative").unwrap_or("No narrative recorded.");
            output.push_str(&format!("\n{name} ({status}): {narrative}"));
            if let Some(error) = text(scope, "error") {
                output.push_str(" Error: ");
                output.push_str(error);
            }
            if let Some(path) = text(decisions, "report_path") {
                output.push_str(" Report: ");
                output.push_str(path);
            }
        }
    }
    if matches!(run.status.as_str(), "completed" | "partial") {
        Ok(output)
    } else {
        Err(NightlyDreamError::Failed(output))
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|text| !text.is_empty())
}

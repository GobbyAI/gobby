//! Submit a graph rebuild and optionally follow its daemon job.

use std::fmt::Write;
use std::time::{Duration, Instant};

use reqwest::Method;
use serde_json::Value;

use crate::command::operator::{escape_terminal_text, OperatorClient, OperatorOutput};

use super::{failure, number, progress, request, SHORT};

pub(super) async fn run(
    client: &OperatorClient,
    mut query: Vec<(&str, &str)>,
    project_ref: Option<&str>,
    wait: bool,
    timeout: i64,
) -> Result<OperatorOutput, OperatorOutput> {
    query.insert(0, ("background", "true"));
    let data = request(
        client,
        Method::POST,
        &["graph", "rebuild"],
        &query,
        SHORT,
        Some("Rebuild failed"),
    )
    .await?;
    let job = data["job_id"]
        .as_str()
        .filter(|job| !job.is_empty())
        .ok_or_else(|| failure("Invalid rebuild response: missing job_id"))?;
    let shown = escape_terminal_text(job);
    let state = if data["already_running"] == true {
        "Knowledge graph rebuild already running"
    } else {
        "Started knowledge graph rebuild"
    };
    progress(&format!("{state} (job {shown}).\n"));

    if !wait {
        let mut command = "gobby memory rebuild-graph --wait".to_owned();
        if let Some(project) = project_ref.filter(|value| !value.is_empty()) {
            let _ = write!(command, " -p {}", escape_terminal_text(project));
        }
        return Ok(super::super::stdout(format!(
            "Use `{command}` to attach and poll progress, or check daemon logs.\n"
        )));
    }

    progress("Polling knowledge graph rebuild progress...\n");
    tokio::select! {
        result = poll(client, job, timeout) => result,
        _ = tokio::signal::ctrl_c() => Err(OperatorOutput { exit: 1, stderr: "Aborted!\n".into(), ..OperatorOutput::default() }),
    }
}

async fn poll(
    client: &OperatorClient,
    job: &str,
    timeout: i64,
) -> Result<OperatorOutput, OperatorOutput> {
    let start = Instant::now();
    let budget = Duration::from_secs(u64::try_from(timeout).unwrap_or(0));
    let mut previous = None;
    loop {
        let remaining = budget.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(failure(&format!(
                "Rebuild job {job} timed out after {timeout} seconds"
            )));
        }
        let data = request(
            client,
            Method::GET,
            &["graph", "rebuild", "status"],
            &[("job_id", job)],
            SHORT.min(remaining),
            Some("Status check failed"),
        )
        .await?;
        let total = data["memories_total"].as_i64().unwrap_or_default();
        let errors = data["errors"].as_i64().unwrap_or_default();
        let total = if total == 0 {
            "?".to_owned()
        } else {
            total.to_string()
        };
        match data["status"].as_str() {
            Some("completed") => return Ok(complete(&data, &total, errors)),
            Some("failed") => {
                let detail = data["error"]
                    .as_str()
                    .filter(|message| !message.is_empty())
                    .unwrap_or("unknown error");
                return Err(failure(&format!("Rebuild job {job} failed: {detail}")));
            }
            Some("running") => {
                let completed = number(&data["memories_completed"], "0");
                let success = number(&data["status_counts"]["success"], "0");
                let noop = number(&data["status_counts"]["noop_no_entities"], "0");
                let line = format!("  progress: {completed}/{total} (success={success}, noop={noop}, errors={errors})\n");
                if previous.as_ref() != Some(&line) {
                    progress(&line);
                    previous = Some(line);
                }
            }
            _ => previous = None,
        }
        tokio::time::sleep(Duration::from_secs(3).min(budget.saturating_sub(start.elapsed())))
            .await;
    }
}

fn complete(data: &Value, total: &str, errors: i64) -> OperatorOutput {
    let mut output = format!(
        "Done: {}/{} memories extracted, {errors} errors\n",
        number(&data["result"]["memories_extracted"], "?"),
        number(&data["result"]["memories_processed"], total),
    );
    for failed in data["failed_memories"].as_array().into_iter().flatten() {
        let id = failed["memory_id"].as_str().unwrap_or("?");
        let status = failed["status"].as_str().unwrap_or("unknown");
        let error = failed["errors"][0].as_str().unwrap_or("unknown error");
        let _ = writeln!(
            output,
            "  failure: {} ({}) {}",
            escape_terminal_text(id),
            escape_terminal_text(status),
            escape_terminal_text(error)
        );
    }
    super::super::stdout(output)
}

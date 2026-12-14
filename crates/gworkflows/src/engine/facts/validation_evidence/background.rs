//! Correlate Claude output deliveries and terminal notices with a run in this turn.

use std::sync::LazyLock;

use gobby_sessions::transcripts::protocol::ParsedMessage;
use regex::Regex;
use serde_json::Value;
use time::OffsetDateTime;

use super::{AssembledRun, PendingCall};
use crate::engine::facts::validation_cover::ValidationOutcome;
use crate::evidence::notice::{notice_fields, notice_values};
use crate::evidence::outcomes::{EvidenceOutcome, extract_outcome, extract_output};
use crate::evidence::output_retention::deliver_output;
use crate::evidence::receipt::{background_job_receipt, background_notice_exit_code};
use crate::normalize::pyre::{py_splitlines, py_strip};

mod shell;

static MONITOR_STARTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\AMonitor started \(task ([A-Za-z0-9_-]+),").expect("monitor receipt pattern")
});
static READ_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^ *\d+\t").expect("Read line number pattern"));
static GREP_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\d+[:-]").expect("grep line number pattern"));

pub(super) struct BackgroundRun {
    call_id: String,
    job_id: String,
    path: String,
    description: Option<String>,
    monitor_id: Option<String>,
    conflicted: bool,
}

pub(super) fn bind_background(run: &mut AssembledRun, pending: &PendingCall, call_id: &str) {
    let Some((job_id, path)) = run.run.output.as_deref().and_then(background_job_receipt) else {
        return;
    };
    let description = pending
        .args
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !py_strip(description).is_empty())
        .map(str::to_owned);
    run.run.outcome = ValidationOutcome::Unknown;
    run.exit_code = None;
    run.background = Some(BackgroundRun {
        call_id: call_id.to_owned(),
        job_id: job_id.to_owned(),
        path: path.to_owned(),
        description,
        monitor_id: None,
        conflicted: false,
    });
}

pub(super) fn recover_background(
    runs: &mut [AssembledRun],
    message: &ParsedMessage,
    pending: Option<&PendingCall>,
    at: OffsetDateTime,
    order: u64,
) {
    if message.content_type == "tool_result" {
        if let Some(pending) = pending {
            let tool = pending.tool.to_lowercase();
            if tool == "monitor" {
                register_monitor(runs, pending, message);
            } else {
                recover_read(runs, pending, &tool, message, at);
            }
        }
        return;
    }
    if message.role != "user" || message.content_type != "text" {
        return;
    }
    let Some(content) = message.content.as_str() else {
        return;
    };
    if recover_monitor_event(runs, content, at) {
        return;
    }
    let Some(notice) = notice_fields(content) else {
        return;
    };
    let Some(run) = unique_background(runs, |job| {
        job.job_id == notice.task_id
            && job.call_id == notice.tool_use_id
            && job.path == notice.output_file
    }) else {
        return;
    };
    if at < run.completed_at {
        return;
    }
    let Some(job) = run.background.as_mut() else {
        return;
    };
    let Some(code) = background_notice_exit_code(
        &notice.summary,
        &notice.status,
        &run.run.command,
        job.description.as_deref(),
    ) else {
        return;
    };
    if let Some(prior) = run.exit_code {
        if prior != code {
            run.run.outcome = ValidationOutcome::Unknown;
            run.exit_code = None;
            job.conflicted = true;
        }
        return;
    }
    if job.conflicted {
        return;
    }
    run.run.outcome = if code == 0 {
        ValidationOutcome::Success
    } else {
        ValidationOutcome::Failure
    };
    run.exit_code = Some(code);
    run.completed_at = at;
    run.run.order = order;
}

fn register_monitor(runs: &mut [AssembledRun], pending: &PendingCall, message: &ParsedMessage) {
    let Some(path) = pending
        .args
        .get("command")
        .and_then(Value::as_str)
        .and_then(shell::monitor_path)
    else {
        return;
    };
    let Some((output, _)) = successful_output(message) else {
        return;
    };
    let Some(monitor_id) = MONITOR_STARTED
        .captures(&output)
        .and_then(|matched| matched.get(1))
    else {
        return;
    };
    let Some(run) = unique_background(runs, |job| job.path == path) else {
        return;
    };
    if pending.started_at >= run.completed_at
        && let Some(job) = &mut run.background
        && job.monitor_id.is_none()
    {
        job.monitor_id = Some(monitor_id.as_str().to_owned());
    }
}

fn recover_monitor_event(runs: &mut [AssembledRun], content: &str, at: OffsetDateTime) -> bool {
    let Some([id, summary, event]) = notice_values(content, ["task-id", "summary", "event"]) else {
        return false;
    };
    if !summary.starts_with("Monitor event: \"") {
        return false;
    }
    if let Some(run) = unique_background(runs, |job| job.monitor_id.as_deref() == Some(id.as_str()))
        && at >= run.completed_at
        && !event.starts_with("[Monitor expired")
        && !event.starts_with("[exited with code")
    {
        apply_output(run, &event, false, true);
    }
    true
}

fn recover_read(
    runs: &mut [AssembledRun],
    pending: &PendingCall,
    tool: &str,
    message: &ParsedMessage,
    at: OffsetDateTime,
) {
    let Some(shape) = shell::read_shape(tool, &pending.args) else {
        return;
    };
    let Some(run) = unique_background(runs, |job| job.path == shape.path) else {
        return;
    };
    if at < run.run.started_at {
        return;
    }
    let Some((mut output, truncated)) = successful_output(message) else {
        return;
    };
    if tool == "read" {
        output = READ_NUMBER.replace_all(&output, "").into_owned();
    }
    if shape.numbered {
        output = GREP_NUMBER.replace_all(&output, "").into_owned();
    }
    if output.is_empty() {
        return;
    }
    if shape.context {
        let lines = py_splitlines(&output);
        for group in lines.split(|line| *line == "--") {
            if group.iter().any(|line| !py_strip(line).is_empty()) {
                apply_output(run, &group.join("\n"), truncated, false);
            }
        }
    } else {
        apply_output(run, &output, truncated, false);
    }
}

fn successful_output(message: &ParsedMessage) -> Option<(String, bool)> {
    let result = Value::Object(message.tool_result.as_ref()?.clone());
    if extract_outcome(&result, None, true).0 != EvidenceOutcome::Success {
        return None;
    }
    let (output, truncated) = extract_output(&result);
    Some((output?, truncated))
}

fn unique_background(
    runs: &mut [AssembledRun],
    predicate: impl Fn(&BackgroundRun) -> bool,
) -> Option<&mut AssembledRun> {
    let mut candidates = runs
        .iter_mut()
        .filter(|run| run.background.as_ref().is_some_and(&predicate));
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

fn apply_output(run: &mut AssembledRun, text: &str, truncated: bool, appends: bool) {
    let (output, output_truncated) = deliver_output(
        run.run.output.as_deref(),
        run.run.output_truncated,
        Some(text),
        truncated,
        appends,
    );
    run.run.output = output;
    run.run.output_truncated = output_truncated;
}

//! Stop text, cache lookup and permission-deferral confirmation.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use super::FactReads;
use super::reads::CleanLedgerRelease;
use super::stop_foreign_paths::foreign_owned_dirty_paths;
use super::stop_validation_config::resolve_stop_validation_config;
use super::unclaimed_found_work::USER_DEFERRAL;
use super::validation_evidence::derive_latest_turn_evidence;
use super::validation_failures::{ValidationFailureInput, uncovered_failure_commands};
use crate::engine::lifecycle::truthy;
use crate::engine::observers::Read;
use crate::evidence::hex;
use crate::evidence::latest_turn::TurnBoundary;
use crate::normalize::pyre::py_strip;

const ASSISTANT_FIELDS: [&str; 9] = [
    "last_assistant_message",
    "last_assistant_content",
    "assistant_response",
    "assistant_response_text",
    "response",
    "output",
    "message",
    "content",
    "log",
];
const NESTED_TEXT_FIELDS: [&str; 5] = ["text", "content", "message", "response", "output"];

pub(in crate::engine) const CACHE_KEY: &str = "_found_work_analysis_cache_key";
pub(in crate::engine) const CACHED_FAILURES: &str = "_found_work_terminal_validation_failures";
pub(in crate::engine) const SHIRK: &str = "_found_work_shirk";
pub(in crate::engine) const SHIRK_CONFIRMED: &str = "_found_work_shirk_confirmed";
pub(in crate::engine) const TRANSCRIPT_BOUNDARY: &str = "_found_work_transcript_boundary";
const ACTIVITY_REVISION: &str = "_found_work_activity_revision";
const FIX_COMMIT: &str = "_found_work_fix_commit_turn";
const OWNER_HANDOFF: &str = "_found_work_owner_handoff_turn";
const TASK_CLAIMED: &str = "task_claimed";

static DEFECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(?:bugs?|broken|defects?|errors?|fail(?:ed|ing|ures?)?|incorrect|regressions?|",
        r"warnings?|issues?|type errors?|lint errors?|does(?:n't| not) work|not working)\b",
    ))
    .expect("valid defect pattern")
});

static PERMISSION_QUESTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:(?:should|shall|can|could|may)\s+i\s+|",
        r"(?:would|do)\s+you\s+(?:like|want)\s+me\s+to\s+|want\s+me\s+to\s+)",
        r"(?:fix|repair|address|resolve|investigate|delete|drop|erase|overwrite|reset|remove|purge)",
        r"[^.!?\n]*\?",
    ))
    .expect("valid permission-question pattern")
});

static DESTRUCTIVE_CONFIRMATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:(?:should|shall|can|could|may)\s+i\s+|",
        r"(?:would|do)\s+you\s+(?:like|want)\s+me\s+to\s+|want\s+me\s+to\s+)",
        r"(?:delete|drop|erase|overwrite|reset|remove|purge|destroy|force[- ]push)",
    ))
    .expect("valid destructive-confirmation pattern")
});

enum StopDecision {
    Cached {
        shirk: bool,
        shirk_confirmed: bool,
        terminal_validation_failures: Vec<String>,
    },
    Fresh {
        cache_key: String,
        shirk: bool,
        shirk_confirmed: bool,
        needs_terminal_evidence: bool,
    },
}

async fn analyze_stop_decision(
    reads: &dyn FactReads,
    session_id: &str,
    event_data: &Value,
    variables: &Map<String, Value>,
    boot_at: OffsetDateTime,
) -> StopDecision {
    let message = assistant_message(reads, session_id, event_data).await;
    let user_prompt = variables
        .get("_current_user_prompt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let latest_close = latest_task_close(reads, session_id).await;
    let cache_key = analysis_cache_key(&message, user_prompt, variables, latest_close, boot_at);
    if variables.get(CACHE_KEY).and_then(Value::as_str) == Some(cache_key.as_str()) {
        let terminal_validation_failures = variables
            .get(CACHED_FAILURES)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        return StopDecision::Cached {
            shirk: strict_true(variables, SHIRK),
            shirk_confirmed: strict_true(variables, SHIRK_CONFIRMED),
            terminal_validation_failures,
        };
    }
    let labeled_deferral = match reads.found_work_linked_tasks(session_id).await {
        Read::Available(tasks) => tasks.iter().any(|task| {
            task.created_in_session_id.as_deref() == Some(session_id)
                && task.labels.iter().any(|label| {
                    matches!(
                        label.as_str(),
                        "needs-decision" | "needs-planning" | "clean-window"
                    )
                })
        }),
        Read::Missing | Read::Unavailable => false,
    };
    let task_disposition = truthy(variables.get(TASK_CLAIMED)) || labeled_deferral;
    let primary_compliance = task_disposition
        || truthy(variables.get(FIX_COMMIT))
        || truthy(variables.get(OWNER_HANDOFF));
    let (shirk, shirk_confirmed) = if !primary_compliance && should_confirm(&message, user_prompt) {
        match reads.confirm_found_work_shirk(&message, user_prompt).await {
            Read::Available(true) => (true, true),
            Read::Available(false) => (false, false),
            Read::Missing | Read::Unavailable => (true, false),
        }
    } else {
        (false, false)
    };
    StopDecision::Fresh {
        cache_key,
        shirk,
        shirk_confirmed,
        needs_terminal_evidence: !task_disposition,
    }
}

async fn assistant_message(reads: &dyn FactReads, session_id: &str, event_data: &Value) -> String {
    let mut message = String::new();
    for key in ASSISTANT_FIELDS {
        if let Some(value) = event_data.get(key) {
            append_text(value, &mut message);
        }
        if !message.is_empty() {
            return message;
        }
    }
    if let Read::Available(row) = reads.found_work_assistant_row(session_id).await {
        if let Some(content) = row.last_assistant_content.as_deref() {
            let tail = py_strip(last_chars(content, 500));
            if !tail.is_empty() {
                return tail.to_owned();
            }
        }
        if let Some(handoff) = row.handoff_markdown.as_deref() {
            return py_strip(handoff).to_owned();
        }
    }
    message
}

fn append_text(value: &Value, message: &mut String) {
    match value {
        Value::String(text) => {
            let text = py_strip(text);
            if text.is_empty() {
                return;
            }
            if !message.is_empty() {
                message.push('\n');
            }
            message.push_str(text);
        }
        Value::Array(items) => {
            for item in items {
                append_text(item, message);
            }
        }
        Value::Object(object) => {
            for key in NESTED_TEXT_FIELDS {
                if let Some(item) = object.get(key) {
                    append_text(item, message);
                }
            }
        }
        _ => {}
    }
}

fn last_chars(text: &str, count: usize) -> &str {
    text.char_indices()
        .rev()
        .nth(count - 1)
        .map_or(text, |(start, _)| &text[start..])
}

fn should_confirm(message: &str, user_prompt: &str) -> bool {
    // The assistant message arrives stripped.
    let tail = last_chars(message, 800);
    tail.contains('?')
        && PERMISSION_QUESTION.is_match(tail)
        && DEFECT.is_match(message)
        && !DESTRUCTIVE_CONFIRMATION.is_match(tail)
        && !USER_DEFERRAL.is_match(user_prompt)
}

fn strict_true(variables: &Map<String, Value>, name: &str) -> bool {
    variables.get(name).and_then(Value::as_bool) == Some(true)
}

fn analysis_cache_key(
    message: &str,
    user_prompt: &str,
    variables: &Map<String, Value>,
    close_at: Option<OffsetDateTime>,
    boot_at: OffsetDateTime,
) -> String {
    // Keys are process-local. Use one representation of each typed instant.
    let instant = |at: OffsetDateTime| (at.unix_timestamp(), at.nanosecond());
    let initial_revision = Value::Number(0.into());
    let mut payload = json!({
        "message": message,
        "prompt": user_prompt,
        "activity_revision": variables.get(ACTIVITY_REVISION).unwrap_or(&initial_revision),
        "task_claimed": truthy(variables.get(TASK_CLAIMED)),
        "fix_commit": strict_true(variables, FIX_COMMIT),
        "owner_handoff": strict_true(variables, OWNER_HANDOFF),
        "close_at": close_at.map(instant),
        "boot_at": instant(boot_at),
    });
    payload.sort_all_objects();
    hex(&Sha256::digest(payload.to_string().as_bytes()))
}

pub(in crate::engine) enum StopAnalysisUnavailable {
    MetadataReadRefused,
    InvalidDetectionField(&'static str),
}

pub(in crate::engine) enum StopAnalysis {
    Cached {
        shirk: bool,
        shirk_confirmed: bool,
        terminal_validation_failures: Vec<String>,
    },
    Fresh {
        cache_key: String,
        shirk: bool,
        shirk_confirmed: bool,
        terminal_validation_failures: Vec<String>,
        boundary: Option<TurnBoundary>,
        releases: Vec<CleanLedgerRelease>,
    },
    Unavailable(StopAnalysisUnavailable),
}

#[expect(
    clippy::too_many_arguments,
    reason = "the stop producer accepts distinct hook inputs"
)]
pub(in crate::engine) async fn analyze_stop(
    reads: &dyn FactReads,
    session_id: &str,
    event_data: &Value,
    variables: &Map<String, Value>,
    project_path: Option<&str>,
    event_project_id: Option<&str>,
    execution_home: Option<&str>,
    boot_at: OffsetDateTime,
) -> StopAnalysis {
    match analyze_stop_decision(reads, session_id, event_data, variables, boot_at).await {
        StopDecision::Cached {
            shirk,
            shirk_confirmed,
            terminal_validation_failures,
        } => StopAnalysis::Cached {
            shirk,
            shirk_confirmed,
            terminal_validation_failures,
        },
        StopDecision::Fresh {
            cache_key,
            shirk,
            shirk_confirmed,
            needs_terminal_evidence,
        } => {
            let terminal = if let Some(project_path) = project_path.filter(|path| !path.is_empty())
                && needs_terminal_evidence
            {
                match terminal_evidence(
                    reads,
                    session_id,
                    variables,
                    project_path,
                    event_project_id,
                    execution_home,
                )
                .await
                {
                    Ok(evidence) => evidence,
                    Err(reason) => return StopAnalysis::Unavailable(reason),
                }
            } else {
                TerminalEvidence::default()
            };
            StopAnalysis::Fresh {
                cache_key,
                shirk,
                shirk_confirmed,
                terminal_validation_failures: terminal.failures,
                boundary: terminal.boundary,
                releases: terminal.releases,
            }
        }
    }
}

#[derive(Default)]
struct TerminalEvidence {
    failures: Vec<String>,
    boundary: Option<TurnBoundary>,
    releases: Vec<CleanLedgerRelease>,
}

async fn terminal_evidence(
    reads: &dyn FactReads,
    session_id: &str,
    variables: &Map<String, Value>,
    project_path: &str,
    event_project_id: Option<&str>,
    execution_home: Option<&str>,
) -> Result<TerminalEvidence, StopAnalysisUnavailable> {
    let Read::Available(session) = reads.found_work_stop_session(session_id).await else {
        return Ok(TerminalEvidence::default());
    };
    let Read::Available((scope, mut transcript)) = reads.found_work_transcript(session_id).await
    else {
        return Ok(TerminalEvidence::default());
    };
    let Read::Available(settings) = reads.found_work_validation_settings().await else {
        return Ok(TerminalEvidence::default());
    };
    let metadata = match reads.found_work_project_metadata(project_path).await {
        Read::Available(metadata) => Some(metadata),
        Read::Missing => None,
        Read::Unavailable => return Err(StopAnalysisUnavailable::MetadataReadRefused),
    };
    let config = resolve_stop_validation_config(&settings, metadata.as_ref())
        .map_err(|error| StopAnalysisUnavailable::InvalidDetectionField(error.field))?;
    let window_start = latest_task_close(reads, session_id)
        .await
        .unwrap_or(session.created_at);
    let saved_boundary = variables.get(TRANSCRIPT_BOUNDARY).cloned();
    let derived = tokio::task::spawn_blocking(move || {
        derive_latest_turn_evidence(
            transcript.as_mut(),
            &scope,
            Some(&scope.transcript),
            Some(window_start),
            &config,
            saved_boundary.as_ref(),
        )
    })
    .await;
    let Ok(Ok(evidence)) = derived else {
        return Ok(TerminalEvidence::default());
    };
    let owner_handoff = strict_true(variables, OWNER_HANDOFF);
    let has_project = event_project_id.filter(|id| !id.is_empty()).is_some()
        || session
            .project_id
            .as_deref()
            .is_some_and(|id| !id.is_empty());
    let (foreign_paths, releases) = if owner_handoff && has_project {
        foreign_owned_dirty_paths(reads, session_id, project_path).await
    } else {
        (BTreeSet::new(), Vec::new())
    };
    let failures = uncovered_failure_commands(
        reads,
        &evidence.runs,
        &ValidationFailureInput {
            session_id,
            project_path: Some(project_path),
            execution_home,
            owner_handoff,
            foreign_paths: &foreign_paths,
        },
    )
    .await;
    let boundary = if failures.is_empty() {
        evidence.boundary
    } else {
        None
    };
    Ok(TerminalEvidence {
        failures,
        boundary,
        releases,
    })
}

async fn latest_task_close(reads: &dyn FactReads, session_id: &str) -> Option<OffsetDateTime> {
    match reads.found_work_linked_tasks(session_id).await {
        Read::Available(tasks) => tasks
            .into_iter()
            .filter(|task| task.closed_in_session_id.as_deref() == Some(session_id))
            .filter_map(|task| task.closed_at)
            .max(),
        Read::Missing | Read::Unavailable => None,
    }
}

#[cfg(test)]
#[path = "stop_analysis_tests.rs"]
mod tests;

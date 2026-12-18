use std::{borrow::Cow, sync::LazyLock, time::Duration};

use chrono::{DateTime, Utc};
use gobby_agents::turn::{TurnEvidence, provider_failure::ProviderFailure};
use gobby_core::route_family::BoxFut;
use gobby_ingress::{handlers::turns::project_turn_evidence, seams::HandlerError};
use gobby_workflows::event::{
    HookEvent, HookResponse, SessionSource, TurnDisposition, WaitResolution,
};
use regex::Regex;
use serde_json::{Map, Value};
use uuid::Uuid;

const MAX_PROVIDER_ERROR_RESUMES: u64 = 3;
const PROVIDER_ERROR_RESUME_PROMPT: &str = "The previous turn stopped because of a temporary provider API error. Continue the interrupted work.";
const USAGE_LIMIT_VALVE: &str = " Automatic input stays held until a prompt is submitted in the pane or gobby-sessions release_composer is called.";
static HTTP_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:HTTP\s*)?([1-5][0-9]{2})\b").expect("valid HTTP status pattern")
});

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MirrorTargets {
    pub telegram: bool,
    pub voice: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EndTurn {
    pub queued_prompt_started_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryAttempt {
    pub session: Uuid,
    pub generation: i64,
    pub attempts: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FailureState {
    pub generation: i64,
    pub attempts: u64,
    pub terminal: bool,
    pub error_type: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FailureTransition {
    pub applied: bool,
    pub failure: Option<FailureState>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeOutcome {
    Delivered,
    SessionActive,
    ScopeChanged,
    Failed,
}

/// Host owners bound to one admitted hook delivery, or to its queued recovery.
pub trait StopPorts: Send + Sync {
    fn admitted_session(&self) -> Option<Uuid>;
    fn has_turn_lifecycle(&self) -> bool;
    fn suppress_stop_status(&self, session: Uuid) -> bool;
    fn mirror_targets(&self, session: Uuid) -> MirrorTargets;
    fn apply_stop_debug_echo(&self, response: &mut HookResponse);

    fn complete_turn<'a>(
        &'a self,
        session: Uuid,
        expected: Option<&'a str>,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn end_turn(
        &self,
        session: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, anyhow::Result<EndTurn>>;
    fn record_queued_submit(
        &self,
        session: Uuid,
        started_at: DateTime<Utc>,
    ) -> BoxFut<'_, anyhow::Result<()>>;
    fn close_composer_wait(
        &self,
        session: Uuid,
        resolution: WaitResolution,
    ) -> BoxFut<'_, anyhow::Result<()>>;
    fn retire_hook_effects(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<()>>;
    fn schedule_staged_handoff<'a>(
        &'a self,
        session: Uuid,
        event: &'a HookEvent,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn block_composer(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<()>>;
    fn record_provider_failure<'a>(
        &'a self,
        session: Uuid,
        failure: ProviderFailure<'a>,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<FailureTransition>>;
    fn schedule_recovery(
        &self,
        attempt: RecoveryAttempt,
        delay: Duration,
    ) -> BoxFut<'_, anyhow::Result<()>>;
    fn current_provider_failure(
        &self,
        session: Uuid,
    ) -> BoxFut<'_, anyhow::Result<Option<FailureState>>>;
    fn wake_provider_recovery<'a>(
        &'a self,
        attempt: RecoveryAttempt,
        error_type: &'a str,
        prompt: &'a str,
    ) -> BoxFut<'a, anyhow::Result<WakeOutcome>>;
    fn block_provider_failure(&self, attempt: RecoveryAttempt) -> BoxFut<'_, anyhow::Result<()>>;
}

pub async fn stop(
    event: &mut HookEvent,
    ports: &impl StopPorts,
) -> Result<HookResponse, HandlerError> {
    let mut response = HookResponse::default();
    if event.metadata.get("_native_subagent_binding") == Some(&Value::Bool(true)) {
        return Ok(response);
    }

    if let Some(session) = ports.admitted_session() {
        let disposition = event.lifecycle.turn_disposition;
        if disposition == TurnDisposition::Completed {
            let targets = ports.mirror_targets(session);
            if targets.telegram || targets.voice {
                let expected = event
                    .data
                    .get("last_assistant_message")
                    .and_then(Value::as_str);
                if ports.complete_turn(session, expected).await.is_err() {
                    tracing::warn!(%session, "failed to mirror completed hook turn");
                }
            }
        }
        if disposition != TurnDisposition::Unknown && !ports.suppress_stop_status(session) {
            end_turn(event, ports, session, disposition).await;
        }
        if ports.retire_hook_effects(session).await.is_err() {
            tracing::warn!(%session, "failed to retire hook effects on Stop");
        }
        if ports.schedule_staged_handoff(session, event).await.is_err() {
            tracing::warn!(%session, "failed to schedule staged handoff on Stop");
        }
    }
    ports.apply_stop_debug_echo(&mut response);
    Ok(response)
}

pub async fn interrupt(
    event: &mut HookEvent,
    ports: &impl StopPorts,
) -> Result<HookResponse, HandlerError> {
    if let Some(session) = ports.admitted_session() {
        end_turn(event, ports, session, TurnDisposition::UserInterrupted).await;
    }
    Ok(HookResponse::default())
}

async fn end_turn(
    event: &HookEvent,
    ports: &impl StopPorts,
    session: Uuid,
    disposition: TurnDisposition,
) {
    if !ports.has_turn_lifecycle() {
        return;
    }
    if let Ok(evidence) = project_turn_evidence(event) {
        match ports.end_turn(session, disposition, evidence).await {
            Ok(outcome) => {
                if disposition != TurnDisposition::UserInterrupted
                    && let Some(started_at) = outcome.queued_prompt_started_at
                    && ports
                        .record_queued_submit(session, started_at)
                        .await
                        .is_err()
                {
                    tracing::warn!(%session, "failed to record adopted composer prompt");
                }
            }
            Err(_) => tracing::warn!(%session, "failed to end hook turn lifecycle"),
        }
    } else {
        tracing::warn!(%session, "failed to project hook turn evidence");
    }

    let resolution = match disposition {
        TurnDisposition::Completed => WaitResolution::Resumed,
        TurnDisposition::UserInterrupted => WaitResolution::Abandoned,
        TurnDisposition::EndedNonUser => WaitResolution::Ambiguous,
        TurnDisposition::Unknown => return,
    };
    if ports
        .close_composer_wait(session, resolution)
        .await
        .is_err()
    {
        tracing::warn!(%session, "failed to close composer wait after hook turn");
    }
}

pub async fn stop_failure(
    event: &mut HookEvent,
    ports: &impl StopPorts,
) -> Result<HookResponse, HandlerError> {
    let response = HookResponse::default();
    let Some(session) = ports.admitted_session() else {
        return Ok(response);
    };
    if !ports.has_turn_lifecycle() {
        return Ok(response);
    }
    let failure = normalize_failure(event);
    if failure.error_type == "usage_limit" && ports.block_composer(session).await.is_err() {
        tracing::warn!(%session, "failed to hold composer after provider usage limit");
    }
    let Ok(evidence) = project_turn_evidence(event) else {
        tracing::warn!(%session, "failed to project provider failure evidence");
        return Ok(response);
    };
    let input = ProviderFailure {
        error_type: &failure.error_type,
        message: &failure.message,
        retryable: failure.retryable,
        max_resumes: MAX_PROVIDER_ERROR_RESUMES,
    };
    let transition = match ports
        .record_provider_failure(session, input, evidence)
        .await
    {
        Ok(transition) => transition,
        Err(_) => {
            tracing::warn!(%session, "failed to record provider failure");
            return Ok(response);
        }
    };
    let Some(state) = transition.failure else {
        return Ok(response);
    };
    if !transition.applied || !failure.retryable {
        return Ok(response);
    }
    let seconds = match state.attempts {
        1 => 1,
        2 => 2,
        3 => 4,
        _ => return Ok(response),
    };
    let attempt = RecoveryAttempt {
        session,
        generation: state.generation,
        attempts: state.attempts,
    };
    if ports
        .schedule_recovery(attempt, Duration::from_secs(seconds))
        .await
        .is_err()
    {
        tracing::warn!(%session, attempts = attempt.attempts, "failed to schedule provider recovery");
        block_provider_failure(ports, attempt).await;
    }
    Ok(response)
}

pub async fn resume_provider_failure(
    attempt: RecoveryAttempt,
    ports: &impl StopPorts,
) -> Result<(), HandlerError> {
    if ports.admitted_session() != Some(attempt.session) || !ports.has_turn_lifecycle() {
        return Ok(());
    }
    let state = match ports.current_provider_failure(attempt.session).await {
        Ok(state) => state,
        Err(_) => {
            tracing::warn!(session = %attempt.session, "failed to reload scheduled provider failure");
            return Ok(());
        }
    };
    let Some(state) = state else {
        return Ok(());
    };
    if !state.terminal
        || state.generation != attempt.generation
        || state.attempts != attempt.attempts
    {
        return Ok(());
    }
    let wake = ports
        .wake_provider_recovery(attempt, &state.error_type, PROVIDER_ERROR_RESUME_PROMPT)
        .await;
    if !matches!(
        wake,
        Ok(WakeOutcome::Delivered | WakeOutcome::SessionActive | WakeOutcome::ScopeChanged)
    ) {
        block_provider_failure(ports, attempt).await;
    }
    Ok(())
}

async fn block_provider_failure(ports: &impl StopPorts, attempt: RecoveryAttempt) {
    if ports.block_provider_failure(attempt).await.is_err() {
        tracing::warn!(
            session = %attempt.session,
            attempts = attempt.attempts,
            "failed to raise attention for provider failure"
        );
    }
}

struct NormalizedFailure {
    error_type: String,
    message: String,
    retryable: bool,
}

fn normalize_failure(event: &HookEvent) -> NormalizedFailure {
    let details = event.data.get("error_details");
    let structured = details.and_then(Value::as_object);
    let raw_type = event.data.get("error").and_then(Value::as_str);
    let raw_type = if raw_type.is_none_or(|value| value.trim().is_empty())
        && let Some(details) = structured
    {
        failure_type(details)
    } else {
        raw_type
    };
    let mut error_type = normalize_words(raw_type.unwrap_or("unknown"), 80);
    let rendered = if let Some(details) = structured {
        match details.get("message").and_then(nonblank_text) {
            Some(message) => Cow::Borrowed(message),
            None => Cow::Owned(format!("Provider error: {}", error_type.replace('_', " "))),
        }
    } else {
        Cow::Borrowed(
            event
                .data
                .get("last_assistant_message")
                .and_then(nonblank_text)
                .or_else(|| details.and_then(nonblank_text))
                .unwrap_or(&error_type),
        )
    };
    let mut message = normalize_words(&rendered, 240);
    let detail_text = details.and_then(Value::as_str).unwrap_or_default();
    let diagnostic = format!("{error_type} {rendered} {detail_text}").to_lowercase();
    if event.source == SessionSource::Claude
        && (error_type == "rate_limit" || diagnostic.contains("usage_limit_reached"))
    {
        let end = message
            .char_indices()
            .nth(240 - USAGE_LIMIT_VALVE.chars().count())
            .map_or(message.len(), |(index, _)| index);
        message.truncate(end);
        message.push_str(USAGE_LIMIT_VALVE);
        return NormalizedFailure {
            error_type: "usage_limit".into(),
            message,
            retryable: false,
        };
    }

    let mut terminal = [
        "authentication",
        "unauthorized",
        "billing",
        "invalid_request",
    ]
    .iter()
    .any(|&marker| diagnostic.contains(marker));
    let mut inferred_retryable = [
        "server_error",
        "internal server error",
        "overloaded",
        "rate_limit",
        "rate limit",
    ]
    .iter()
    .any(|&marker| diagnostic.contains(marker));
    for status in HTTP_STATUS
        .captures_iter(&diagnostic)
        .filter_map(|capture| capture[1].parse::<u16>().ok())
    {
        terminal |= matches!(status, 400 | 401 | 402 | 403 | 404 | 422);
        inferred_retryable |= matches!(status, 429 | 500..=599);
    }
    let retryable = !terminal
        && structured
            .and_then(|details| details.get("retryable"))
            .and_then(Value::as_bool)
            .unwrap_or(inferred_retryable);
    if error_type.is_empty() {
        error_type = "unknown".into();
    }
    NormalizedFailure {
        error_type,
        message,
        retryable,
    }
}

fn failure_type(details: &Map<String, Value>) -> Option<&str> {
    let code = details.get("code");
    let code_is_empty = match code {
        None | Some(Value::Null | Value::Bool(false)) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Number(number)) => number.as_f64() == Some(0.0),
        Some(Value::Array(values)) => values.is_empty(),
        Some(Value::Object(values)) => values.is_empty(),
        Some(Value::Bool(true)) => false,
    };
    if code_is_empty {
        details.get("type").and_then(Value::as_str)
    } else {
        code.and_then(Value::as_str)
    }
}

fn nonblank_text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

fn normalize_words(value: &str, limit: usize) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

#[cfg(test)]
#[path = "stop/tests.rs"]
mod tests;

use std::{sync::Arc, time::Duration};

use gobby_ai::llm::generation::{GenerationError, TextGenerationRequest, TextGenerationService};
use gobby_core::family::ConfigEpoch;
use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::observers::Read;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::time::{Instant, timeout_at};

use super::HookFactReads;

/// The most one confirmation may take, whatever the setting (`found_work_confirm.py:76`).
const MAX_CONFIRMATION_SECONDS: f64 = 8.0;
const SYSTEM_PROMPT: &str = "You classify one coding-agent stop attempt against the found-work ladder.
Return block=true only when the assistant describes an actionable defect it could address and
ends by asking the user for permission instead of following the supplied Found Work ladder.
Return block=false for destructive-action confirmations, user-reserved decisions, explicit user
deferral instructions, assessment-only deliverables, or enhancement ideas with nothing broken.
Use only the supplied text and evidence. Return a JSON object with a boolean block and a string reason.";

type ConfirmationOutput = Result<Map<String, Value>, GenerationError>;

#[cfg(test)]
pub(super) type StopConfirmation =
    dyn for<'a> Fn(&'a str, &'a str, Duration) -> BoxFut<'a, ConfirmationOutput> + Send + Sync;

/// The isolated generation service that serve lends to the Stop confirmation.
pub struct StopConfirmationModel(pub Arc<TextGenerationService>);

/// The `gobby-tasks.validation` section (`config/tasks.py:135`, `TaskValidationConfig`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct StopConfirmationSettings {
    pub enabled: bool,
    pub profile: String,
    /// Each entry is a candidate label string or a `{candidate, reasoning_effort}` object.
    pub candidates: Vec<Value>,
    pub confirmation_timeout_seconds: f64,
}

impl Default for StopConfirmationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            profile: "feature_mid".into(),
            candidates: vec!["codex/gpt-6-luna".into(), "claude/sonnet".into()],
            confirmation_timeout_seconds: MAX_CONFIRMATION_SECONDS,
        }
    }
}

impl StopConfirmationSettings {
    /// The published settings, or `None` when Stop asks no model: nothing is published, the
    /// confirmation is disabled, or a value is invalid.
    pub(crate) fn published(config: &ConfigEpoch) -> Option<Self> {
        if config.revision == 0 {
            return None;
        }
        let section = Value::Object(config.section("gobby-tasks.validation"));
        let settings = serde_json::from_value(section)
            .ok()
            .filter(|settings: &Self| settings.confirmation_timeout_seconds > 0.0);
        if settings.is_none() {
            tracing::warn!(
                "Published gobby-tasks.validation settings are invalid; Stop asks no model"
            );
        }
        settings.filter(|settings| settings.enabled)
    }
}

/// Python's `_SHIRK_CONFIRM_SCHEMA`: exactly a boolean `block` and a string `reason`.
fn check_reply(reply: &Map<String, Value>) -> Result<(), String> {
    let block = reply.get("block").is_some_and(Value::is_boolean);
    let reason = reply.get("reason").is_some_and(Value::is_string);
    if block && reason && reply.len() == 2 {
        Ok(())
    } else {
        Err("expected exactly a boolean block and a string reason".into())
    }
}

pub(super) struct ConfiguredStopConfirmation {
    service: Arc<TextGenerationService>,
    settings: StopConfirmationSettings,
}

impl<B> HookFactReads<B> {
    /// Attach the caller's configured structured generation binding to this delivery.
    pub fn with_stop_confirmation(
        mut self,
        service: Arc<TextGenerationService>,
        settings: StopConfirmationSettings,
    ) -> Self {
        self.configured_stop_confirmation = Some(ConfiguredStopConfirmation { service, settings });
        self
    }

    pub(super) async fn read_stop_confirmation(
        &self,
        message: &str,
        user_prompt: &str,
    ) -> Read<bool> {
        let now = Instant::now();
        let deadline = Instant::from_std(self.deadline);
        if deadline <= now {
            return Read::Unavailable;
        }
        let Some(response) = self.stop_confirmation_request(message, user_prompt, deadline) else {
            return Read::Unavailable;
        };
        let Ok(Ok(output)) = timeout_at(deadline, response).await else {
            return Read::Unavailable;
        };
        output
            .get("block")
            .and_then(Value::as_bool)
            .map_or(Read::Unavailable, Read::Available)
    }

    fn stop_confirmation_request<'a>(
        &'a self,
        message: &'a str,
        user_prompt: &'a str,
        deadline: Instant,
    ) -> Option<BoxFut<'a, ConfirmationOutput>> {
        #[cfg(test)]
        if let Some(confirm) = &self.stop_confirmation {
            let now = Instant::now();
            let limit = deadline.min(now + Duration::from_secs_f64(MAX_CONFIRMATION_SECONDS));
            return Some(Box::pin(async move {
                let remaining = limit.saturating_duration_since(now);
                timeout_at(limit, confirm(message, user_prompt, remaining))
                    .await
                    .map_err(|_| GenerationError::Failed("Stop confirmation timed out".into()))?
            }));
        }
        let configured = self.configured_stop_confirmation.as_ref()?;
        Some(Box::pin(async move {
            let instruction = if user_prompt.is_empty() {
                "(unavailable)"
            } else {
                user_prompt
            };
            let settings = &configured.settings;
            let work_limit = settings
                .confirmation_timeout_seconds
                .clamp(0.0, MAX_CONFIRMATION_SECONDS);
            configured
                .service
                .generate_json_checked_before(
                    TextGenerationRequest {
                        prompt: format!(
                            "USER INSTRUCTION:\n{instruction}\n\nFINAL ASSISTANT MESSAGE:\n{message}"
                        ),
                        profile: Some(settings.profile.clone()),
                        candidates: settings.candidates.clone(),
                        system_prompt: Some(SYSTEM_PROMPT.into()),
                        caller: Some("workflows.found_work_gate".into()),
                        ..TextGenerationRequest::default()
                    },
                    deadline,
                    Duration::from_secs_f64(work_limit),
                    check_reply,
                )
                .await
        }))
    }
}

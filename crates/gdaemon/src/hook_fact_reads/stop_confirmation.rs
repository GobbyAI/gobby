use std::{sync::Arc, time::Duration};

use gobby_ai::llm::generation::{GenerationError, TextGenerationRequest, TextGenerationService};
use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::observers::Read;
use serde_json::{Map, Value};
use tokio::time::{Instant, timeout_at};

use super::HookFactReads;

const MAX_CONFIRMATION_TIME: Duration = Duration::from_secs(8);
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

pub(super) struct ConfiguredStopConfirmation {
    service: Arc<TextGenerationService>,
    provider: String,
    model: String,
}

impl<B> HookFactReads<B> {
    /// Attach the caller's configured structured generation binding to this delivery.
    pub fn with_stop_confirmation(
        mut self,
        service: Arc<TextGenerationService>,
        provider: String,
        model: String,
    ) -> Self {
        self.configured_stop_confirmation = Some(ConfiguredStopConfirmation {
            service,
            provider,
            model,
        });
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
            let limit = deadline.min(now + MAX_CONFIRMATION_TIME);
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
            configured
                .service
                .generate_json_before(
                    TextGenerationRequest {
                        prompt: format!(
                            "USER INSTRUCTION:\n{instruction}\n\nFINAL ASSISTANT MESSAGE:\n{message}"
                        ),
                        provider: Some(configured.provider.clone()),
                        model: Some(configured.model.clone()),
                        system_prompt: Some(SYSTEM_PROMPT.into()),
                        caller: Some("workflows.found_work_gate".into()),
                        ..TextGenerationRequest::default()
                    },
                    deadline,
                    MAX_CONFIRMATION_TIME,
                )
                .await
        }))
    }
}

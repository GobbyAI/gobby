//! The daemon's summary text model: Sessions' [`SummaryModel`] over the AI family's
//! text-generation service, the in-process call Python's `llm_service.call_feature` makes.
//!
//! Dormant: the daemon holds no text-generation service yet, so nothing inserts the port.
//! The AI family's activation builds the service and inserts [`summary_model_port`]'s value
//! into the family extensions.

use std::sync::Arc;

use gobby_ai::llm::{GenerationError, TextGenerationRequest, TextGenerationService};
use gobby_core::route_family::BoxFut;
use gobby_sessions::ports::{
    SummaryModel, SummaryModelFailure, SummaryModelPort, SummaryModelRequest,
};
use serde_json::Value;

/// Sessions' summary port over one text-generation service.
pub fn summary_model_port(service: Arc<TextGenerationService>) -> SummaryModelPort {
    SummaryModelPort(Arc::new(TextSummaryModel(service)))
}

struct TextSummaryModel(Arc<TextGenerationService>);

impl SummaryModel for TextSummaryModel {
    fn generate(
        &self,
        request: SummaryModelRequest,
    ) -> BoxFut<'_, Result<String, SummaryModelFailure>> {
        Box::pin(async move {
            let generation = generation_request(request);
            match self.0.generate_result(generation).await {
                Ok(result) => Ok(result.text),
                Err(error) => Err(failure(error)),
            }
        })
    }
}

/// The feature call Python makes: the `session_summary` section's profile and candidates,
/// the fixed system prompt and the caller label.
fn generation_request(request: SummaryModelRequest) -> TextGenerationRequest {
    let feature = &request.feature;
    TextGenerationRequest {
        profile: feature
            .get("profile")
            .and_then(Value::as_str)
            .map(str::to_owned),
        candidates: feature
            .get("candidates")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        system_prompt: Some(request.system_prompt),
        caller: Some(request.caller.to_owned()),
        prompt: request.prompt,
        ..TextGenerationRequest::default()
    }
}

/// A missing capability is named; every other failure's text stays in the process.
fn failure(error: GenerationError) -> SummaryModelFailure {
    match error {
        GenerationError::Unavailable(unavailable) => {
            SummaryModelFailure::Unavailable(unavailable.message())
        }
        GenerationError::Rejected(_)
        | GenerationError::ReasoningRejected(_)
        | GenerationError::Failed(_) => SummaryModelFailure::Failed,
    }
}

#[cfg(test)]
mod tests {
    use gobby_ai::llm::CapabilityUnavailable;
    use serde_json::json;

    use super::*;

    #[test]
    fn the_request_carries_the_feature_section_and_failures_keep_their_text_inside() {
        let request = generation_request(SummaryModelRequest {
            prompt: "rendered prompt".into(),
            system_prompt: "fixed system prompt".into(),
            caller: "sessions.summary",
            feature: json!({"profile": "feature_high", "candidates": ["synthetic/one"]}),
        });
        assert_eq!(
            request,
            TextGenerationRequest {
                prompt: "rendered prompt".into(),
                profile: Some("feature_high".into()),
                candidates: vec![json!("synthetic/one")],
                system_prompt: Some("fixed system prompt".into()),
                caller: Some("sessions.summary".into()),
                ..TextGenerationRequest::default()
            }
        );
        let unavailable = CapabilityUnavailable {
            provider: None,
            model: None,
            reason: None,
        };
        assert_eq!(
            failure(GenerationError::Unavailable(unavailable.clone())),
            SummaryModelFailure::Unavailable(unavailable.message())
        );
        for hidden in [
            GenerationError::Rejected("synthetic provider text".into()),
            GenerationError::ReasoningRejected("synthetic provider text".into()),
            GenerationError::Failed("synthetic provider text".into()),
        ] {
            assert_eq!(failure(hidden), SummaryModelFailure::Failed);
        }
    }
}

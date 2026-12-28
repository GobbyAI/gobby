use std::sync::Arc;

use gobby_ai::llm::{GenerationError, TextGenerationRequest, TextGenerationService};
use gobby_pipelines::executor::{BoxFuture, PromptFailure, PromptRunner};
use serde_json::Value;

/// Sends prompt steps through the daemon's text generation service.
pub struct PipelinePromptRunner(pub Arc<TextGenerationService>);

impl PromptRunner for PipelinePromptRunner {
    fn call_feature<'a>(
        &'a self,
        feature_config: &'a Value,
        prompt: &'a str,
        caller: &'a str,
    ) -> BoxFuture<'a, Result<String, PromptFailure>> {
        Box::pin(async move {
            let request = TextGenerationRequest {
                prompt: prompt.to_owned(),
                profile: feature_config["profile"]
                    .as_str()
                    .filter(|profile| !profile.is_empty())
                    .map(str::to_owned),
                candidates: feature_config["candidates"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
                candidate_timeout_seconds: feature_config["candidate_timeout_seconds"].as_f64(),
                cli_candidate_timeout_seconds: feature_config["cli_candidate_timeout_seconds"]
                    .as_f64(),
                caller: Some(caller.to_owned()),
                ..TextGenerationRequest::default()
            };
            self.0
                .generate_result(request)
                .await
                .map(|result| result.text)
                .map_err(|failure| match failure {
                    GenerationError::Unavailable(_) => {
                        PromptFailure::Handled("Text generation is unavailable".to_owned())
                    }
                    GenerationError::Rejected(_) | GenerationError::ReasoningRejected(_) => {
                        PromptFailure::Handled("Text generation request was refused".to_owned())
                    }
                    GenerationError::Failed(_) => {
                        PromptFailure::Handled("Text generation failed".to_owned())
                    }
                })
        })
    }
}

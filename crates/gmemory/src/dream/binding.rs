//! Production inputs for the dream service: the model planner and its live settings.

use std::time::Duration;

use gobby_ai::llm::{GenerationError, TextGenerationRequest};
use gobby_core::family::{ConfigEpoch, FamilyContext};
use jsonschema::{Draft, JSONSchema};
use serde_json::{Map, Value};

use super::{DreamPlanner, DreamPlannerRequest, DreamServiceConfig};
use crate::serve_handles;

/// Plans dream pages through the daemon's restricted dream-generation service.
pub struct ServiceDreamPlanner {
    context: FamilyContext,
}

impl ServiceDreamPlanner {
    /// The model profile and candidates are read from `context` on every call.
    pub fn new(context: FamilyContext) -> Self {
        Self { context }
    }
}

impl DreamPlanner for ServiceDreamPlanner {
    async fn generate(&self, request: DreamPlannerRequest) -> Result<Value, String> {
        let service = serve_handles::dream_generation(&self.context)
            .ok_or("the text generation service is unavailable")?;
        let schema = JSONSchema::options()
            .with_draft(Draft::Draft7)
            .compile(&request.schema)
            .map_err(|error| format!("the dream plan schema is invalid: {error}"))?;
        let generation = TextGenerationRequest {
            prompt: request.prompt,
            profile: Some(request.settings.profile),
            candidates: request.settings.candidates,
            max_tokens: request.max_tokens.map(u64::from),
            caller: Some(request.profile.to_owned()),
            total_timeout_seconds: Some(request.deadline.as_secs_f64()),
            ..TextGenerationRequest::default()
        };
        service
            .generate_json_checked(generation, |plan| conforms(&schema, plan))
            .await
            .map(Value::Object)
            .map_err(|error| match error {
                GenerationError::Unavailable(unavailable) => unavailable.message(),
                GenerationError::Rejected(message)
                | GenerationError::ReasoningRejected(message)
                | GenerationError::Failed(message) => message,
            })
    }
}

fn conforms(schema: &JSONSchema, plan: &Map<String, Value>) -> Result<(), String> {
    let plan = Value::Object(plan.clone());
    schema.validate(&plan).map_err(|mut errors| {
        errors
            .next()
            .map(|error| error.to_string())
            .unwrap_or_default()
    })
}

/// The `memory.dream.*` values of one epoch, read by the name after that prefix.
struct Settings<'a>(&'a Map<String, Value>);

impl<'a> Settings<'a> {
    fn get(&self, name: &str) -> Option<&'a Value> {
        self.0.get(&format!("memory.dream.{name}"))
    }

    fn text(&self, name: &str) -> Option<&'a str> {
        self.get(name)?.as_str()
    }

    fn flag(&self, name: &str, default: bool) -> bool {
        self.get(name).and_then(Value::as_bool).unwrap_or(default)
    }

    fn ratio(&self, name: &str, default: f64) -> f64 {
        self.get(name).and_then(Value::as_f64).unwrap_or(default)
    }

    fn count(&self, name: &str) -> Option<usize> {
        usize::try_from(self.get(name)?.as_u64()?).ok()
    }

    /// Python's `_positive_int`: zero and below fall back to the default.
    fn positive(&self, name: &str, default: usize) -> usize {
        self.count(name)
            .filter(|value| *value > 0)
            .unwrap_or(default)
    }

    /// Python's `_positive_float` as a duration, whole or fractional seconds.
    fn seconds(&self, name: &str, default: Duration) -> Duration {
        self.get(name)
            .and_then(Value::as_f64)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .filter(|duration| !duration.is_zero())
            .unwrap_or(default)
    }
}

impl DreamServiceConfig {
    /// Map one settings epoch's `memory.dream.*` values. Unset values keep the defaults.
    pub fn from_epoch(epoch: &ConfigEpoch) -> Self {
        let settings = Settings(&epoch.active_values);
        let mut config = Self::default();
        config.enabled = settings.flag("enabled", config.enabled);
        config.include_global_memories =
            settings.flag("include_global_memories", config.include_global_memories);
        config.reconcile_after_revert =
            settings.flag("reconcile_after_revert", config.reconcile_after_revert);

        let sweep = &mut config.sweep;
        if let Some(profile) = settings.text("profile") {
            sweep.planner.profile = profile.to_owned();
        }
        if let Some(candidates) = settings.get("candidates").and_then(Value::as_array) {
            sweep.planner.candidates.clone_from(candidates);
        }
        if let Some(hours) = settings
            .get("redream_after_hours")
            .and_then(Value::as_u64)
            .filter(|hours| *hours > 0)
        {
            sweep.redream_after = Duration::from_secs(hours.saturating_mul(3600));
        }
        sweep.batch_size = settings.positive("planner_batch_size", sweep.batch_size);
        sweep.batch_max_chars = settings.positive("planner_batch_max_chars", sweep.batch_max_chars);
        sweep.dry_run_max_candidates = settings
            .count("dry_run_max_candidates")
            .filter(|limit| *limit > 0)
            .or(sweep.dry_run_max_candidates);
        if let Some(path) = settings.text("prompt_path") {
            sweep.prompt_path = path.to_owned();
        }
        sweep.max_tokens = settings
            .count("max_tokens")
            .and_then(|tokens| u32::try_from(tokens).ok())
            .filter(|tokens| *tokens > 0)
            .or(sweep.max_tokens);
        sweep.min_action_confidence =
            settings.ratio("min_action_confidence", sweep.min_action_confidence);
        sweep.min_delete_confidence =
            settings.ratio("min_delete_confidence", sweep.min_delete_confidence);
        sweep.min_rescope_confidence =
            settings.ratio("min_rescope_confidence", sweep.min_rescope_confidence);
        sweep.related_evidence_enabled =
            settings.flag("related_evidence_enabled", sweep.related_evidence_enabled);
        sweep.evidence_top_k = settings.positive("related_evidence_top_k", sweep.evidence_top_k);
        sweep.evidence_fetch_limit =
            settings.positive("related_evidence_fetch_limit", sweep.evidence_fetch_limit);
        sweep.evidence_channel_timeout = settings.seconds(
            "evidence_channel_timeout_seconds",
            sweep.evidence_channel_timeout,
        );
        sweep.evidence_phase_timeout = settings.seconds(
            "evidence_phase_timeout_seconds",
            sweep.evidence_phase_timeout,
        );
        sweep.evidence_retry_attempts =
            settings.positive("evidence_retry_attempts", sweep.evidence_retry_attempts);
        sweep.work_unit_timeout =
            settings.seconds("work_unit_timeout_seconds", sweep.work_unit_timeout);
        sweep.max_runtime = sweep
            .max_runtime
            .map(|window| settings.seconds("max_runtime_seconds", window));
        sweep.reconcile_after_apply =
            settings.flag("reconcile_after_apply", sweep.reconcile_after_apply);
        config
    }
}

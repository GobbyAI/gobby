//! The text generation service: Python `ai/_text_generation_service.py`. One service object
//! holds the circuit breaker, so its state persists across the requests of one router.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_runtime::pystr::{format_g, repr};
use serde::de::IgnoredAny;
use serde_json::{Map, Value};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use super::adapters::codex;
use super::candidates::{self, Attempt};
use super::{adapters, cli_runner, endpoint};
use crate::AiState;
use crate::config::{AiConfigSnapshot, GenerationBudgets};
use crate::registry::{
    AdapterStyle, Capability, CapabilityBinding, CapabilityRegistry, CapabilityStatus,
};

#[cfg(test)]
#[path = "generation/tests.rs"]
mod tests;

/// `_CIRCUIT_BREAKER_FAILURE_THRESHOLD` (_text_generation_service.py:87).
const BREAKER_FAILURE_THRESHOLD: u32 = 8;
/// `_CIRCUIT_BREAKER_COOLDOWN_SECONDS` (_text_generation_service.py:88).
const BREAKER_COOLDOWN: Duration = Duration::from_secs(60);
/// `_CIRCUIT_BREAKER_MAX_KEYS` (_text_generation_service.py:89).
const BREAKER_MAX_KEYS: usize = 256;
/// `_PROMPT_ECHO_PREFIX_MIN_CHARS` (_text_generation_helpers.py:19).
const PROMPT_ECHO_PREFIX_MIN_CHARS: usize = 200;
/// `_OUTPUT_VALIDATION_ERROR_MAX_CHARS` (_text_generation_helpers.py:20).
const OUTPUT_VALIDATION_ERROR_MAX_CHARS: usize = 500;
/// The `spawn_cold_max_concurrency` default when no configuration is published yet.
const DEFAULT_SPAWN_COLD_CONCURRENCY: u64 = 3;

/// One text_generate request: Python `TextGenerationRequest` (_text_generation_contracts.py).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextGenerationRequest {
    pub prompt: String,
    pub provider: Option<String>,
    pub profile: Option<String>,
    /// Each entry is a candidate label string or a `{candidate, reasoning_effort}` object.
    pub candidates: Vec<Value>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub max_tokens: Option<u64>,
    pub reasoning_effort: Option<String>,
    pub caller: Option<String>,
    pub cwd: Option<String>,
    pub candidate_timeout_seconds: Option<f64>,
    pub cli_candidate_timeout_seconds: Option<f64>,
    pub total_timeout_seconds: Option<f64>,
    pub images: Option<Vec<String>>,
}

/// A successful generation with the binding identity that produced it.
#[derive(Clone, Debug, PartialEq)]
pub struct TextGenerationResult {
    pub text: String,
    pub provider: String,
    pub model: Option<String>,
    pub usage: Option<Map<String, Value>>,
    pub applied_reasoning_effort: Option<String>,
}

/// One adapter's output: Python `LLMTextResult`.
pub(super) struct TextResult {
    pub text: String,
    pub usage: Option<Map<String, Value>>,
}

/// Python `CapabilityUnavailableError` (ai/registry.py:61-81).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityUnavailable {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reason: Option<String>,
}

impl CapabilityUnavailable {
    /// `str(error)`: the reason with the provider and model suffixes.
    pub fn message(&self) -> String {
        let mut detail = self
            .reason
            .clone()
            .filter(|reason| !reason.is_empty())
            .unwrap_or_else(|| "No available binding for text_generate".into());
        if let Some(provider) = self.provider.as_deref().filter(|value| !value.is_empty()) {
            detail = format!("{detail} (provider={provider})");
        }
        if let Some(model) = self.model.as_deref().filter(|value| !value.is_empty()) {
            detail = format!("{detail} (model={model})");
        }
        detail
    }
}

/// A generation failure, classed the way Python's route maps exceptions
/// (servers/routes/llm.py:268-278).
#[derive(Clone, Debug, PartialEq)]
pub enum GenerationError {
    /// `CapabilityUnavailableError`: 400 with the flat capability body.
    Unavailable(CapabilityUnavailable),
    /// A `ValueError`: 400 `{"detail": message}`. Never built from provider response text.
    Rejected(String),
    /// `ReasoningEffortRejectedError`, a `ValueError` the fallback loop counts separately.
    ReasoningRejected(String),
    /// Any other failure: a masked 500. The text never leaves the process.
    Failed(String),
}

/// The kind of a valid structured reply that is not a JSON object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonReplyKind {
    Array,
    String,
    Boolean,
    Integer,
    Float,
    Null,
}

/// A structured reply with only its kind retained when it is not an object.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonGenerationOutcome {
    Object(Map<String, Value>),
    NonObject(JsonReplyKind),
    Exhausted(JsonExhaustionKind),
}

/// Body-free classification of a structured generation failure after fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JsonExhaustionKind {
    /// A conversational or instruction-only reply in place of JSON.
    NonActionable,
    /// A reply that could not be parsed as JSON.
    Malformed,
    /// Host transport failure.
    Retryable,
    /// Multiple failed candidates, outside the uniform availability or reasoning cases.
    Aggregate,
}

/// Keep the legacy error and the safe classification together through fallback.
pub(super) struct GenerationFailure {
    error: GenerationError,
    exhaustion: Option<JsonExhaustionKind>,
    admission_skipped: bool,
}

impl GenerationFailure {
    pub(super) fn classified(error: GenerationError, kind: JsonExhaustionKind) -> Self {
        Self {
            exhaustion: Some(kind),
            ..Self::from(error)
        }
    }
}

impl From<GenerationError> for GenerationFailure {
    fn from(error: GenerationError) -> Self {
        Self {
            error,
            exhaustion: None,
            admission_skipped: false,
        }
    }
}

/// A positive, representable budget in seconds.
pub(super) fn budget(seconds: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds).ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GenerationFormat {
    Text,
    Json,
}

#[derive(Clone, Copy)]
struct GenerationInput<'a> {
    request: &'a TextGenerationRequest,
    format: GenerationFormat,
    deadlines: Option<GenerationDeadlines>,
}

#[derive(Clone, Copy)]
struct GenerationDeadlines {
    cli_work: Instant,
    http_work: Instant,
    finish: Instant,
}

impl GenerationDeadlines {
    fn new(now: Instant, hook: Instant, work_limit: Duration) -> Self {
        let work = now.checked_add(work_limit).unwrap_or(hook).min(hook);
        let cleanup = cli_runner::CLEANUP_BUDGET;
        Self {
            cli_work: work.min(hook.checked_sub(cleanup).unwrap_or(now)),
            http_work: work,
            finish: work.checked_add(cleanup).unwrap_or(hook).min(hook),
        }
    }
}

pub struct TextGenerationService {
    state: Arc<AiState>,
    breaker: Mutex<Breaker>,
}

#[derive(Default)]
pub(crate) struct SpawnColdGate {
    // A single FIFO waiter observes releases and config updates at a time.
    queue: tokio::sync::Mutex<()>,
    active: Mutex<u64>,
    released: Notify,
}

struct SpawnColdPermit<'a>(&'a SpawnColdGate);

impl Drop for SpawnColdPermit<'_> {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.0.released.notify_one();
    }
}

impl TextGenerationService {
    pub fn new(state: Arc<AiState>) -> TextGenerationService {
        TextGenerationService {
            state,
            breaker: Mutex::new(Breaker::default()),
        }
    }

    pub(super) fn state(&self) -> &AiState {
        &self.state
    }

    async fn acquire_spawn_cold(&self) -> SpawnColdPermit<'_> {
        let gate = &self.state.spawn_cold;
        let _turn = gate.queue.lock().await;
        let mut config = self.state.config_updates();
        loop {
            {
                let snapshot = config.borrow_and_update();
                let limit = snapshot
                    .as_ref()
                    .map_or(DEFAULT_SPAWN_COLD_CONCURRENCY, |config| {
                        config.generation_budgets().spawn_cold_max_concurrency
                    });
                let mut active = gate.active.lock().unwrap_or_else(PoisonError::into_inner);
                if *active < limit {
                    *active += 1;
                    return SpawnColdPermit(gate);
                }
            }
            let config_changed = async {
                if config.changed().await.is_err() {
                    // A closed publisher leaves its last snapshot available.
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                () = gate.released.notified() => {},
                () = config_changed => {},
            }
        }
    }

    /// `generate_result` (_text_generation_service.py:361-373): the total budget bounds the
    /// whole request, admission and every attempt included.
    pub async fn generate_result(
        &self,
        request: TextGenerationRequest,
    ) -> Result<TextGenerationResult, GenerationError> {
        self.generate_with(&request, GenerationFormat::Text, None, None, Ok)
            .await
            .map_err(|failure| failure.error)
    }

    async fn generate_with<T>(
        &self,
        request: &TextGenerationRequest,
        format: GenerationFormat,
        deadlines: Option<GenerationDeadlines>,
        cancelled: Option<watch::Receiver<bool>>,
        finish: impl Fn(TextGenerationResult) -> Result<T, GenerationFailure>,
    ) -> Result<T, GenerationFailure> {
        if cancelled
            .as_ref()
            .is_some_and(|signal| *signal.borrow() || signal.has_changed().is_err())
        {
            return Err(cancellation_error().into());
        }
        let Some(config) = self.state.config() else {
            return Err(GenerationError::Unavailable(CapabilityUnavailable {
                provider: None,
                model: None,
                reason: None,
            })
            .into());
        };
        let (cancel, signal) = watch::channel(false);
        let input = GenerationInput {
            request,
            format,
            deadlines,
        };
        let call = self.run(input, &config, signal, finish);
        let total_budget = request
            .total_timeout_seconds
            .and_then(|total| budget(total).map(|limit| (total, limit)));
        if total_budget.is_none() && cancelled.is_none() {
            return call.await;
        }
        let external_cancel = async {
            match cancelled {
                Some(signal) => cancellation_requested(signal).await,
                None => std::future::pending().await,
            }
        };
        let timeout = async {
            match total_budget {
                Some((total, limit)) => {
                    tokio::time::sleep(limit).await;
                    total
                }
                None => std::future::pending().await,
            }
        };
        tokio::pin!(call);
        tokio::select! {
            biased;
            () = external_cancel => {
                cancel.send_replace(true);
                let _ = call.await;
                Err(cancellation_error().into())
            }
            result = &mut call => result,
            total = timeout => {
                cancel.send_replace(true);
                let _ = call.await;
                Err(GenerationError::Failed(format!(
                    "Text generation exceeded total timeout ({}s)", format_g(total)
                )).into())
            }
        }
    }

    /// Generate a JSON object through a configured OpenAI-compatible endpoint.
    pub async fn generate_json(
        &self,
        request: TextGenerationRequest,
    ) -> Result<Map<String, Value>, GenerationError> {
        self.generate_json_with_deadline(request, None).await
    }

    /// Limit model work separately from CLI cleanup, within the caller's hard deadline.
    pub async fn generate_json_before(
        &self,
        request: TextGenerationRequest,
        deadline: Instant,
        work_limit: Duration,
    ) -> Result<Map<String, Value>, GenerationError> {
        let deadlines = GenerationDeadlines::new(Instant::now(), deadline, work_limit);
        tokio::time::timeout_at(
            deadlines.finish,
            self.generate_json_with_deadline(request, Some(deadlines)),
        )
        .await
        .map_err(|_| GenerationError::Failed("JSON generation exceeded its deadline".into()))?
    }

    async fn generate_json_with_deadline(
        &self,
        request: TextGenerationRequest,
        deadlines: Option<GenerationDeadlines>,
    ) -> Result<Map<String, Value>, GenerationError> {
        self.generate_with(
            &request,
            GenerationFormat::Json,
            deadlines,
            None,
            |result| parse_json_object(&result.text).map_err(Into::into),
        )
        .await
        .map_err(|failure| failure.error)
    }

    /// Python `generate_json` with a schema: `check` runs on each candidate's object, and a
    /// refused object is that candidate's failure, so the next candidate is tried.
    pub async fn generate_json_checked(
        &self,
        request: TextGenerationRequest,
        check: impl Fn(&Map<String, Value>) -> Result<(), String>,
    ) -> Result<Map<String, Value>, GenerationError> {
        self.generate_checked(request, None, check).await
    }

    async fn generate_checked(
        &self,
        request: TextGenerationRequest,
        cancelled: Option<watch::Receiver<bool>>,
        check: impl Fn(&Map<String, Value>) -> Result<(), String>,
    ) -> Result<Map<String, Value>, GenerationError> {
        self.generate_with(
            &request,
            GenerationFormat::Json,
            None,
            cancelled,
            |result| {
                let object = parse_json_object(&result.text)?;
                check(&object).map_err(|reason| schema_refusal(&reason))?;
                Ok(object)
            },
        )
        .await
        .map_err(|failure| failure.error)
    }

    /// Cancel the current candidate and wait for its cleanup without trying fallback.
    pub async fn generate_json_checked_with_cancellation(
        &self,
        request: TextGenerationRequest,
        cancelled: watch::Receiver<bool>,
        check: impl Fn(&Map<String, Value>) -> Result<(), String>,
    ) -> Result<Map<String, Value>, GenerationError> {
        self.generate_checked(request, Some(cancelled), check).await
    }

    /// Return the first valid JSON outcome or a body-free exhaustion classification.
    /// Non-object replies retain only their kind. Malformed replies follow ordinary fallback.
    pub async fn generate_json_outcome(
        &self,
        request: TextGenerationRequest,
    ) -> Result<JsonGenerationOutcome, GenerationError> {
        match self
            .generate_with(&request, GenerationFormat::Json, None, None, |result| {
                parse_json_outcome(&result.text)
            })
            .await
        {
            Ok(outcome) => Ok(outcome),
            Err(failure) => match failure.exhaustion {
                Some(kind) => Ok(JsonGenerationOutcome::Exhausted(kind)),
                None => Err(failure.error),
            },
        }
    }

    /// `_generate_result` (_text_generation_service.py:375-407) with the candidate loop of
    /// `_try_generate_result_candidates` (:457-572).
    async fn run<T>(
        &self,
        input: GenerationInput<'_>,
        config: &AiConfigSnapshot,
        signal: watch::Receiver<bool>,
        finish: impl Fn(TextGenerationResult) -> Result<T, GenerationFailure>,
    ) -> Result<T, GenerationFailure> {
        let request = input.request;
        let registry = CapabilityRegistry::build(&self.state);
        let status = registry.status(Capability::TextGenerate);
        let mut attempts = candidates::candidate_requests(request, config)?;
        if request
            .images
            .as_ref()
            .is_some_and(|images| !images.is_empty())
        {
            attempts = candidates::admit_images(&status, attempts)?;
        }
        let budgets = config.generation_budgets();
        let mut errors = Vec::new();
        for attempt in &attempts {
            if *signal.borrow() {
                return Err(cancellation_error().into());
            }
            match self
                .attempt(input, attempt, &status, config, &budgets, signal.clone())
                .await
                .and_then(&finish)
            {
                Ok(result) => return Ok(result),
                Err(error) => errors.push((attempt.label(), error)),
            }
        }
        Err(aggregate_failure(errors))
    }

    async fn attempt(
        &self,
        input: GenerationInput<'_>,
        attempt: &Attempt,
        status: &CapabilityStatus,
        config: &AiConfigSnapshot,
        budgets: &GenerationBudgets,
        signal: watch::Receiver<bool>,
    ) -> Result<TextGenerationResult, GenerationFailure> {
        candidates::gate_cli_model(attempt)?;
        let binding = candidates::select(
            status,
            attempt.provider.as_deref(),
            attempt.model.as_deref(),
        )?;
        let chat_endpoint = is_chat_endpoint(binding);
        let cli_json = input.format == GenerationFormat::Json
            && !chat_endpoint
            && (binding.provider.starts_with("endpoint:") || adapters::supports(&binding.provider));
        let endpoint_json = binding.adapter_style == AdapterStyle::OpenaiCompatible
            && binding.metadata["protocol"] == "openai-compatible";
        if input.format == GenerationFormat::Json && !(cli_json || endpoint_json) {
            return Err(GenerationError::Unavailable(CapabilityUnavailable {
                provider: Some(binding.provider.clone()),
                model: attempt.model.clone(),
                reason: Some("Provider does not support structured generation".into()),
            })
            .into());
        }
        // `candidate.model or next(iter(binding.models), ...)`: an empty model is falsy.
        let model = attempt
            .model
            .clone()
            .filter(|model| !model.is_empty())
            .or_else(|| binding.models.first().cloned());
        if chat_endpoint {
            endpoint::check_authority(&self.state, config, binding)?;
        }
        let key = format!("{}:{}", binding.provider, model.as_deref().unwrap_or(""));
        if let Some(wait) = self.breaker().retry_after(&key, Instant::now()) {
            return Err(GenerationError::Failed(format!(
                "circuit open for '{key}'; retry in {:.1}s",
                wait.as_secs_f64()
            ))
            .into());
        }
        let effort = candidates::gate_reasoning(attempt, binding)?;
        let attempt = Attempt {
            reasoning_effort: effort.clone(),
            ..attempt.clone()
        };
        // Endpoint initialization can wait on the secret store, so it observes the total
        // deadline's cancellation as the launch path does. No child exists yet to clean up.
        let adapter = tokio::select! {
            adapter = native_adapter(&self.state, config, binding) => adapter?,
            _ = cancellation_requested(signal.clone()) => return Err(cancellation_error().into()),
        };
        let cli_request = cli_json.then(|| cli_runner::json_request(input.request));
        let input = GenerationInput {
            request: cli_request.as_ref().unwrap_or(input.request),
            ..input
        };
        let outcome = self
            .admitted(input, &attempt, binding, adapter, budgets, signal)
            .await;
        let result = match outcome {
            Ok(result) => result,
            Err(error) => {
                // Python reads `exc.retry_after` (_text_generation_service.py:112-122). The
                // endpoint transports raise OpenAI-SDK and httpx errors, which carry none.
                if !error.admission_skipped
                    && (!chat_endpoint || !matches!(error.error, GenerationError::Unavailable(_)))
                {
                    self.breaker().record_failure(&key, None, Instant::now());
                }
                return Err(error);
            }
        };
        self.breaker().record_success(&key, Instant::now());
        validate_output(input.request, &result.text)?;
        let text = if cli_json {
            cli_runner::json_text(result.text)
        } else {
            result.text
        };
        Ok(TextGenerationResult {
            text,
            provider: binding.provider.clone(),
            model,
            usage: result.usage,
            applied_reasoning_effort: effort,
        })
    }

    /// `_await_admitted_candidate` and `_await_candidate` (_text_generation_service.py:299-350):
    /// spawn-cold lanes take a gate permit and the cold budget; others take the fast budget.
    async fn admitted(
        &self,
        input: GenerationInput<'_>,
        attempt: &Attempt,
        binding: &CapabilityBinding,
        adapter: Adapter<'_>,
        budgets: &GenerationBudgets,
        signal: watch::Receiver<bool>,
    ) -> Result<TextResult, GenerationFailure> {
        let request = input.request;
        let cold = spawn_cold(binding);
        let cutoff = input.deadlines.map(|deadlines| match &adapter {
            Adapter::ChatEndpoint(_) => deadlines.http_work,
            Adapter::Cli | Adapter::CodexEndpoint(_) => deadlines.cli_work,
        });
        let seconds = if cold {
            request
                .cli_candidate_timeout_seconds
                .unwrap_or(budgets.cli_candidate_timeout_seconds)
        } else {
            request
                .candidate_timeout_seconds
                .unwrap_or(budgets.candidate_timeout_seconds)
        };
        let _permit = if cold {
            Some(tokio::select! {
                permit = self.acquire_spawn_cold() => permit,
                _ = cancellation_requested(signal.clone()) => return Err(cancellation_error().into()),
                _ = sleep_until(cutoff) => return Err(admission_timeout()),
            })
        } else {
            None
        };
        let now = Instant::now();
        if cutoff.is_some_and(|cutoff| now >= cutoff) {
            return Err(admission_timeout());
        }
        let limit = budget(seconds).and_then(|duration| now.checked_add(duration));
        let limit = cutoff
            .map(|cutoff| limit.map_or(cutoff, |limit| limit.min(cutoff)))
            .or(limit);
        let window = cutoff
            .and(limit)
            .filter(|_| !matches!(&adapter, Adapter::ChatEndpoint(_)))
            .map(cli_runner::LaunchWindow::new);
        let (cancel, candidate_signal) = watch::channel(false);
        let call = async {
            match adapter {
                Adapter::Cli => cli_runner::generate(
                    &self.state,
                    &binding.provider,
                    request,
                    (
                        attempt.model.as_deref(),
                        attempt.reasoning_effort.as_deref(),
                    ),
                    (budgets.timeout_seconds, window.as_ref()),
                    candidate_signal,
                    None,
                )
                .await
                .map_err(Into::into),
                Adapter::CodexEndpoint(endpoint) => cli_runner::generate(
                    &self.state,
                    "codex",
                    request,
                    (
                        attempt.model.as_deref(),
                        attempt.reasoning_effort.as_deref(),
                    ),
                    (budgets.timeout_seconds, window.as_ref()),
                    candidate_signal,
                    Some(endpoint),
                )
                .await
                .map_err(Into::into),
                Adapter::ChatEndpoint(config) => tokio::select! {
                    result = endpoint::generate(&self.state, config, binding, request, attempt, input.format) => result,
                    _ = cancellation_requested(candidate_signal) => Err(cancellation_error().into()),
                },
            }
        };
        tokio::pin!(call);
        let timed_out = || {
            if window.as_ref().is_some_and(|window| !window.started()) {
                return admission_timeout();
            }
            candidate_timeout(limit.map_or(seconds, |limit| (limit - now).as_secs_f64()))
        };
        tokio::select! {
            biased;
            _ = cancellation_requested(signal) => {
                cancel.send_replace(true);
                let _ = call.await;
                Err(cancellation_error().into())
            }
            result = &mut call => {
                let observed = Instant::now();
                if limit.is_some_and(|limit| observed > limit
                    || (observed == limit && result.is_err())) {
                    return Err(timed_out());
                }
                result
            }
            _ = sleep_until(limit) => {
                cancel.send_replace(true);
                let _ = call.await;
                Err(timed_out())
            }
        }
    }

    fn breaker(&self) -> MutexGuard<'_, Breaker> {
        self.breaker.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `_SPAWN_COLD_ADAPTER_STYLES` (_text_generation_service.py:70-77).
fn spawn_cold(binding: &CapabilityBinding) -> bool {
    matches!(
        binding.adapter_style,
        AdapterStyle::Cli | AdapterStyle::Daemon | AdapterStyle::LlmProvider | AdapterStyle::Acp
    )
}

/// The adapter a binding generates through.
enum Adapter<'a> {
    /// A native CLI provider.
    Cli,
    /// A Responses-wire endpoint, served through the Codex CLI.
    CodexEndpoint(codex::Endpoint),
    /// A Chat-Completions endpoint, served over HTTP.
    ChatEndpoint(&'a AiConfigSnapshot),
}

fn is_chat_endpoint(binding: &CapabilityBinding) -> bool {
    binding.provider.starts_with("endpoint:")
        && binding.metadata.get("wire_api").and_then(Value::as_str) != Some("responses")
}

/// `_adapter_for_provider` (_text_generation_service.py:802-821), before the candidate is
/// admitted: a provider with no adapter fails as Python fails one with no registered factory,
/// a Responses-wire endpoint resolves its key and overrides as Python's factory does, and the
/// fallback loop continues past either failure.
async fn native_adapter<'a>(
    state: &AiState,
    config: &'a AiConfigSnapshot,
    binding: &CapabilityBinding,
) -> Result<Adapter<'a>, GenerationError> {
    if is_chat_endpoint(binding) {
        return Ok(Adapter::ChatEndpoint(config));
    }
    if binding.provider.starts_with("endpoint:") {
        return codex::endpoint(state, config, binding)
            .await
            .map(Adapter::CodexEndpoint);
    }
    if adapters::supports(&binding.provider) {
        return Ok(Adapter::Cli);
    }
    Err(GenerationError::Failed(format!(
        "No text_generate adapter registered for provider {}",
        repr(&binding.provider)
    )))
}

pub(super) async fn cancellation_requested(mut signal: watch::Receiver<bool>) {
    let _ = signal.wait_for(|cancelled| *cancelled).await;
}

pub(super) fn cancellation_error() -> GenerationError {
    GenerationError::Failed("Text generation cancelled".into())
}

/// The tail of `_generate_result` (_text_generation_service.py:389-407) and
/// `_aggregate_unavailable_candidates_error` (:694-711).
fn aggregate_failure(errors: Vec<(String, GenerationFailure)>) -> GenerationFailure {
    let all_reasoning = !errors.is_empty()
        && errors
            .iter()
            .all(|(_, failure)| matches!(failure.error, GenerationError::ReasoningRejected(_)));
    let all_unavailable = !errors.is_empty()
        && errors
            .iter()
            .all(|(_, failure)| matches!(failure.error, GenerationError::Unavailable(_)));
    if all_reasoning || errors.len() == 1 {
        if let Some((_, error)) = errors.into_iter().last() {
            return error;
        }
        return GenerationError::Failed("no text generation candidate".into()).into();
    }
    if all_unavailable {
        let details: Vec<String> = errors
            .iter()
            .filter_map(|(label, failure)| match &failure.error {
                GenerationError::Unavailable(error) => Some(format!(
                    "{label}: CapabilityUnavailableError: {}",
                    error.message()
                )),
                _ => None,
            })
            .collect();
        return GenerationError::Unavailable(CapabilityUnavailable {
            provider: None,
            model: None,
            reason: Some(format!(
                "All text generation candidates unavailable: {}",
                details.join("; ")
            )),
        })
        .into();
    }
    let error = GenerationError::Failed("No text generation candidate succeeded".into());
    if errors.len() > 1 {
        return GenerationFailure::classified(error, JsonExhaustionKind::Aggregate);
    }
    error.into()
}

fn invalid_json_object() -> GenerationError {
    GenerationError::Failed("structured generation returned an invalid JSON object".into())
}

fn candidate_timeout(seconds: f64) -> GenerationFailure {
    GenerationError::Failed(format!("candidate timed out after {}s", format_g(seconds))).into()
}

fn admission_timeout() -> GenerationFailure {
    GenerationFailure {
        admission_skipped: true,
        ..candidate_timeout(0.0)
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn parse_json_object(text: &str) -> Result<Map<String, Value>, GenerationError> {
    serde_json::from_str(text).map_err(|_| invalid_json_object())
}

fn parse_json_outcome(text: &str) -> Result<JsonGenerationOutcome, GenerationFailure> {
    let text = text.trim_start_matches([' ', '\t', '\n', '\r']);
    if text.starts_with('{') {
        return parse_json_object(text)
            .map(JsonGenerationOutcome::Object)
            .map_err(|error| GenerationFailure::classified(error, JsonExhaustionKind::Malformed));
    }

    // Validate without materializing the payload. The number's spelling distinguishes
    // integer and float replies even when the value exceeds machine integer range.
    if serde_json::from_str::<IgnoredAny>(text).is_err() {
        return Err(GenerationFailure::classified(
            invalid_json_object(),
            malformed_json_kind(text),
        ));
    }
    let kind = match text.as_bytes().first() {
        Some(b'[') => JsonReplyKind::Array,
        Some(b'"') => JsonReplyKind::String,
        Some(b't' | b'f') => JsonReplyKind::Boolean,
        Some(b'n') => JsonReplyKind::Null,
        Some(b'-' | b'0'..=b'9') if text.contains(['.', 'e', 'E']) => JsonReplyKind::Float,
        Some(b'-' | b'0'..=b'9') => JsonReplyKind::Integer,
        _ => {
            return Err(GenerationFailure::classified(
                invalid_json_object(),
                JsonExhaustionKind::Malformed,
            ));
        }
    };
    Ok(JsonGenerationOutcome::NonObject(kind))
}

fn malformed_json_kind(text: &str) -> JsonExhaustionKind {
    const NON_ACTIONABLE_MARKERS: &[&str] = &[
        "i'm ready to help",
        "i’m ready to help",
        "i'm ready to extract",
        "i’m ready to extract",
        "i understand",
        "not the actual content",
        "only technical instructions",
        "contains only instructions",
        "don't see any content",
        "content you'd like me to extract",
        "understand the entity types",
        "output format",
    ];
    // Inspect a bounded prefix without retaining it in the error. A broken JSON
    // array or string can contain conversational phrases as data.
    if text.starts_with(['[', '"']) {
        return JsonExhaustionKind::Malformed;
    }
    let preview: String = text
        .chars()
        .take(240)
        .flat_map(char::to_lowercase)
        .collect();
    if NON_ACTIONABLE_MARKERS
        .iter()
        .any(|marker| preview.contains(marker))
    {
        JsonExhaustionKind::NonActionable
    } else {
        JsonExhaustionKind::Malformed
    }
}

/// `_validate_text_generation_output` (_text_generation_helpers.py:95-130), without the
/// output-validator hook no route caller sets.
fn validate_output(request: &TextGenerationRequest, text: &str) -> Result<(), GenerationError> {
    let normalized = normalize_text(text);
    if normalized.is_empty() {
        return Err(GenerationError::Failed(
            "text generation returned blank output".into(),
        ));
    }
    let composed = match request.system_prompt.as_deref().filter(|s| !s.is_empty()) {
        Some(system) => format!("{system}\n\n{}", request.prompt),
        None => request.prompt.clone(),
    };
    let mut targets = vec![request.prompt.as_str()];
    if composed != request.prompt {
        targets.push(composed.as_str());
    }
    for prompt in targets {
        let prompt = normalize_text(prompt);
        if prompt.is_empty() {
            continue;
        }
        if normalized == prompt {
            return Err(GenerationError::Failed(
                "text generation returned the prompt instead of generated text".into(),
            ));
        }
        if prompt.chars().count() >= PROMPT_ECHO_PREFIX_MIN_CHARS && normalized.starts_with(&prompt)
        {
            return Err(GenerationError::Failed(
                "text generation output started with the prompt instead of generated text".into(),
            ));
        }
    }
    Ok(())
}

/// `_validate_json_generation_output`'s failure, with the reason bounded as Python bounds it.
fn schema_refusal(reason: &str) -> GenerationError {
    let mut reason = normalize_text(reason);
    if reason.is_empty() {
        reason = "output rejected by validator".into();
    }
    let reason: String = reason
        .chars()
        .take(OUTPUT_VALIDATION_ERROR_MAX_CHARS)
        .collect();
    GenerationError::Failed(format!(
        "JSON generation output failed schema validation: {reason}"
    ))
}

/// `" ".join(text.strip().split())`.
fn normalize_text(text: &str) -> String {
    text.split(gobby_runtime::pystr::isspace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The breaker state of `TextGenerationService` (_text_generation_service.py:228-297). Both
/// lists keep Python's dict insertion order, which decides overflow eviction.
#[derive(Default)]
struct Breaker {
    failures: Vec<(String, u32)>,
    open_until: Vec<(String, Instant)>,
}

impl Breaker {
    fn retry_after(&mut self, key: &str, now: Instant) -> Option<Duration> {
        self.prune(now);
        self.open_until
            .iter()
            .find(|(open, _)| open == key)
            .map(|(_, until)| until.saturating_duration_since(now))
            .filter(|wait| !wait.is_zero())
    }

    fn record_success(&mut self, key: &str, now: Instant) {
        self.prune(now);
        self.failures.retain(|(failed, _)| failed != key);
        self.open_until.retain(|(open, _)| open != key);
        self.prune(now);
    }

    fn record_failure(&mut self, key: &str, retry_after: Option<f64>, now: Instant) {
        self.prune(now);
        if let Some(until) = retry_after
            .filter(|seconds| *seconds > 0.0)
            .and_then(budget)
            .and_then(|wait| now.checked_add(wait))
        {
            self.open(key, until, true);
            self.prune(now);
            return;
        }
        let failures = match self.failures.iter_mut().find(|(failed, _)| failed == key) {
            Some((_, count)) => {
                *count = count.saturating_add(1);
                *count
            }
            None => {
                self.failures.push((key.to_owned(), 1));
                1
            }
        };
        if failures >= BREAKER_FAILURE_THRESHOLD
            && let Some(until) = now.checked_add(BREAKER_COOLDOWN)
        {
            self.open(key, until, false);
        }
        self.prune(now);
    }

    /// Sets a key's reopen time in place; `keep_longer` never shortens a longer cooldown.
    fn open(&mut self, key: &str, until: Instant, keep_longer: bool) {
        match self.open_until.iter_mut().find(|(open, _)| open == key) {
            Some((_, current)) if keep_longer => *current = (*current).max(until),
            Some((_, current)) => *current = until,
            None => self.open_until.push((key.to_owned(), until)),
        }
    }

    fn prune(&mut self, now: Instant) {
        self.open_until.retain(|(_, until)| *until > now);
        let mut keys: Vec<String> = Vec::new();
        for key in self
            .failures
            .iter()
            .map(|(key, _)| key)
            .chain(self.open_until.iter().map(|(key, _)| key))
        {
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        let overflow = keys.len().saturating_sub(BREAKER_MAX_KEYS);
        if overflow == 0 {
            return;
        }
        let evicted = &keys[..overflow];
        self.failures.retain(|(key, _)| !evicted.contains(key));
        self.open_until.retain(|(key, _)| !evicted.contains(key));
    }
}

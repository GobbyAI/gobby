//! Candidate resolution, binding selection, the reasoning gate and image admission:
//! Python `_text_generation_service.py:743-800`, `config/feature_base.py`, `ai/endpoints.py`,
//! `ai/registry.py:383-481`, `ai/_reasoning.py` and `ai/_image_routing.py`.

use gobby_runtime::pystr::{lower, repr, strip};
use serde_json::{Value, json};

use super::generation::{CapabilityUnavailable, GenerationError, TextGenerationRequest};
use crate::config::AiConfigSnapshot;
use crate::registry::{AdapterStyle, Capability, CapabilityBinding, CapabilityStatus};

/// `FeatureProfile` values (feature_base.py:27-32).
const PROFILES: [&str; 3] = ["feature_low", "feature_mid", "feature_high"];
/// `_DEFAULT_PROFILE_REASONING` (feature_base.py:114-118): every profile defaults to `auto`.
const AUTO_REASONING_EFFORT: &str = "auto";
const ENDPOINT_PREFIX: &str = "endpoint:";
const REMOVED_LOCAL_PREFIX: &str = "local:";
/// Providers with a reasoning flag (agents/provider_capabilities.py:24-55).
const REASONING_FLAG_PROVIDERS: [&str; 5] = ["claude", "codex", "droid", "grok", "agy"];
/// The providers that run a chat (servers/websocket/chat/_session_binding.py).
const CHAT_PROVIDERS: [&str; 5] = ["claude", "grok", "codex", "droid", "agy"];
/// `FEATURE_CLI_PROVIDERS` (_image_routing.py:35).
const IMAGE_CLI_PROVIDERS: [&str; 3] = ["agy", "droid", "grok"];
/// `IMAGE_ELIGIBLE_PROTOCOLS` (_image_routing.py:36-38).
const IMAGE_PROTOCOLS: [&str; 4] = ["openai-compatible", "vllm", "lmstudio", "ollama"];

/// One candidate attempt: the request's provider, model and effort after resolution.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Attempt {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

impl Attempt {
    /// `_candidate_debug_label` (_text_generation_helpers.py:164-167).
    pub(super) fn label(&self) -> String {
        let auto = |value: &Option<String>| {
            value
                .clone()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "<auto>".into())
        };
        format!("{}/{}", auto(&self.provider), auto(&self.model))
    }
}

/// A validated `FeatureCandidateConfig`.
struct Entry {
    candidate: String,
    reasoning_effort: Option<String>,
}

enum LabelError {
    RemovedLocal(String),
    Format,
}

/// `_candidate_requests` (_text_generation_service.py:743-774): explicit candidates, then an
/// explicit provider and model pair, then the profile, then the bare request.
pub(super) fn candidate_requests(
    request: &TextGenerationRequest,
    config: &AiConfigSnapshot,
) -> Result<Vec<Attempt>, GenerationError> {
    candidate_requests_for(request, config, Capability::TextGenerate)
}

pub(super) fn candidate_requests_for(
    request: &TextGenerationRequest,
    config: &AiConfigSnapshot,
    capability: Capability,
) -> Result<Vec<Attempt>, GenerationError> {
    if !request.candidates.is_empty() {
        let entries = runtime_entries(&request.candidates, request.profile.as_deref())?;
        return entries
            .iter()
            .map(|entry| candidate_request(request, entry))
            .collect();
    }
    let (provider, model) =
        normalize_endpoint_routing(request.provider.clone(), request.model.clone())?;
    match (provider, model) {
        (Some(provider), Some(model)) => Ok(vec![Attempt {
            provider: Some(provider),
            model: Some(model),
            reasoning_effort: request.reasoning_effort.clone(),
        }]),
        (None, None) => {
            let Some(profile) = request.profile.as_deref().filter(|p| !p.is_empty()) else {
                return Ok(vec![Attempt {
                    provider: None,
                    model: None,
                    reasoning_effort: request.reasoning_effort.clone(),
                }]);
            };
            profile_reasoning(profile)?;
            let configured: Vec<Value> = config
                .generation_profiles()
                .remove(profile)
                .unwrap_or_default()
                .into_iter()
                .map(|candidate| {
                    json!({
                        "candidate": candidate.candidate,
                        "reasoning_effort": candidate.reasoning_effort,
                    })
                })
                .collect();
            runtime_entries(&configured, Some(profile))?
                .iter()
                .map(|entry| candidate_request(request, entry))
                .collect()
        }
        _ => {
            let operation = match capability {
                Capability::TextGenerate => "text generation",
                operation => operation.value(),
            };
            Err(GenerationError::Rejected(format!(
                "provider and model must be supplied together for explicit {operation} routing"
            )))
        }
    }
}

/// `_candidate_request` (_text_generation_service.py:776-793).
fn candidate_request(
    request: &TextGenerationRequest,
    entry: &Entry,
) -> Result<Attempt, GenerationError> {
    let (provider, model) = parse_label(&entry.candidate).map_err(|_| {
        GenerationError::Rejected(format!(
            "Feature candidate must use provider/model format: {}",
            repr(&entry.candidate)
        ))
    })?;
    let (provider, model) = normalize_endpoint_routing(Some(provider), Some(model))?;
    Ok(Attempt {
        provider,
        model,
        reasoning_effort: request
            .reasoning_effort
            .clone()
            .or_else(|| entry.reasoning_effort.clone()),
    })
}

/// A feature routing error that does not include the supplied value.
#[derive(Debug)]
pub enum FeatureRoutingError {
    Profile,
    Candidate(usize),
}

impl std::fmt::Display for FeatureRoutingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Profile => formatter.write_str("profile is invalid"),
            Self::Candidate(position) => {
                write!(formatter, "candidates entry {position} is invalid")
            }
        }
    }
}

impl std::error::Error for FeatureRoutingError {}

/// Check feature routing before a caller stores it for later generation.
pub fn validate_feature_routing(
    profile: &str,
    candidates: &[Value],
) -> Result<(), FeatureRoutingError> {
    if !PROFILES.contains(&profile) {
        return Err(FeatureRoutingError::Profile);
    }
    if let Some(index) = candidates
        .iter()
        .position(|candidate| feature_candidate(candidate).is_err())
    {
        return Err(FeatureRoutingError::Candidate(index + 1));
    }
    Ok(())
}

/// `default_reasoning_for_profile`, which also validates the profile name.
fn profile_reasoning(profile: &str) -> Result<&'static str, GenerationError> {
    if PROFILES.contains(&profile) {
        return Ok(AUTO_REASONING_EFFORT);
    }
    Err(GenerationError::Rejected(format!(
        "{} is not a valid FeatureProfile",
        repr(profile)
    )))
}

/// `candidate_runtime_entries` (feature_base.py:211-229).
fn runtime_entries(values: &[Value], profile: Option<&str>) -> Result<Vec<Entry>, GenerationError> {
    let default = profile.map(profile_reasoning).transpose()?;
    let mut entries = validate_candidates(values)?;
    for entry in &mut entries {
        if entry.reasoning_effort.is_none() {
            entry.reasoning_effort = default.map(str::to_owned);
        }
    }
    Ok(entries)
}

/// `validate_feature_candidates` (feature_base.py:187-203) with the dedupe of :167-179.
fn validate_candidates(values: &[Value]) -> Result<Vec<Entry>, GenerationError> {
    let mut parsed = Vec::new();
    let mut invalid = Vec::new();
    for value in values {
        match feature_candidate(value) {
            Ok(entry) => parsed.push(entry),
            Err(Some(removed)) => return Err(GenerationError::Rejected(removed)),
            Err(None) => invalid.push(py_repr(value)),
        }
    }
    if !invalid.is_empty() {
        return Err(GenerationError::Rejected(format!(
            "feature candidates must use provider/model format: {}",
            invalid.join(", ")
        )));
    }
    let mut seen: Vec<String> = Vec::new();
    let mut entries = Vec::new();
    for entry in parsed {
        let normalized = normalize_feature_candidate(&entry.candidate);
        if seen.contains(&normalized) {
            continue;
        }
        seen.push(normalized.clone());
        entries.push(Entry {
            candidate: normalized,
            reasoning_effort: entry.reasoning_effort,
        });
    }
    Ok(entries)
}

/// `FeatureCandidateConfig.model_validate`: `Err(Some(_))` is the removed `local:` selector,
/// which Python re-raises at once; `Err(None)` is any other invalid entry.
fn feature_candidate(value: &Value) -> Result<Entry, Option<String>> {
    let (label, effort) = match value {
        Value::String(label) => (label, &Value::Null),
        Value::Object(fields) => {
            let Some(Value::String(label)) = fields.get("candidate") else {
                return Err(None);
            };
            if let Err(LabelError::RemovedLocal(message)) = parse_label(label) {
                return Err(Some(message));
            }
            if fields
                .keys()
                .any(|key| key != "candidate" && key != "reasoning_effort")
            {
                return Err(None);
            }
            (
                label,
                fields.get("reasoning_effort").unwrap_or(&Value::Null),
            )
        }
        _ => return Err(None),
    };
    let (provider, model) = match parse_label(label) {
        Ok(parts) => parts,
        Err(LabelError::RemovedLocal(message)) => return Err(Some(message)),
        Err(LabelError::Format) => return Err(None),
    };
    let reasoning_effort = match effort {
        Value::Null => None,
        Value::String(effort) => Some(lower(strip(effort))).filter(|effort| !effort.is_empty()),
        _ => return Err(None),
    };
    Ok(Entry {
        candidate: format!("{provider}/{model}"),
        reasoning_effort,
    })
}

/// An entry of `chat.candidates` whose provider can run a chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatCandidate {
    pub provider: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

/// The usable entries of a `chat.candidates` value, in order. The first one is the default chat
/// binding (`_first_configured_chat_binding`, servers/websocket/chat/_session_binding.py:28-48).
/// An entry that does not parse, or whose provider runs no chat, is left out.
pub fn chat_candidates(configured: &Value) -> Vec<ChatCandidate> {
    let entries = configured.as_array().into_iter().flatten();
    let usable = entries.filter_map(|entry| {
        let entry = feature_candidate(entry).ok()?;
        let (provider, model) = entry.candidate.split_once('/')?;
        let provider = lower(strip(provider));
        CHAT_PROVIDERS
            .contains(&provider.as_str())
            .then(|| ChatCandidate {
                provider,
                model: model.to_owned(),
                reasoning_effort: entry.reasoning_effort.clone(),
            })
    });
    usable.collect()
}

/// `_parse_feature_candidate_label` (feature_base.py:35-43).
fn parse_label(candidate: &str) -> Result<(String, String), LabelError> {
    let (provider, model) = match candidate.split_once('/') {
        Some((provider, model)) => (provider, Some(model)),
        None => (candidate, None),
    };
    if strip(provider).starts_with(REMOVED_LOCAL_PREFIX) {
        return Err(LabelError::RemovedLocal(format!(
            "{} uses the removed local: selector; replace it with endpoint:*",
            repr(candidate)
        )));
    }
    match model {
        Some(model) if !strip(provider).is_empty() && !strip(model).is_empty() => {
            Ok((strip(provider).to_owned(), strip(model).to_owned()))
        }
        _ => Err(LabelError::Format),
    }
}

/// `normalize_feature_candidate` (feature_base.py:143-159): Claude family aliases.
fn normalize_feature_candidate(candidate: &str) -> String {
    let Ok((provider, model)) = parse_label(candidate) else {
        return candidate.to_owned();
    };
    if provider != "claude" {
        return candidate.to_owned();
    }
    let model = lower(strip(&model));
    if model == "haiku" || model == "sonnet" {
        return format!("{provider}/{model}");
    }
    if (model.starts_with("claude-") || model.starts_with("claude_"))
        && let Some(alias) = model
            .split(['-', '_'])
            .skip(1)
            .find(|token| *token == "haiku" || *token == "sonnet")
    {
        return format!("{provider}/{alias}");
    }
    candidate.to_owned()
}

/// `normalize_endpoint_routing` (ai/endpoints.py:57-69): a Codex-facing endpoint selector
/// maps to its logical endpoint binding.
fn normalize_endpoint_routing(
    provider: Option<String>,
    model: Option<String>,
) -> Result<(Option<String>, Option<String>), GenerationError> {
    let selector = match model.as_deref() {
        Some(model) => parse_endpoint_model_selector(model)?,
        None => None,
    };
    let (Some((name, selected)), Some(requested)) = (selector, provider.as_deref()) else {
        return Ok((provider, model));
    };
    let logical = format!("{ENDPOINT_PREFIX}{name}");
    if requested != "codex" && requested != logical {
        return Ok((provider, model));
    }
    Ok((Some(logical), selected))
}

/// `parse_endpoint_model_selector` (ai/endpoints.py:85-105).
pub(crate) fn parse_endpoint_model_selector(
    value: &str,
) -> Result<Option<(String, Option<String>)>, GenerationError> {
    if strip(value).starts_with(REMOVED_LOCAL_PREFIX) {
        return Err(GenerationError::Rejected(format!(
            "{} uses the removed local: selector; replace it with endpoint:*",
            repr(value)
        )));
    }
    let Some(body) = strip(value).strip_prefix(ENDPOINT_PREFIX) else {
        return Ok(None);
    };
    let (name, model) = match strip(body).split_once('/') {
        Some((name, model)) => (strip(name), Some(strip(model))),
        None => (strip(body), None),
    };
    if name.is_empty() || model.is_some_and(str::is_empty) {
        return Err(GenerationError::Rejected(format!(
            "generation endpoint selectors must use endpoint:<name> or \
             endpoint:<name>/<model-id>; got {}",
            repr(value)
        )));
    }
    Ok(Some((name.to_owned(), model.map(str::to_owned))))
}

/// `AICapabilityRegistry.select` (ai/registry.py:406-481) over the text_generate bindings.
pub(super) fn select<'a>(
    status: &'a CapabilityStatus,
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<&'a CapabilityBinding, GenerationError> {
    select_for(status, provider, model, Capability::TextGenerate)
}

pub(super) fn select_for<'a>(
    status: &'a CapabilityStatus,
    provider: Option<&str>,
    model: Option<&str>,
    capability: Capability,
) -> Result<&'a CapabilityBinding, GenerationError> {
    let provider_key = match provider.filter(|provider| !provider.is_empty()) {
        Some(provider) => {
            let key = lower(strip(provider));
            if key.is_empty() {
                return Err(GenerationError::Rejected(
                    "provider must not be empty".into(),
                ));
            }
            Some(key)
        }
        None => None,
    };
    let provider_bindings: Vec<&CapabilityBinding> = status
        .bindings
        .iter()
        .filter(|binding| {
            provider_key
                .as_deref()
                .is_none_or(|key| lower(strip(&binding.provider)) == key)
        })
        .collect();
    let candidates: Vec<&CapabilityBinding> = provider_bindings
        .iter()
        .copied()
        .filter(|binding| {
            supports_model(binding, model)
                || (provider.is_some() && accepts_explicit_model_override(binding, model))
        })
        .collect();
    if let Some(binding) = candidates.iter().copied().find(|binding| binding.available) {
        return Ok(binding);
    }
    let reason = selection_failure_reason(
        status,
        &candidates,
        provider,
        model,
        &provider_bindings,
        capability.value(),
    );
    Err(GenerationError::Unavailable(CapabilityUnavailable {
        provider: provider.map(str::to_owned),
        model: model.map(str::to_owned),
        reason: Some(reason),
    }))
}

/// `CapabilityBinding.supports_model` (ai/registry.py:271-275).
fn supports_model(binding: &CapabilityBinding, model: Option<&str>) -> bool {
    match model {
        None => !binding.strict_models,
        Some(model) => {
            binding.models.is_empty()
                || binding
                    .models
                    .iter()
                    .any(|known| *known == binding_model(&binding.provider, model))
        }
    }
}

/// `CapabilityBinding.accepts_explicit_model_override` (ai/registry.py:277-286). An
/// OpenAI-compatible endpoint binding is not among the overridable styles.
fn accepts_explicit_model_override(binding: &CapabilityBinding, model: Option<&str>) -> bool {
    !binding.strict_models
        && model.is_some()
        && matches!(
            binding.adapter_style,
            AdapterStyle::Acp | AdapterStyle::Cli | AdapterStyle::Daemon | AdapterStyle::Local
        )
}

/// `_normalize_binding_model` (ai/registry.py:115-128).
fn binding_model(provider: &str, model: &str) -> String {
    let raw = strip(model);
    if raw.is_empty() {
        return String::new();
    }
    let candidate = if raw.contains('/') {
        raw.to_owned()
    } else {
        format!("{provider}/{raw}")
    };
    match parse_label(&normalize_feature_candidate(&candidate)) {
        Ok((parsed, model)) if lower(strip(&parsed)) == lower(strip(provider)) => model,
        _ => raw.to_owned(),
    }
}

/// `_selection_failure_reason` (ai/registry.py:441-481).
fn selection_failure_reason(
    status: &CapabilityStatus,
    candidates: &[&CapabilityBinding],
    provider: Option<&str>,
    model: Option<&str>,
    provider_bindings: &[&CapabilityBinding],
    capability: &str,
) -> String {
    let provider = provider.filter(|provider| !provider.is_empty());
    let model_named = model.filter(|model| !model.is_empty());
    let models = || {
        let mut models: Vec<&str> = provider_bindings
            .iter()
            .flat_map(|binding| binding.models.iter().map(String::as_str))
            .collect();
        models.sort_unstable();
        models.dedup();
        models.into_iter().map(repr).collect::<Vec<_>>().join(", ")
    };
    if let Some(provider) = provider {
        if provider_bindings.is_empty() {
            return format!(
                "No {capability} binding registered for provider {}.",
                repr(provider)
            );
        }
        if candidates.is_empty() && model.is_none() {
            let models = models();
            let suffix = if models.is_empty() {
                String::new()
            } else {
                format!(" Supported models: {models}.")
            };
            return format!(
                "{capability} binding for provider {} requires an explicit supported model.\
                 {suffix}",
                repr(provider)
            );
        }
        if let Some(model) = model_named
            && candidates.is_empty()
        {
            let models = models();
            let suffix = if models.is_empty() {
                String::new()
            } else {
                format!(" Configured models: {models}.")
            };
            return format!(
                "{capability} binding for provider {} does not support requested model {}.\
                 {suffix}",
                repr(provider),
                repr(model)
            );
        }
    }
    let fallback = || format!("No available binding for {capability}.");
    if candidates.is_empty() {
        return status
            .reason()
            .filter(|reason| !reason.is_empty())
            .unwrap_or_else(fallback);
    }
    let reasons: Vec<&str> = candidates
        .iter()
        .filter_map(|binding| binding.reason.as_deref())
        .filter(|reason| !reason.is_empty())
        .collect();
    if reasons.is_empty() {
        return fallback();
    }
    reasons.join("; ")
}

/// Not in Python: a model the five CLI adapters would place after `--model` that could read
/// as an option, or that no argv can carry, is refused before any launch (documented in
/// docs/port/record.md, debt:AI-1B). Endpoint providers carry the model elsewhere. It runs
/// before `select`, which can refuse the model first, and keys the provider as `select` does.
pub(super) fn gate_cli_model(attempt: &Attempt) -> Result<(), GenerationError> {
    let refused = attempt
        .model
        .as_deref()
        .is_some_and(|model| model.starts_with('-') || model.contains('\0'));
    let provider = attempt
        .provider
        .as_deref()
        .map(|provider| lower(strip(provider)));
    match provider {
        Some(provider) if refused && super::adapters::supports(&provider) => Err(
            GenerationError::Rejected(format!("Invalid model for provider {}", repr(&provider))),
        ),
        _ => Ok(()),
    }
}

/// `_gate_reasoning_effort` and `resolve_binding_reasoning` without a capability resolver
/// (_text_generation_service.py:135-172, ai/_reasoning.py:40-103): returns the transport effort.
pub(super) fn gate_reasoning(
    attempt: &Attempt,
    binding: &CapabilityBinding,
) -> Result<Option<String>, GenerationError> {
    let Some(requested) = attempt.reasoning_effort.as_deref() else {
        return Ok(None);
    };
    let normalized = lower(strip(requested));
    if normalized.is_empty() || normalized == AUTO_REASONING_EFFORT {
        return Ok(None);
    }
    let reasoning_provider = binding
        .metadata
        .get("execution_provider")
        .and_then(Value::as_str)
        .filter(|provider| !provider.is_empty())
        .unwrap_or(binding.provider.as_str());
    let supported = matches!(
        binding.adapter_style,
        AdapterStyle::LlmProvider | AdapterStyle::Local | AdapterStyle::OpenaiCompatible
    ) || REASONING_FLAG_PROVIDERS.contains(&reasoning_provider);
    if !supported {
        return Err(GenerationError::ReasoningRejected(format!(
            "Unsupported reasoning_effort {} for provider {}: \
             transport does not support reasoning effort",
            repr(requested),
            repr(&binding.provider)
        )));
    }
    // Not in Python: an effort that could read as a CLI option, or that no argv can carry,
    // is refused before any launch (documented in docs/port/record.md, debt:AI-1B).
    if normalized.starts_with('-') || normalized.contains('\0') {
        return Err(GenerationError::ReasoningRejected(format!(
            "Invalid reasoning_effort for provider {}",
            repr(&binding.provider)
        )));
    }
    Ok(Some(normalized))
}

/// `_admitted_candidates` (_text_generation_service.py:713-741) with the static verdict of
/// `image_admission_diagnostic` (_image_routing.py:139-169).
pub(super) fn admit_images(
    status: &CapabilityStatus,
    attempts: Vec<Attempt>,
) -> Result<Vec<Attempt>, GenerationError> {
    let mut eligible = Vec::new();
    let mut diagnostics = Vec::new();
    let mut selection_errors = Vec::new();
    for attempt in attempts {
        let binding = match select(
            status,
            attempt.provider.as_deref(),
            attempt.model.as_deref(),
        ) {
            Ok(binding) => binding,
            Err(error) => {
                selection_errors.push(error);
                continue;
            }
        };
        match image_diagnostic(binding, attempt.model.as_deref()) {
            None => eligible.push(attempt),
            Some(diagnostic) => diagnostics.push(diagnostic),
        }
    }
    if !eligible.is_empty() {
        return Ok(eligible);
    }
    if let Some(diagnostic) = diagnostics.into_iter().next() {
        return Err(GenerationError::Rejected(diagnostic));
    }
    if let Some(error) = selection_errors.into_iter().next() {
        return Err(error);
    }
    Err(GenerationError::Rejected(
        "Image inputs are not supported by the selected candidate".into(),
    ))
}

fn metadata_text<'a>(binding: &'a CapabilityBinding, name: &str) -> Option<&'a str> {
    binding
        .metadata
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn image_diagnostic(binding: &CapabilityBinding, model: Option<&str>) -> Option<String> {
    let label = match model.filter(|model| !model.is_empty()) {
        Some(model) => format!("{}/{model}", binding.provider),
        None => binding.provider.clone(),
    };
    let diagnostic = |reason: &str| format!("Image inputs are not supported by {label}: {reason}");
    if !image_transport_eligible(binding) {
        return Some(diagnostic("binding is not an image-eligible transport"));
    }
    if binding.provider == "claude" {
        return None;
    }
    static_modality_reason(binding, model).map(|reason| diagnostic(&reason))
}

/// `image_transport_eligible` (_image_routing.py:77-87).
fn image_transport_eligible(binding: &CapabilityBinding) -> bool {
    if IMAGE_CLI_PROVIDERS.contains(&binding.provider.as_str()) {
        return false;
    }
    if binding.provider == "claude" {
        return true;
    }
    let endpoint = metadata_text(binding, "endpoint").is_some()
        || binding
            .provider
            .strip_prefix(ENDPOINT_PREFIX)
            .is_some_and(|name| !name.is_empty());
    if !endpoint {
        return false;
    }
    if binding.metadata.get("wire_api").and_then(Value::as_str) == Some("responses") {
        return true;
    }
    binding
        .metadata
        .get("protocol")
        .and_then(Value::as_str)
        .is_some_and(|protocol| IMAGE_PROTOCOLS.contains(&protocol))
}

/// `_static_modality_reason` (_image_routing.py:100-113).
fn static_modality_reason(binding: &CapabilityBinding, model: Option<&str>) -> Option<String> {
    let modalities: Option<Vec<String>> = match binding.metadata.get("input_modalities") {
        Some(Value::String(modality)) => Some(vec![modality.clone()]),
        Some(Value::Array(items)) => Some(items.iter().map(py_str).collect()),
        _ => None,
    };
    let has_image = modalities
        .as_ref()
        .is_some_and(|items| items.iter().any(|item| item == "image"));
    if !has_image {
        let rendered = match &modalities {
            None => "None".to_owned(),
            Some(items) => format!(
                "[{}]",
                items
                    .iter()
                    .map(|item| repr(item))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        return Some(format!(
            "input_modalities {rendered} do not include 'image'"
        ));
    }
    let probed = metadata_text(binding, "probed_model")?;
    let requested = model.or_else(|| metadata_text(binding, "model"))?;
    if requested == probed {
        return None;
    }
    let vllm = binding.metadata.get("protocol").and_then(Value::as_str) == Some("vllm");
    if vllm && requested == AUTO_REASONING_EFFORT {
        return None;
    }
    Some(format!(
        "probe evidence covers model {}, not {}",
        repr(probed),
        repr(requested)
    ))
}

/// Python `str(value)` of a decoded JSON value.
pub(super) fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => py_repr(other),
    }
}

/// Python `repr(value)` of a decoded JSON value.
pub(super) fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) if number.is_f64() => {
            let float = number.as_f64().unwrap_or_default();
            let text = format!("{float:?}");
            match text.split_once('e') {
                Some((mantissa, exponent)) if !exponent.starts_with('-') => {
                    format!("{mantissa}e+{exponent}")
                }
                _ => text,
            }
        }
        Value::Number(number) => number.to_string(),
        Value::String(text) => repr(text),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(key, value)| format!("{}: {}", repr(key), py_repr(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

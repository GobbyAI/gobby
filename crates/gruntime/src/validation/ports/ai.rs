//! `gobby.config.ai` validators and the `FeatureCandidateConfig` trio
//! (`gobby.config.feature_base`) they share with every `*.candidates` key.

use std::collections::BTreeSet;

use num_bigint::BigInt;

use super::{Port, field, map_text, set, text};
use crate::json::{Json, py_eq};
use crate::pystr::{casefold, lower, repr, strip};

const AI: &str = "gobby.config.ai.";
const FEATURE: &str = "gobby.config.feature_base.FeatureCandidateConfig.";

pub(super) fn lookup(name: &str) -> Option<Port> {
    if let Some(function) = name.strip_prefix(FEATURE) {
        let port: Port = match function {
            "coerce_legacy_candidate" => coerce_legacy_candidate,
            "validate_candidate_label" => validate_candidate_label,
            "normalize_reasoning_effort" => normalize_reasoning_effort,
            _ => return None,
        };
        return Some(port);
    }
    let port: Port = match name.strip_prefix(AI)? {
        "GenerationEndpointConfig.validate_endpoint" => validate_endpoint,
        "GenerationConfig.reject_removed_local_config" => reject_removed_local_config,
        "GenerationConfig.validate_endpoint_names" => validate_endpoint_names,
        "GenerationConfig.clamp_candidate_timeouts" => clamp_candidate_timeouts,
        "GenerationConfig.validate_profile_defaults" => validate_profile_defaults,
        "ModelMetadataAlias.normalize_source_key" => normalize_source_key,
        "ModelMetadataAlias.validate_target" => validate_target,
        "_DecisionConsumerConfig.require_evaluation_for_enforce" => require_evaluation_for_enforce,
        "CascadeConsumerConfig.validate_accept_band" => validate_accept_band,
        "DecisionEndpointConfig.validate_decisions" => validate_decisions,
        "DecisionOverrides.drop_unset_entries" => drop_unset_entries,
        "DecisionsConfig.validate_routes" => validate_routes,
        "AIConfig.validate_model_metadata_aliases" => validate_model_metadata_aliases,
        _ => return None,
    };
    Some(port)
}

fn error<T>(message: impl Into<String>) -> Result<T, String> {
    Err(message.into())
}

/// A validated `str` field's text; empty for null.
fn str_field<'a>(object: &'a Json, name: &str) -> &'a str {
    text(field(object, name)).unwrap_or("")
}

/// A validated `float` (or `int`) field.
fn number(object: &Json, name: &str) -> f64 {
    match field(object, name) {
        Json::Float(number) => *number,
        Json::Int(digits) => digits.parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

/// A validated `int` field; `None` for null.
fn integer(object: &Json, name: &str) -> Option<BigInt> {
    match field(object, name) {
        Json::Int(digits) => digits.parse().ok(),
        _ => None,
    }
}

/// `GenerationEndpointConfig.validate_endpoint`: endpoint URL and model are set.
fn validate_endpoint(endpoint: &Json) -> Result<Json, String> {
    if strip(str_field(endpoint, "api_base")).is_empty() {
        return error("api_base must be set for generation endpoints");
    }
    if strip(str_field(endpoint, "model")).is_empty() {
        return error("model must be set for generation endpoints");
    }
    if str_field(endpoint, "wire_api") == "responses"
        && str_field(endpoint, "protocol") != "openai-compatible"
    {
        return error("wire_api='responses' requires protocol='openai-compatible'");
    }
    Ok(endpoint.clone())
}

/// `GenerationConfig.reject_removed_local_config` (before the model).
fn reject_removed_local_config(value: &Json) -> Result<Json, String> {
    if let Json::Object(entries) = value
        && entries.iter().any(|(key, _)| key == "local")
    {
        return error(
            "ai.generation.local.* has been removed; replace it with ai.generation.endpoints.*",
        );
    }
    Ok(value.clone())
}

/// `_GENERATION_ENDPOINT_NAME_RE.fullmatch(name)`: `^[a-z0-9][a-z0-9_-]*$`.
fn endpoint_name_matches(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

/// `GenerationConfig.validate_endpoint_names` on the `endpoints` dict.
fn validate_endpoint_names(endpoints: &Json) -> Result<Json, String> {
    if let Json::Object(entries) = endpoints {
        let invalid: Vec<String> = entries
            .iter()
            .filter(|(name, _)| !endpoint_name_matches(name))
            .map(|(name, _)| repr(name))
            .collect();
        if !invalid.is_empty() {
            return error(format!(
                "generation endpoint names must match [a-z0-9][a-z0-9_-]*: {}",
                invalid.join(", ")
            ));
        }
    }
    Ok(endpoints.clone())
}

/// `GenerationConfig.clamp_candidate_timeouts`: candidate caps at most the attempt
/// budget (Python also logs a warning).
fn clamp_candidate_timeouts(config: &Json) -> Result<Json, String> {
    let budget = number(config, "timeout_seconds");
    let mut clamped = config.clone();
    for name in ["candidate_timeout_seconds", "cli_candidate_timeout_seconds"] {
        if number(config, name) > budget {
            set(&mut clamped, name, field(config, "timeout_seconds").clone());
        }
    }
    Ok(clamped)
}

/// `GenerationConfig.validate_profile_defaults`: each profile's candidates, already
/// `FeatureCandidateConfig` dumps, normalized and deduplicated.
fn validate_profile_defaults(defaults: &Json) -> Result<Json, String> {
    let Json::Object(profiles) = defaults else {
        return Ok(defaults.clone());
    };
    let profiles = profiles
        .iter()
        .map(|(profile, candidates)| {
            let deduped = match candidates {
                Json::Array(candidates) => Json::Array(dedupe_normalized_candidates(candidates)),
                other => other.clone(),
            };
            (profile.clone(), deduped)
        })
        .collect();
    Ok(Json::Object(profiles))
}

/// `_dedupe_normalized_candidates`: the first of each normalized label.
fn dedupe_normalized_candidates(candidates: &[Json]) -> Vec<Json> {
    let mut seen = BTreeSet::new();
    let mut kept = Vec::new();
    for candidate in candidates {
        let normalized = normalize_feature_candidate(str_field(candidate, "candidate"));
        if !seen.insert(normalized.clone()) {
            continue;
        }
        let mut copy = candidate.clone();
        set(&mut copy, "candidate", Json::Str(normalized));
        kept.push(copy);
    }
    kept
}

const CLAUDE_FAMILY_ALIASES: [&str; 2] = ["haiku", "sonnet"];

/// `normalize_feature_candidate` of a label: Claude model names fold to their family.
fn normalize_feature_candidate(label: &str) -> String {
    let Ok((provider, model)) = parse_feature_candidate_label(label) else {
        return label.to_string();
    };
    if provider != "claude" {
        return label.to_string();
    }
    let model_label = lower(strip(&model));
    if CLAUDE_FAMILY_ALIASES.contains(&model_label.as_str()) {
        return format!("{provider}/{model_label}");
    }
    if (model_label.starts_with("claude-") || model_label.starts_with("claude_"))
        && let Some(token) = model_label
            .split(['-', '_'])
            .skip(1)
            .find(|token| CLAUDE_FAMILY_ALIASES.contains(token))
    {
        return format!("{provider}/{token}");
    }
    label.to_string()
}

/// `_parse_feature_candidate_label`: the stripped provider and model.
fn parse_feature_candidate_label(candidate: &str) -> Result<(String, String), String> {
    let (provider, model) = candidate.split_once('/').unwrap_or((candidate, ""));
    if strip(provider).starts_with("local:") {
        return error(format!(
            "{} uses the removed local: selector; replace it with endpoint:*",
            repr(candidate)
        ));
    }
    if !candidate.contains('/') || strip(provider).is_empty() || strip(model).is_empty() {
        return error(format!(
            "feature candidate must use provider/model format: {}",
            repr(candidate)
        ));
    }
    Ok((strip(provider).to_string(), strip(model).to_string()))
}

/// `FeatureCandidateConfig.coerce_legacy_candidate` (before the model): a bare
/// string is the candidate label.
fn coerce_legacy_candidate(value: &Json) -> Result<Json, String> {
    Ok(match value {
        Json::Str(label) => Json::Object(vec![("candidate".to_string(), Json::Str(label.clone()))]),
        other => other.clone(),
    })
}

/// `FeatureCandidateConfig.validate_candidate_label`.
fn validate_candidate_label(value: &Json) -> Result<Json, String> {
    map_text(value, |label| {
        parse_feature_candidate_label(label).map(|(provider, model)| format!("{provider}/{model}"))
    })
}

/// `FeatureCandidateConfig.normalize_reasoning_effort` (before the field).
fn normalize_reasoning_effort(value: &Json) -> Result<Json, String> {
    match value {
        Json::Null => Ok(Json::Null),
        Json::Str(effort) => Ok(match lower(strip(effort)) {
            normalized if normalized.is_empty() => Json::Null,
            normalized => Json::Str(normalized),
        }),
        _ => error("reasoning_effort must be a string, 'auto', or null"),
    }
}

/// `ModelMetadataAlias.normalize_source_key` on `provider` and `provider_model_id`.
fn normalize_source_key(value: &Json) -> Result<Json, String> {
    map_text(value, |source| match casefold(strip(source)) {
        normalized if normalized.is_empty() => {
            error("model metadata alias source fields must not be blank")
        }
        normalized => Ok(normalized),
    })
}

/// `ModelMetadataAlias.validate_target`.
fn validate_target(value: &Json) -> Result<Json, String> {
    map_text(value, |target| match strip(target) {
        "" => error("model metadata alias target must not be blank"),
        normalized => Ok(normalized.to_string()),
    })
}

/// `_DecisionConsumerConfig.require_evaluation_for_enforce`.
fn require_evaluation_for_enforce(consumer: &Json) -> Result<Json, String> {
    if str_field(consumer, "mode") == "enforce"
        && (field(consumer, "evaluated_model") == &Json::Null
            || field(consumer, "evaluated_backend") == &Json::Null)
    {
        return error(
            "enforce mode requires evaluated_model and evaluated_backend from a recorded evaluation",
        );
    }
    Ok(consumer.clone())
}

/// `CascadeConsumerConfig.validate_accept_band`.
fn validate_accept_band(consumer: &Json) -> Result<Json, String> {
    if number(consumer, "accept_below") >= number(consumer, "accept_above") {
        return error("accept_below must be less than accept_above");
    }
    Ok(consumer.clone())
}

const LONG_CONTEXT_TOKENS: u32 = 262_144;

/// `_DECISIONS_BACKEND_MAX_STATE_TOKENS`.
fn default_state_tokens(wire_api: &str) -> Option<u32> {
    match wire_api {
        "systemone" | "workers-ai" => Some(65_536),
        "openrouter-decisions" => Some(64_000),
        _ => None,
    }
}

/// `DecisionEndpointConfig.validate_decisions` with its `resolved_backend_*` limits.
fn validate_decisions(endpoint: &Json) -> Result<Json, String> {
    let wire_api = str_field(endpoint, "wire_api");
    let long_context = matches!(field(endpoint, "long_context"), Json::Bool(true));
    let state_tokens = match integer(endpoint, "backend_max_state_tokens") {
        Some(explicit) => explicit,
        None if long_context => BigInt::from(LONG_CONTEXT_TOKENS),
        None => BigInt::from(
            default_state_tokens(wire_api)
                .ok_or_else(|| format!("no backend state limit for wire_api {}", repr(wire_api)))?,
        ),
    };
    let question_tokens = match integer(endpoint, "backend_max_question_tokens") {
        Some(explicit) => Some(explicit),
        None if long_context => Some(BigInt::from(LONG_CONTEXT_TOKENS)),
        None => (wire_api == "openrouter-decisions").then(|| BigInt::from(32_000)),
    };
    if long_context && wire_api == "workers-ai" {
        return error("long_context requires systemone or openrouter-decisions");
    }
    if wire_api == "openrouter-decisions"
        && !long_context
        && (state_tokens > BigInt::from(64_000)
            || question_tokens.is_some_and(|question| question > BigInt::from(32_000)))
    {
        return error("larger OpenRouter context limits require long_context=true");
    }
    let model = field(endpoint, "model");
    if field(endpoint, "api_base") != &Json::Null && model == &Json::Null {
        return error("model is required when api_base is set");
    }
    if wire_api == "workers-ai"
        && let Json::Str(model) = model
        && model != "clef"
        && model != "clef-flash"
    {
        return error("workers-ai model must be clef or clef-flash");
    }
    let max_input = integer(endpoint, "max_input_tokens").unwrap_or_default();
    if max_input >= state_tokens {
        return error(format!(
            "max_input_tokens must be below backend_max_state_tokens ({state_tokens})"
        ));
    }
    if let Some(max_request_bytes) = integer(endpoint, "max_request_bytes")
        && max_input * 4 + 3 > max_request_bytes
    {
        return error("max_request_bytes must be at least 4 * max_input_tokens + 3");
    }
    if str_field(endpoint, "identity_contract") == "model_card" && wire_api != "systemone" {
        return error("identity_contract model_card requires wire_api systemone");
    }
    Ok(endpoint.clone())
}

/// `DECISION_KINDS`.
const DECISION_KINDS: [&str; 4] = ["choice", "noul", "score", "box"];

/// `DecisionOverrides.drop_unset_entries`: an all-default entry means no entry.
fn drop_unset_entries(overrides: &Json) -> Result<Json, String> {
    let unset = crate::validation::validate_model(
        "gobby.config.ai.DecisionEndpointConfig",
        &Json::Object(Vec::new()),
    )
    .map_err(|refusal| refusal.to_string())?;
    let mut kept = overrides.clone();
    for kind in DECISION_KINDS {
        if py_eq(field(overrides, kind), &unset) {
            set(&mut kept, kind, Json::Null);
        }
    }
    Ok(kept)
}

/// `DECISION_WIRES[kind]`, sorted.
fn decision_wires(kind: &str) -> &'static [&'static str] {
    match kind {
        "box" => &["openrouter-decisions"],
        _ => &["openrouter-decisions", "systemone", "workers-ai"],
    }
}

/// `DecisionsConfig.validate_routes`: every override names a backend that serves it.
fn validate_routes(decisions: &Json) -> Result<Json, String> {
    let overrides = field(decisions, "overrides");
    for kind in DECISION_KINDS {
        let entry = field(overrides, kind);
        if entry == &Json::Null {
            continue;
        }
        if field(entry, "api_base") == &Json::Null || field(entry, "model") == &Json::Null {
            return error(format!("overrides.{kind} needs api_base and model"));
        }
        let wire_api = str_field(entry, "wire_api");
        let serving = decision_wires(kind);
        if !serving.contains(&wire_api) {
            return error(format!(
                "{kind} cannot run on wire_api {}; route {kind} to a backend that can serve it: {}",
                repr(wire_api),
                serving.join(", ")
            ));
        }
    }
    Ok(decisions.clone())
}

/// `AIConfig.validate_model_metadata_aliases`: one alias per normalized source.
fn validate_model_metadata_aliases(config: &Json) -> Result<Json, String> {
    if let Json::Array(aliases) = field(config, "model_metadata_aliases") {
        let mut keys = BTreeSet::new();
        for alias in aliases {
            let (provider, model) = (
                str_field(alias, "provider"),
                str_field(alias, "provider_model_id"),
            );
            if !keys.insert((provider, model)) {
                return error(format!(
                    "duplicate model metadata alias source: {provider}/{model}"
                ));
            }
        }
    }
    Ok(config.clone())
}

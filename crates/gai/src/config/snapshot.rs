//! Building an [`AiConfigSnapshot`] from one active-state revision.

use std::collections::BTreeMap;

use gobby_core::config::is_secret_reference_key;
use gobby_runtime::config::{ActiveState, SealedBinding};
use gobby_runtime::json::Json;
use gobby_runtime::validation::candidate::{
    LocatedError, LocatedTreeError, document_candidate_located,
};

use super::{AiConfigSnapshot, ConfigError, ConfigViolation, DecisionKind, DecisionRoute};

/// What a stored secret reference starts with.
const REFERENCE: &str = "$secret:";
/// The text the validator sees in place of a secret reference. Python validates the
/// plaintext; a reference field's own validators accept any string.
const REFERENCE_STANDIN: &str = "[secret reference]";
/// The configuration roots the AI family reads: `ai.*` (the AI namespace and the
/// embeddings) and `voice.*` (the audio capabilities).
const ROOTS: [&str; 2] = ["ai.", "voice."];
/// The FeatureDefaultConfig sections, in DaemonConfig's field traversal order.
/// Only their profile and candidates values enter the AI snapshot.
const FEATURE_SECTIONS: [&str; 16] = [
    "session_summary",
    "gobby-tasks.expansion",
    "gobby-tasks.validation",
    "recommend_tools",
    "tool_summarizer",
    "import_mcp_server",
    "memory.kg",
    "memory.dream",
    "session_feedback.review",
    "project_verification_synthesis",
    "pipelines.prompt_step",
    "chat",
    "merge_resolution",
    "skill_description",
    "code_index.symbol_summary",
    "code_index.community_label",
];

fn is_feature_key(key: &str) -> bool {
    key.rsplit_once('.').is_some_and(|(section, leaf)| {
        matches!(leaf, "profile" | "candidates") && FEATURE_SECTIONS.contains(&section)
    })
}

pub(super) fn reads_key(key: &str) -> bool {
    ROOTS.iter().any(|root| key.starts_with(root)) || is_feature_key(key)
}

#[cfg(test)]
#[test]
fn external_feature_keys_are_exact_non_secret_contract_keys() {
    let contract: serde_json::Value = serde_json::from_str(include_str!(
        "../../../gcore/assets/config/runtime_config_contract.json"
    ))
    .unwrap();
    let keys = contract["exactKeys"].as_array().unwrap();
    let mut admitted = 0;
    for spec in keys {
        let key = spec["key"].as_str().unwrap();
        if key.ends_with(".candidates") || key.ends_with(".profile") {
            assert!(is_feature_key(key), "missing feature key {key}");
        }
        if is_feature_key(key) {
            assert_eq!(spec["secrecy"], "none", "{key}");
            admitted += 1;
        }
    }
    assert_eq!(admitted, FEATURE_SECTIONS.len() * 2);
    for section in FEATURE_SECTIONS {
        for leaf in ["profile", "candidates"] {
            let key = format!("{section}.{leaf}");
            assert!(keys.iter().any(|spec| spec["key"] == key));
        }
        assert!(!is_feature_key(&format!("{section}.api_key")));
        assert!(!is_feature_key(&format!("{section}.candidates.other")));
    }
}

/// pydantic's prefix on a validator's own message, which Python's config surfaces drop.
const VALUE_ERROR: &str = "Value error, ";

/// One secret reference of the captured revision and its sealed binding, if any.
pub(super) struct Reference {
    pub(super) reference: String,
    pub(super) binding: Option<SealedBinding>,
}

pub(super) struct Parts {
    pub(super) tree: Json,
    pub(super) references: BTreeMap<String, Reference>,
    pub(super) literals: BTreeMap<String, String>,
}

/// Validates the AI roots and external feature keys of `active` as Python's
/// `DaemonConfig` and keeps every secret reference with its own revision's binding.
pub(super) fn parts(active: ActiveState) -> Result<Parts, ConfigError> {
    let ActiveState { document, .. } = active;
    let mut bindings = document.active_bindings;
    let mut values = Vec::new();
    let mut references = BTreeMap::new();
    let mut literals = BTreeMap::new();
    for (key, value) in &document.active_values {
        if !reads_key(key) {
            continue;
        }
        let value = Json::from(value);
        let value = match value {
            Json::Str(text) if is_secret_reference_key(key) => {
                if text.starts_with(REFERENCE) {
                    let binding = bindings.remove(key);
                    references.insert(
                        key.clone(),
                        Reference {
                            reference: text,
                            binding,
                        },
                    );
                } else {
                    literals.insert(key.clone(), text);
                }
                Json::Str(REFERENCE_STANDIN.to_owned())
            }
            other => other,
        };
        values.push((key.clone(), value));
    }
    let tree = document_candidate_located(&values).map_err(refusal)?;
    Ok(Parts {
        tree,
        references,
        literals,
    })
}

fn refusal(error: LocatedTreeError) -> ConfigError {
    match error {
        LocatedTreeError::Invalid(errors) => {
            ConfigError::Invalid(errors.into_iter().map(violation).collect())
        }
        LocatedTreeError::Integrity(message) | LocatedTreeError::Unported(message) => {
            ConfigError::Invalid(vec![ConfigViolation {
                key: String::new(),
                message: scrub(message),
            }])
        }
    }
}

/// The config key of a `DaemonConfig` location: `embeddings` is stored under `ai.`, and
/// every other AI root is stored at its own path.
fn violation(error: LocatedError) -> ConfigViolation {
    let key = if error.loc == "embeddings" || error.loc.starts_with("embeddings.") {
        format!("ai.{}", error.loc)
    } else {
        error.loc
    };
    let message = error
        .message
        .strip_prefix(VALUE_ERROR)
        .map(str::to_owned)
        .unwrap_or(error.message);
    ConfigViolation {
        key,
        message: scrub(message),
    }
}

/// Removes the one validator text that echoes its input: urllib's NFKC netloc refusal
/// prints the netloc, which can hold userinfo.
fn scrub(message: String) -> String {
    const OPEN: &str = "netloc '";
    const CLOSE: &str = "' contains invalid characters";
    match (message.find(OPEN), message.rfind(CLOSE)) {
        (Some(start), Some(end)) if start + OPEN.len() <= end => format!(
            "{}[redacted]{}",
            &message[..start + OPEN.len()],
            &message[end..]
        ),
        _ => message,
    }
}

pub(super) fn field<'a>(value: &'a Json, name: &str) -> &'a Json {
    match value {
        Json::Object(entries) => entries
            .iter()
            .find(|(key, _)| key == name)
            .map_or(&Json::Null, |(_, item)| item),
        _ => &Json::Null,
    }
}

pub(super) fn text(value: &Json) -> Option<&str> {
    match value {
        Json::Str(text) => Some(text),
        _ => None,
    }
}

pub(super) fn unsigned(value: &Json) -> Option<u32> {
    match value {
        Json::Int(digits) => digits.parse().ok(),
        _ => None,
    }
}

/// Python's `_DECISION_PROVIDERS`.
fn decision_provider(wire_api: &str) -> Option<&'static str> {
    match wire_api {
        "systemone" => Some("systemone"),
        "openrouter-decisions" => Some("openrouter"),
        "workers-ai" => Some("cloudflare"),
        _ => None,
    }
}

/// Python's `DECISION_WIRES`: box needs image input, which only OpenRouter's wire carries.
fn decision_wires(kind: DecisionKind) -> &'static [&'static str] {
    match kind {
        DecisionKind::Box => &["openrouter-decisions"],
        _ => &["openrouter-decisions", "systemone", "workers-ai"],
    }
}

fn kind_name(kind: DecisionKind) -> &'static str {
    match kind {
        DecisionKind::Choice => "choice",
        DecisionKind::Noul => "noul",
        DecisionKind::Score => "score",
        DecisionKind::Box => "box",
    }
}

impl AiConfigSnapshot {
    /// Effective per-feature candidates in Python's registry traversal order.
    pub(crate) fn feature_candidates(&self) -> Vec<&str> {
        let mut candidates = Vec::new();
        for section in FEATURE_SECTIONS {
            let value = section.split('.').fold(&self.tree, |tree, segment| {
                // Runtime keys use this alias; the validated tree uses the field name.
                field(
                    tree,
                    if segment == "gobby-tasks" {
                        "gobby_tasks"
                    } else {
                        segment
                    },
                )
            });
            if let Json::Array(entries) = field(value, "candidates") {
                candidates.extend(
                    entries
                        .iter()
                        .filter_map(|entry| text(field(entry, "candidate"))),
                );
            }
        }
        candidates
    }

    pub(crate) fn embedding_status_fields(&self) -> Option<(&str, bool, u32)> {
        let embeddings = field(&self.tree, "embeddings");
        let model = text(field(embeddings, "model"))?;
        let api_base = text(field(embeddings, "api_base"));
        let dim = unsigned(field(embeddings, "dim"))?;
        Some((
            model,
            api_base.is_some_and(|base| !base.trim().is_empty()),
            dim,
        ))
    }

    /// The configured embeddings `api_base` as scheme, host, port and path only
    /// (S4 row 15), or None when unset or empty, where Python's `or` falls back to
    /// the cloud endpoint. The raw URL never leaves the snapshot.
    pub(crate) fn embedding_display_endpoint(&self) -> Option<String> {
        text(field(field(&self.tree, "embeddings"), "api_base"))
            .filter(|base| !base.is_empty())
            .map(crate::registry::display_api_base)
    }

    pub(crate) fn default_decision_provider(&self) -> &'static str {
        let decisions = field(field(&self.tree, "ai"), "decisions");
        text(field(decisions, "wire_api"))
            .and_then(decision_provider)
            .unwrap_or("systemone")
    }

    pub(crate) fn decision_uses_override(&self, kind: DecisionKind) -> bool {
        let decisions = field(field(&self.tree, "ai"), "decisions");
        *field(field(decisions, "overrides"), kind_name(kind)) != Json::Null
    }
}

fn decision_endpoint(decisions: &Json, kind: DecisionKind) -> Option<&Json> {
    // `DecisionsConfig.endpoint_for`: the override, else the default when it has a base.
    let override_entry = field(field(decisions, "overrides"), kind_name(kind));
    if *override_entry != Json::Null {
        Some(override_entry)
    } else if *field(decisions, "api_base") != Json::Null {
        Some(decisions)
    } else {
        None
    }
}

/// Python's `_decision_route` over the validated `ai.decisions` tree.
pub(super) fn decision_route(decisions: &Json, kind: DecisionKind) -> DecisionRoute {
    let name = kind_name(kind);
    let unserved = || DecisionRoute::Unavailable {
        reason: format!("no decisions endpoint serves {name}"),
    };
    let Some(endpoint) = decision_endpoint(decisions, kind) else {
        return unserved();
    };
    let Some(model) = text(field(endpoint, "model")) else {
        return unserved();
    };
    let wire_api = text(field(endpoint, "wire_api")).unwrap_or_default();
    let serving = decision_wires(kind);
    if !serving.contains(&wire_api) {
        return DecisionRoute::Unavailable {
            reason: format!(
                "{name} cannot run on wire_api {}; route {name} to a backend that can serve it: {}",
                gobby_runtime::pystr::repr(wire_api),
                serving.join(", ")
            ),
        };
    }
    match (
        decision_provider(wire_api),
        unsigned(field(endpoint, "max_input_tokens")),
    ) {
        (Some(provider), Some(max_input_tokens)) => DecisionRoute::Available {
            provider: provider.to_owned(),
            wire_api: wire_api.to_owned(),
            model: model.to_owned(),
            max_input_tokens,
        },
        _ => unserved(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecisionWire {
    SystemOne,
    OpenRouter,
    Workers,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecisionIdentity {
    ResponseVersion,
    ModelCard,
}

#[derive(Clone, Copy)]
pub(crate) struct DecisionEndpoint<'a> {
    settings: &'a Json,
    pub(crate) wire: DecisionWire,
    pub(crate) identity: Option<DecisionIdentity>,
    pub(crate) long_context: bool,
    pub(crate) base: &'a str,
    pub(crate) model: &'a str,
    pub(crate) timeout: std::time::Duration,
    pub(crate) failure_cooldown_seconds: f64,
    pub(crate) max_input_tokens: u32,
    pub(crate) max_request_bytes: Option<u32>,
    pub(crate) max_question_tokens: Option<u32>,
    pub(crate) max_state_tokens: u32,
}

impl DecisionEndpoint<'_> {
    pub(crate) fn same_settings(&self, other: &Self) -> bool {
        fn matches_settings(left: &Json, right: &Json) -> bool {
            let Json::Object(fields) = left else {
                return false;
            };
            fields
                .iter()
                .all(|(key, value)| key == "overrides" || value == field(right, key))
        }
        matches_settings(self.settings, other.settings)
            && matches_settings(other.settings, self.settings)
    }
}

impl AiConfigSnapshot {
    pub(crate) fn decision_endpoint(&self, kind: DecisionKind) -> Option<DecisionEndpoint<'_>> {
        let decisions = field(field(&self.tree, "ai"), "decisions");
        let settings = decision_endpoint(decisions, kind)?;
        let wire_api = text(field(settings, "wire_api"))?;
        let long_context = field(settings, "long_context") == &Json::Bool(true);
        if !decision_wires(kind).contains(&wire_api)
            || *field(settings, "api_key") != Json::Null
            || (long_context && !matches!(wire_api, "systemone" | "openrouter-decisions"))
        {
            return None;
        }
        let model = text(field(settings, "model"))?;
        let wire = match (wire_api, kind) {
            ("systemone", _) => DecisionWire::SystemOne,
            ("openrouter-decisions", DecisionKind::Choice | DecisionKind::Box) => {
                DecisionWire::OpenRouter
            }
            ("workers-ai", _) if matches!(model, "clef" | "clef-flash") => DecisionWire::Workers,
            _ => return None,
        };
        let identity = match field(settings, "identity_contract") {
            Json::Null => None,
            Json::Str(contract) if contract == "response_version" => {
                Some(DecisionIdentity::ResponseVersion)
            }
            Json::Str(contract) if contract == "model_card" && wire == DecisionWire::SystemOne => {
                Some(DecisionIdentity::ModelCard)
            }
            _ => return None,
        };
        let long_context_tokens = long_context.then_some(262_144);
        Some(DecisionEndpoint {
            settings,
            wire,
            identity,
            long_context,
            base: text(field(settings, "api_base"))?,
            model,
            timeout: std::time::Duration::try_from_secs_f64(seconds(field(
                settings,
                "timeout_seconds",
            ))?)
            .ok()?,
            failure_cooldown_seconds: seconds(field(settings, "failure_cooldown_seconds"))?,
            max_input_tokens: unsigned(field(settings, "max_input_tokens"))?,
            max_request_bytes: unsigned(field(settings, "max_request_bytes")),
            max_question_tokens: unsigned(field(settings, "backend_max_question_tokens"))
                .or(long_context_tokens)
                .or(match wire {
                    DecisionWire::SystemOne | DecisionWire::Workers => None,
                    DecisionWire::OpenRouter => Some(32000),
                }),
            max_state_tokens: unsigned(field(settings, "backend_max_state_tokens"))
                .or(long_context_tokens)
                .unwrap_or(match wire {
                    DecisionWire::SystemOne | DecisionWire::Workers => 65536,
                    DecisionWire::OpenRouter => 64000,
                }),
        })
    }
}

fn seconds(value: &Json) -> Option<f64> {
    match value {
        Json::Float(seconds) => Some(*seconds),
        Json::Int(seconds) => seconds.parse().ok(),
        _ => None,
    }
}

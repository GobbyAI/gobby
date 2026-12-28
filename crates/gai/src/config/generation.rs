//! Read access to the snapshot's generation configuration.

use std::collections::BTreeMap;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::sync::LazyLock;

use gobby_runtime::json::Json;
use gobby_runtime::validation::validate_model;

use super::snapshot::{field, text};
use super::{AiConfigSnapshot, BindingError, SecretSource};

const PROFILE_TIERS: [&str; 3] = ["feature_low", "feature_mid", "feature_high"];

// Read the Python-authored defaults through the same carrier that validates feature settings.
static DEFAULT_CANDIDATES: LazyLock<[Vec<GenerationCandidate>; PROFILE_TIERS.len()]> =
    LazyLock::new(|| PROFILE_TIERS.map(default_candidates));

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationCandidate {
    pub candidate: String,
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct GenerationEndpoint {
    pub protocol: String,
    pub wire_api: String,
    pub api_base: String,
    pub model: String,
    pub tool_chat: bool,
    pub probed_model: Option<String>,
    pub input_modalities: Option<Vec<String>>,
    pub probed_json: Option<bool>,
    pub probed_tools: Option<bool>,
}

impl fmt::Debug for GenerationEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GenerationEndpoint")
            .field("protocol", &self.protocol)
            .field("wire_api", &self.wire_api)
            .field("api_base", &"[redacted]")
            .field("model", &self.model)
            .field("tool_chat", &self.tool_chat)
            .field("probed_model", &self.probed_model)
            .field("input_modalities", &self.input_modalities)
            .field("probed_json", &self.probed_json)
            .field("probed_tools", &self.probed_tools)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GenerationBudgets {
    pub timeout_seconds: f64,
    pub candidate_timeout_seconds: f64,
    pub cli_candidate_timeout_seconds: f64,
    pub spawn_cold_max_concurrency: u64,
}

impl AiConfigSnapshot {
    fn generation_config(&self) -> &Json {
        field(field(&self.tree, "ai"), "generation")
    }

    /// The effective candidate list for every generation tier, in preference order.
    pub fn generation_profiles(&self) -> BTreeMap<String, Vec<GenerationCandidate>> {
        let overrides = field(self.generation_config(), "profile_defaults");
        PROFILE_TIERS
            .into_iter()
            .zip(DEFAULT_CANDIDATES.iter())
            .map(|(tier, defaults)| {
                let candidates =
                    profile_candidates(field(overrides, tier)).unwrap_or_else(|| defaults.clone());
                (tier.to_owned(), candidates)
            })
            .collect()
    }

    /// The effective profile and candidates of a validated top-level feature section.
    pub(crate) fn generation_feature(
        &self,
        section: &str,
    ) -> Option<(&str, Vec<GenerationCandidate>)> {
        let feature = field(&self.tree, section);
        Some((
            text(field(feature, "profile"))?,
            profile_candidates(field(feature, "candidates"))?,
        ))
    }

    /// Endpoint settings with credential access kept on the separate key accessor.
    pub fn generation_endpoints(&self) -> BTreeMap<String, GenerationEndpoint> {
        self.generation_endpoints_in_order().into_iter().collect()
    }

    /// The endpoint settings in configured order, as Python iterates its endpoints mapping.
    pub fn generation_endpoints_in_order(&self) -> Vec<(String, GenerationEndpoint)> {
        let Json::Object(endpoints) = field(self.generation_config(), "endpoints") else {
            return Vec::new();
        };
        endpoints
            .iter()
            .map(|(name, endpoint)| (name.clone(), generation_endpoint(endpoint)))
            .collect()
    }

    /// The validated attempt and candidate budgets, expressed in seconds.
    pub fn generation_budgets(&self) -> GenerationBudgets {
        let generation = self.generation_config();
        let Json::Int(concurrency) = field(generation, "spawn_cold_max_concurrency") else {
            unreachable!("validated generation config has an integer concurrency limit");
        };
        GenerationBudgets {
            timeout_seconds: seconds(generation, "timeout_seconds"),
            candidate_timeout_seconds: seconds(generation, "candidate_timeout_seconds"),
            cli_candidate_timeout_seconds: seconds(generation, "cli_candidate_timeout_seconds"),
            // Pydantic permits arbitrary positive integers. Saturate the native representation.
            spawn_cold_max_concurrency: concurrency.parse::<u64>().unwrap_or(u64::MAX),
        }
    }

    /// The named endpoint's API key from this snapshot's own binding. An unknown endpoint
    /// is unresolved, as Python raises for it; a known endpoint with no key has none.
    pub async fn generation_endpoint_key(
        &self,
        name: &str,
        secrets: &dyn SecretSource,
    ) -> Result<Option<String>, BindingError> {
        let key = format!("ai.generation.endpoints.{name}.api_key");
        let known = matches!(
            field(self.generation_config(), "endpoints"),
            Json::Object(endpoints) if endpoints.iter().any(|(endpoint, _)| endpoint == name)
        );
        if !known {
            return Err(BindingError::Unresolved { key });
        }
        self.secret_value(&key, secrets).await
    }

    /// Whether the snapshot configures a credential for the endpoint, without opening it.
    pub fn generation_endpoint_has_credential(&self, name: &str) -> bool {
        let key = format!("ai.generation.endpoints.{name}.api_key");
        self.literals.contains_key(&key) || self.references.contains_key(&key)
    }

    /// An opaque identity of the named endpoint's API key binding, keyed by `keys` so it
    /// compares only under the same keys. It changes with the literal key, the reference, or
    /// the fingerprint or presence of its binding, and never opens a secret. Every publication
    /// seals the same key to other bytes, so those do not count.
    pub(crate) fn generation_endpoint_key_identity(&self, name: &str, keys: &RandomState) -> u64 {
        let key = format!("ai.generation.endpoints.{name}.api_key");
        let mut hasher = keys.build_hasher();
        if let Some(literal) = self.literals.get(&key) {
            (0_u8, literal).hash(&mut hasher);
        } else if let Some(reference) = self.references.get(&key) {
            let binding = reference.binding.as_ref().map(|binding| {
                (
                    &binding.reference,
                    &binding.fingerprint,
                    binding.sealed.is_some(),
                )
            });
            (1_u8, &self.deployment_token, &reference.reference, binding).hash(&mut hasher);
        } else {
            2_u8.hash(&mut hasher);
        }
        hasher.finish()
    }
}

fn default_candidates(tier: &str) -> Vec<GenerationCandidate> {
    let config = Json::Object(vec![("profile".into(), Json::Str(tier.into()))]);
    let feature = validate_model("gobby.config.feature_base.FeatureDefaultConfig", &config)
        .expect("the runtime carrier defines the generation profile tiers");
    profile_candidates(field(&feature, "candidates"))
        .expect("the runtime carrier supplies the generation profile candidates")
}

fn profile_candidates(value: &Json) -> Option<Vec<GenerationCandidate>> {
    let Json::Array(candidates) = value else {
        return None;
    };
    Some(
        candidates
            .iter()
            .map(|candidate| GenerationCandidate {
                candidate: required_text(candidate, "candidate"),
                reasoning_effort: optional_text(candidate, "reasoning_effort"),
            })
            .collect(),
    )
}

fn generation_endpoint(endpoint: &Json) -> GenerationEndpoint {
    let input_modalities = match field(endpoint, "input_modalities") {
        Json::Array(modalities) => Some(
            modalities
                .iter()
                .map(|modality| {
                    text(modality)
                        .expect("validated input modality is a string")
                        .to_owned()
                })
                .collect(),
        ),
        _ => None,
    };
    GenerationEndpoint {
        protocol: required_text(endpoint, "protocol"),
        wire_api: required_text(endpoint, "wire_api"),
        api_base: required_text(endpoint, "api_base"),
        model: required_text(endpoint, "model"),
        tool_chat: matches!(field(endpoint, "tool_chat"), Json::Bool(true)),
        probed_model: optional_text(endpoint, "probed_model"),
        input_modalities,
        probed_json: optional_bool(endpoint, "probed_json"),
        probed_tools: optional_bool(endpoint, "probed_tools"),
    }
}

fn required_text(value: &Json, name: &str) -> String {
    text(field(value, name))
        .unwrap_or_else(|| panic!("validated generation config is missing {name}"))
        .to_owned()
}

fn optional_text(value: &Json, name: &str) -> Option<String> {
    text(field(value, name)).map(str::to_owned)
}

fn optional_bool(value: &Json, name: &str) -> Option<bool> {
    match field(value, name) {
        Json::Bool(value) => Some(*value),
        _ => None,
    }
}

fn seconds(value: &Json, name: &str) -> f64 {
    match field(value, name) {
        Json::Float(value) => *value,
        Json::Int(value) => value.parse().expect("validated generation timeout"),
        _ => unreachable!("validated generation config has a numeric {name}"),
    }
}

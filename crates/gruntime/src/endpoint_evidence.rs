//! Python's generation-endpoint probe-evidence guards (`src/gobby/config/values.py`).
//!
//! Probe evidence belongs to the activation route. A PATCH or document import may
//! clear it or resubmit it unchanged, and loses it when it changes the endpoint's
//! identity. A responses endpoint cannot be changed outside activation at all.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::json::{Json, py_eq};
use crate::pystr::repr;
use crate::validation::candidate::{SecretUpdate, StoredConfig};
use crate::validation::validate_model;

pub(crate) const PREFIX: &str = "ai.generation.endpoints.";
/// The endpoint model the runtime config validates each endpoint with.
const MODEL: &str = "gobby.config.ai.GenerationEndpointConfig";
const IDENTITY: [&str; 4] = ["protocol", "wire_api", "api_base", "model"];
const EVIDENCE: [&str; 4] = [
    "probed_model",
    "input_modalities",
    "probed_json",
    "probed_tools",
];

/// The request surface whose member paths and remedies a refusal names.
#[derive(Clone, Copy)]
pub(crate) enum Surface {
    /// `PATCH /api/config/values`, whose paths start at `values`.
    Values,
    /// A YAML document, whose paths start at `content`.
    Document,
}

impl Surface {
    fn root(self) -> &'static str {
        match self {
            Surface::Values => "values",
            Surface::Document => "content",
        }
    }
}

/// Python's `probe_required` `ConfigValuesError`, answered with status 422.
#[derive(Debug)]
pub(crate) struct ProbeRequired {
    message: String,
    path: Vec<String>,
    action: String,
}

impl ProbeRequired {
    /// `ConfigValuesError.public_body()`.
    pub(crate) fn body(&self) -> Value {
        json!({"error": {
            "code": "probe_required", "message": self.message, "path": self.path,
            "retryable": false, "action": self.action,
        }})
    }
}

/// The endpoint segment and field of an endpoint key.
fn endpoint_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix(PREFIX)?;
    Some(rest.split_once('.').unwrap_or((rest, "")))
}

fn activate(segment: &str) -> String {
    format!("/api/config/generation-endpoints/{segment}/activate")
}

fn located(surface: Surface, path: Vec<String>) -> Vec<String> {
    std::iter::once(surface.root().to_owned())
        .chain(path)
        .collect()
}

fn split(key: &str) -> Vec<String> {
    key.split('.').map(str::to_owned).collect()
}

fn lookup<'a>(entries: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    entries
        .iter()
        .find_map(|(name, value)| (name == key).then_some(value))
}

/// The stored endpoint `segment` as the runtime config resolves it.
struct Endpoint<'a> {
    stored: &'a StoredConfig,
    segment: &'a str,
    /// The validated endpoint model, defaults included; the stored fields alone when
    /// they do not validate.
    resolved: Vec<(String, Json)>,
}

impl<'a> Endpoint<'a> {
    fn new(stored: &'a StoredConfig, segment: &'a str) -> Self {
        let prefix = format!("{PREFIX}{segment}.");
        let fields: Vec<(String, Json)> = stored
            .overrides
            .iter()
            .filter_map(|(key, value)| {
                key.strip_prefix(&prefix)
                    .map(|field| (field.to_owned(), value.clone()))
            })
            .collect();
        let resolved = match validate_model(MODEL, &Json::Object(fields.clone())) {
            Ok(Json::Object(resolved)) => resolved,
            _ => fields,
        };
        Self {
            stored,
            segment,
            resolved,
        }
    }

    fn key(&self, field: &str) -> String {
        format!("{PREFIX}{}.{field}", self.segment)
    }

    fn field(&self, field: &str) -> Json {
        lookup(&self.resolved, field).cloned().unwrap_or(Json::Null)
    }

    /// The key a stored reference resolves to, never the reference itself.
    fn api_key(&self) -> Option<&str> {
        let key = self.key("api_key");
        match self.stored.value(&key)? {
            Json::Str(text) => match self.stored.bindings.get(&key) {
                Some(binding) => binding.plaintext.as_deref(),
                None => Some(text),
            },
            _ => None,
        }
    }
}

/// The endpoints the stored config defines.
fn stored_endpoints(stored: &StoredConfig) -> BTreeSet<&str> {
    stored
        .overrides
        .iter()
        .filter_map(|(key, _)| endpoint_key(key).map(|(segment, _)| segment))
        .collect()
}

/// `reject_unprobed_responses_endpoints`: every touched endpoint whose requested
/// `wire_api`, or else stored one, is `responses` requires activation. `paths` holds
/// the request path of each named key.
pub(crate) fn reject_unprobed(
    values: &[(String, Json)],
    unset: &BTreeSet<String>,
    paths: &BTreeMap<String, Vec<String>>,
    stored: &StoredConfig,
    surface: Surface,
) -> Result<(), ProbeRequired> {
    let touched: BTreeSet<&str> = values
        .iter()
        .map(|(key, _)| key.as_str())
        .chain(unset.iter().map(String::as_str))
        .filter_map(|key| endpoint_key(key).map(|(segment, _)| segment))
        .collect();
    let defined = stored_endpoints(stored);
    for segment in touched {
        let wire_key = format!("{PREFIX}{segment}.wire_api");
        let wire_api = match lookup(values, &wire_key) {
            Some(value) if *value != Json::Null => value.clone(),
            _ if defined.contains(segment) => Endpoint::new(stored, segment).field("wire_api"),
            _ => Json::Null,
        };
        if !matches!(&wire_api, Json::Str(text) if text == "responses") {
            continue;
        }
        let path = paths.get(&wire_key).cloned().unwrap_or_else(|| {
            ["ai", "generation", "endpoints", segment]
                .map(str::to_owned)
                .to_vec()
        });
        let name = repr(segment);
        let (message, action) = match surface {
            Surface::Values => (
                format!(
                    "Responses endpoint {name} must be saved through {}",
                    activate(segment)
                ),
                activate(segment),
            ),
            Surface::Document => (
                format!(
                    "Responses endpoint {name} must be probed and activated before YAML import"
                ),
                format!("Probe and activate endpoint {name} before importing YAML"),
            ),
        };
        return Err(ProbeRequired {
            message,
            path: located(surface, path),
            action,
        });
    }
    Ok(())
}

/// `reject_unverified_generation_endpoint_evidence`: a write may clear evidence or
/// repeat the stored evidence, never assert new evidence.
pub(crate) fn reject_unverified(
    values: &[(String, Json)],
    paths: &BTreeMap<String, Vec<String>>,
    stored: &StoredConfig,
    surface: Surface,
) -> Result<(), ProbeRequired> {
    for (key, value) in values {
        let Some((segment, field)) = endpoint_key(key) else {
            continue;
        };
        if !EVIDENCE.contains(&field)
            || *value == Json::Null
            || stored.value(key).is_some_and(|before| py_eq(value, before))
        {
            continue;
        }
        let path = paths.get(key).cloned().unwrap_or_else(|| split(key));
        let action = match surface {
            Surface::Values => activate(segment),
            Surface::Document => format!(
                "Re-import the exported evidence unchanged or activate endpoint {}",
                repr(segment)
            ),
        };
        return Err(ProbeRequired {
            message: format!(
                "Probe evidence {} for endpoint {} is activation-owned; save it through {}",
                repr(field),
                repr(segment),
                activate(segment),
            ),
            path: located(surface, path),
            action,
        });
    }
    Ok(())
}

/// `clear_stale_generation_endpoint_probe_evidence`: when a write changes a stored
/// endpoint's identity, sets its evidence keys to null in `values`, except keys
/// `unset` already removes. Returns the keys it cleared.
pub(crate) fn clear_stale(
    values: &mut Vec<(String, Json)>,
    stored: &StoredConfig,
    unset: &BTreeSet<String>,
    secrets: &[(String, SecretUpdate)],
) -> Vec<String> {
    let mut cleared = Vec::new();
    for segment in stored_endpoints(stored) {
        let endpoint = Endpoint::new(stored, segment);
        if !identity_changed(&endpoint, values, unset, secrets) {
            continue;
        }
        for field in EVIDENCE {
            let key = endpoint.key(field);
            if unset.contains(&key) {
                continue;
            }
            match values.iter_mut().find(|(name, _)| *name == key) {
                Some((_, value)) => *value = Json::Null,
                None => values.push((key.clone(), Json::Null)),
            }
            cleared.push(key);
        }
    }
    cleared
}

/// `_generation_endpoint_identity_changed`: identity compares the stored endpoint
/// with the written one after secret handling, so a resubmitted reference or the
/// resolved key is no change.
fn identity_changed(
    endpoint: &Endpoint<'_>,
    values: &[(String, Json)],
    unset: &BTreeSet<String>,
    secrets: &[(String, SecretUpdate)],
) -> bool {
    for field in IDENTITY {
        let key = endpoint.key(field);
        if unset.contains(&key) {
            return true;
        }
        if lookup(values, &key).is_some_and(|value| !py_eq(value, &endpoint.field(field))) {
            return true;
        }
    }
    let key = endpoint.key("api_key");
    if unset.contains(&key) {
        return endpoint.api_key().is_some();
    }
    if let Some((_, update)) = secrets.iter().find(|(name, _)| *name == key) {
        return endpoint.api_key() != Some(update.plaintext.as_str());
    }
    match lookup(values, &key) {
        None => false,
        Some(Json::Null) => endpoint.api_key().is_some(),
        Some(Json::Str(text)) if text.is_empty() => endpoint.api_key().is_some(),
        Some(raw) => {
            !endpoint
                .stored
                .value(&key)
                .is_some_and(|before| py_eq(raw, before))
                && !matches!(raw, Json::Str(text) if endpoint.api_key() == Some(text.as_str()))
        }
    }
}

use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::LocalContextRoute;

pub(crate) const CANONICAL_UNKNOWN: &str = "context_canonical_unknown";
pub(crate) const RUNTIME_UNKNOWN: &str = "context_runtime_unknown";
pub(crate) const INSTANCE_MISSING: &str = "context_instance_missing";
pub(crate) const IDENTITY_CONFLICT: &str = "context_identity_conflict";
pub(crate) const LIMIT_CONFLICT: &str = "context_limit_conflict";
pub(crate) const INVALID_METADATA: &str = "context_invalid_metadata";
pub(crate) const ENDPOINT_UNAVAILABLE: &str = "context_endpoint_unavailable";
pub(crate) const MODEL_NOT_FOUND: &str = "context_model_not_found";
pub(crate) const NOT_LOCAL: &str = "context_not_local";

pub(crate) type Diagnostics = BTreeSet<String>;
pub(crate) type Provenance = BTreeMap<String, String>;

/// One independently observed serving instance; duplicate catalog evidence is retained.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LocalContextInstance {
    pub model_id: String,
    pub instance_id: Option<String>,
    pub digest: Option<String>,
    pub canonical_limit: Option<i32>,
    pub runtime_limit: Option<i32>,
    pub provenance: Provenance,
    pub diagnostics: Diagnostics,
}

impl LocalContextInstance {
    pub(crate) fn new(model_id: &str) -> Self {
        Self {
            model_id: model_id.into(),
            instance_id: None,
            digest: None,
            canonical_limit: None,
            runtime_limit: None,
            provenance: Provenance::new(),
            diagnostics: Diagnostics::new(),
        }
    }
}

/// Persisted local context evidence, using the Python row's observation shape.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LocalContextObservation {
    pub machine_id: String,
    pub endpoint_id: String,
    pub configuration_fingerprint: String,
    pub provider: String,
    pub model_id: String,
    pub instance_id: Option<String>,
    pub digest: Option<String>,
    pub canonical_limit: Option<i32>,
    pub runtime_limit: Option<i32>,
    pub effective_limit: Option<i32>,
    pub observed_at: String,
    pub provenance: Provenance,
    pub diagnostics: Diagnostics,
    pub instances: Vec<LocalContextInstance>,
}

impl LocalContextObservation {
    pub(crate) fn new(route: &LocalContextRoute) -> Self {
        Self {
            machine_id: route.machine_id.clone(),
            endpoint_id: route.endpoint_id.clone(),
            configuration_fingerprint: route.fingerprint.clone(),
            provider: route.protocol.clone(),
            model_id: route.model_id.clone(),
            instance_id: route.instance_id.clone(),
            digest: None,
            canonical_limit: None,
            runtime_limit: None,
            effective_limit: None,
            observed_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false),
            provenance: Provenance::new(),
            diagnostics: Diagnostics::new(),
            instances: Vec::new(),
        }
    }

    pub(crate) fn matches_route(&self, route: &LocalContextRoute) -> bool {
        self.machine_id == route.machine_id
            && self.endpoint_id == route.endpoint_id
            && self.configuration_fingerprint == route.fingerprint
            && self.model_id == route.model_id
            && self.instance_id == route.instance_id
            && self.provider == route.protocol
    }

    pub(crate) fn calculate(&mut self) {
        self.runtime_limit = None;
        self.effective_limit = None;
        let eligible: Vec<_> = self
            .instances
            .iter()
            .filter(|instance| {
                self.instance_id.is_none() || self.instance_id == instance.instance_id
            })
            .collect();
        if eligible.is_empty() {
            self.diagnostics.insert(RUNTIME_UNKNOWN.into());
            if self.instance_id.is_some() {
                self.diagnostics.insert(INSTANCE_MISSING.into());
            }
            return;
        }
        let digests: BTreeSet<_> = eligible
            .iter()
            .filter_map(|i| i.digest.as_ref())
            .chain(self.digest.as_ref())
            .collect();
        if digests.len() > 1 || eligible.iter().any(|i| i.model_id != self.model_id) {
            self.diagnostics.insert(IDENTITY_CONFLICT.into());
        }
        let canonical_limits: BTreeSet<_> = eligible
            .iter()
            .filter_map(|i| i.canonical_limit)
            .chain(self.canonical_limit)
            .collect();
        if canonical_limits.len() > 1 {
            self.diagnostics.insert(LIMIT_CONFLICT.into());
        }
        let mut minimum = self.canonical_limit;
        let mut runtimes = Vec::new();
        for instance in &eligible {
            self.diagnostics
                .extend(instance.diagnostics.iter().cloned());
            let canonical = instance.canonical_limit.or(self.canonical_limit);
            if canonical.is_none() && matches!(self.provider.as_str(), "lmstudio" | "ollama") {
                self.diagnostics.insert(CANONICAL_UNKNOWN.into());
            }
            if let Some(limit) = instance.canonical_limit {
                minimum = Some(minimum.map_or(limit, |prior| prior.min(limit)));
            }
            if let Some(runtime) = instance.runtime_limit {
                runtimes.push(runtime);
                minimum = Some(minimum.map_or(runtime, |prior| prior.min(runtime)));
                if canonical.is_some_and(|limit| runtime > limit) {
                    self.diagnostics.insert(LIMIT_CONFLICT.into());
                }
            } else {
                self.diagnostics.insert(RUNTIME_UNKNOWN.into());
            }
        }
        if runtimes.len() == eligible.len() {
            self.runtime_limit = runtimes.into_iter().min();
        }
        if self
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic == LIMIT_CONFLICT)
        {
            self.effective_limit = minimum;
        }
    }
}

pub(crate) fn positive_limit(value: &Value) -> Option<i32> {
    let limit = if let Some(text) = value.as_str() {
        if !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.trim_start_matches('0').parse::<i32>().ok()?
    } else {
        i32::try_from(value.as_i64()?).ok()?
    };
    (limit > 0).then_some(limit)
}

pub(crate) fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

use std::collections::BTreeMap;

use axum::http::HeaderValue;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::config::GenerationEndpoint;

/// An endpoint key reduced to what observation needs: its digest for identity and a
/// sensitive bearer header for collectors. It has no Debug and keeps no copy of the key.
#[derive(Clone)]
pub struct LocalContextCredential {
    digest: String,
    authorization: HeaderValue,
}

impl LocalContextCredential {
    /// None for an empty key or one that is not a valid header value.
    pub fn from_key(key: &str) -> Option<Self> {
        if key.is_empty() {
            return None;
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {key}")).ok()?;
        authorization.set_sensitive(true);
        Some(Self {
            digest: hash(key),
            authorization,
        })
    }
}

/// Endpoint settings for observing one model. A key appears only as its digest in the
/// fingerprint and inside a sensitive Authorization header.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalContextRoute {
    pub(crate) machine_id: String,
    pub(crate) endpoint_id: String,
    pub(crate) fingerprint: String,
    pub(crate) protocol: String,
    pub(crate) model_id: String,
    pub(crate) instance_id: Option<String>,
    pub(crate) api_base: String,
    pub(crate) identity_base: String,
    pub(crate) is_local: bool,
    pub(crate) authorization: Option<HeaderValue>,
}

impl LocalContextRoute {
    /// Build a route from public configuration settings and the resolved model.
    pub fn from_endpoint(
        machine_id: &str,
        endpoint_name: &str,
        endpoint: &GenerationEndpoint,
        model_id: &str,
        instance_id: Option<&str>,
        credential: Option<&LocalContextCredential>,
    ) -> Option<Self> {
        if [machine_id, endpoint_name, model_id]
            .iter()
            .any(|s| s.trim().is_empty())
            || instance_id.is_some_and(|s| s.trim().is_empty())
        {
            return None;
        }
        let mut url = Url::parse(endpoint.api_base.trim()).ok()?;
        if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
            return None;
        }
        // Public observation addressing excludes URL userinfo, query, and fragment.
        if !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        url.set_query(None);
        url.set_fragment(None);
        let is_local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        let api_base = url.as_str().trim_end_matches('/').to_owned();
        let suffixes: &[&str] = match endpoint.protocol.as_str() {
            "openai-compatible" | "vllm" => &["/v1"],
            "lmstudio" => &["/api/v1", "/v1"],
            "ollama" => &["/api/v1", "/v1", "/api"],
            _ => return None,
        };
        let path = url.path().trim_end_matches('/');
        let identity_path = suffixes
            .iter()
            .find_map(|s| path.strip_suffix(s))
            .unwrap_or(path);
        let mut identity = url.clone();
        identity.set_path(identity_path);
        let identity_base = identity.as_str().trim_end_matches('/').to_owned();
        let payload = BTreeMap::from([
            ("api_base", json!(identity_base)),
            (
                "credential",
                credential.map_or(Value::Null, |c| json!(c.digest)),
            ),
            ("protocol", json!(endpoint.protocol)),
            ("wire_api", json!(endpoint.wire_api)),
        ]);
        let fingerprint = hash(serde_json::to_vec(&payload).ok()?);
        Some(Self {
            machine_id: machine_id.trim().into(),
            endpoint_id: format!("endpoint:{}", endpoint_name.trim()),
            fingerprint,
            protocol: endpoint.protocol.clone(),
            model_id: model_id.trim().into(),
            instance_id: instance_id.map(|s| s.trim().into()),
            api_base,
            identity_base,
            is_local,
            authorization: credential.map(|c| c.authorization.clone()),
        })
    }

    pub(crate) fn namespace(&self) -> String {
        let key = json!([self.endpoint_id, self.fingerprint]).to_string();
        format!("__local_context__:{}:{}", self.machine_id, hash(key))
    }

    pub(crate) fn same_key(&self, other: &Self) -> bool {
        self.machine_id == other.machine_id
            && self.endpoint_id == other.endpoint_id
            && self.fingerprint == other.fingerprint
            && self.protocol == other.protocol
            && self.model_id == other.model_id
            && self.instance_id == other.instance_id
            && self.is_local == other.is_local
    }
}

fn hash(bytes: impl AsRef<[u8]>) -> String {
    Sha256::digest(bytes.as_ref())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

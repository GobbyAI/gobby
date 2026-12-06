//! Read access to the snapshot's generation configuration.

use std::collections::BTreeMap;
use std::fmt;

use super::{AiConfigSnapshot, BindingError, SecretSource};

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

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GenerationBudgets {
    pub timeout_seconds: f64,
    pub candidate_timeout_seconds: f64,
    pub cli_candidate_timeout_seconds: f64,
    pub spawn_cold_max_concurrency: u64,
}

impl AiConfigSnapshot {
    pub fn generation_profiles(&self) -> BTreeMap<String, Vec<GenerationCandidate>> {
        BTreeMap::new()
    }

    pub fn generation_endpoints(&self) -> BTreeMap<String, GenerationEndpoint> {
        BTreeMap::new()
    }

    pub fn generation_budgets(&self) -> GenerationBudgets {
        GenerationBudgets::default()
    }

    pub async fn generation_endpoint_key(
        &self,
        _name: &str,
        _secrets: &dyn SecretSource,
    ) -> Result<Option<String>, BindingError> {
        Err(BindingError::Unavailable)
    }
}

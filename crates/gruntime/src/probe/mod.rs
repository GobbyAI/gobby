//! Probe chains that decide whether a generation endpoint can be activated.
//!
//! This is the interface only: [`probe`] answers every endpoint with an error until the
//! chains of `gobby.ai.endpoint_activation` are ported.

use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// A validated generation endpoint. It holds the resolved API key, so it has no `Debug`.
#[derive(Clone)]
pub struct ProbeEndpoint {
    pub name: String,
    pub protocol: String,
    pub wire_api: String,
    pub api_base: String,
    pub model: String,
    pub api_key: Option<String>,
    pub tool_chat: bool,
}

/// Waits between two attempts of one probe.
pub type Sleep = Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// What the chains read from the process. `env` is the base environment that child
/// processes inherit, and `codex` resolves on its `PATH`. `home` is the Gobby home.
#[derive(Clone)]
pub struct Host {
    pub env: Vec<(OsString, OsString)>,
    pub home: PathBuf,
    pub sleep: Sleep,
}

impl Host {
    /// The host of this process. Its environment is empty and its sleep returns at once
    /// until the chains are ported.
    pub fn process(home: PathBuf) -> Self {
        Self {
            env: Vec::new(),
            home,
            sleep: Arc::new(|_| Box::pin(std::future::ready(()))),
        }
    }
}

/// What a successful chain found. `probed_tools` is `None` when the endpoint does not
/// offer tool chat. `diagnostics` pairs each degraded probe (`json`, `tools`, `vision`,
/// in that order) with its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub probed_model: String,
    pub input_modalities: Vec<String>,
    pub probed_json: bool,
    pub probed_tools: Option<bool>,
    pub diagnostics: Vec<(String, String)>,
}

/// Why the endpoint cannot be activated, in the words of Python's 422 detail.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ProbeError(pub String);

/// Probes `endpoint` within `timeout_seconds`.
pub async fn probe(
    _host: &Host,
    _endpoint: &ProbeEndpoint,
    _timeout_seconds: f64,
) -> Result<ProbeOutcome, ProbeError> {
    Err(ProbeError(
        "generation endpoint probes are not implemented".to_owned(),
    ))
}

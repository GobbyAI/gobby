//! The provider list body (Python `GET /api/providers`), independent of HTTP routing.

use std::panic;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::task;

use super::health::WebChatHealth;
use super::version_gate::{self, VersionEvidence};
use crate::AiState;
use crate::registry::CLI_PROVIDERS;

/// The public startup error for any runtime-reported cause; the runtime's own text stays
/// private.
pub const RUNTIME_UNAVAILABLE: &str = "Provider runtime unavailable";

pub(super) const GENERIC_LOCAL_UNAVAILABLE_REASON: &str =
    "Generic OpenAI-compatible endpoints are unavailable for web chat";

/// The CLI providers in registry order, then one row per configured Chat Completions
/// endpoint in configured order. Each CLI `PATH` lookup, and the AGY version peek with its
/// executable identity read, runs as its own blocking job, so a slow probe delays neither
/// the others nor the runtime.
pub async fn provider_list_data(ai: &Arc<AiState>, health: &dyn WebChatHealth) -> Value {
    let mut providers = cli_provider_rows(ai, health).await;
    let endpoints = ai
        .config()
        .map(|config| config.generation_endpoints_in_order())
        .unwrap_or_default();
    providers.extend(
        endpoints
            .into_iter()
            .filter(|(_, endpoint)| endpoint.wire_api == "chat-completions")
            .map(|(name, endpoint)| endpoint_row(&name, &endpoint.protocol)),
    );
    json!({"providers": providers})
}

pub(super) async fn cli_provider_rows(ai: &Arc<AiState>, health: &dyn WebChatHealth) -> Vec<Value> {
    let probes = CLI_PROVIDERS.map(|(name, _)| {
        let ai = Arc::clone(ai);
        task::spawn_blocking(move || {
            let path = ai.host().which(name);
            let agy = (name == "agy").then(|| version_gate::peek(&ai));
            (path, agy)
        })
    });
    let mut providers = Vec::with_capacity(CLI_PROVIDERS.len());
    for ((name, display_name), probe) in CLI_PROVIDERS.into_iter().zip(probes) {
        let (path, agy) = match probe.await {
            Ok(probed) => probed,
            Err(error) if error.is_panic() => panic::resume_unwind(error.into_panic()),
            // Only a runtime shutdown cancels a blocking job; the provider then reads as absent.
            Err(_) => (None, None),
        };
        providers.push(cli_row(health, name, display_name, path, agy));
    }
    providers
}

fn cli_row(
    health: &dyn WebChatHealth,
    name: &str,
    display_name: &str,
    path: Option<PathBuf>,
    agy: Option<VersionEvidence>,
) -> Value {
    let path = path.map(|path| path.to_string_lossy().into_owned());
    let (available, startup_error) = match &agy {
        Some(record) if path.is_none() || !record.supported => (false, Some(record.reason.clone())),
        _ => {
            let runtime = health.health(name);
            let available = match name {
                "claude" => path.is_some() && runtime.available,
                "grok" => path.is_some(),
                _ => runtime.available,
            };
            let startup_error = runtime
                .startup_error
                .map(|_| RUNTIME_UNAVAILABLE.to_owned());
            (available, startup_error)
        }
    };
    let unavailable_reason = agy
        .filter(|record| !record.supported)
        .map(|record| record.reason);
    json!({
        "name": name,
        "available": available,
        "path": path,
        "startup_error": startup_error,
        "display_name": display_name,
        "installed": path.is_some(),
        "deprecated": false,
        "deprecation_message": null,
        "supports_web_chat": true,
        "supports_agent_spawn": true,
        "unavailable_reason": unavailable_reason,
    })
}

fn endpoint_row(name: &str, protocol: &str) -> Value {
    json!({
        "name": format!("endpoint:{name}"),
        "available": false,
        "path": null,
        "startup_error": null,
        "display_name": format!("Local: {}", local_provider_label(protocol)),
        "installed": true,
        "deprecated": false,
        "deprecation_message": null,
        "supports_web_chat": false,
        "supports_agent_spawn": false,
        "unavailable_reason": GENERIC_LOCAL_UNAVAILABLE_REASON,
    })
}

// Python's `local_provider_display_label`.
pub(super) fn local_provider_label(protocol: &str) -> &str {
    let protocol = protocol.trim();
    match protocol.to_lowercase().as_str() {
        "lmstudio" => "LM Studio",
        "ollama" => "Ollama",
        "openai-compatible" => "OpenAI Compatible",
        "vllm" => "vLLM",
        _ if protocol.is_empty() => "Local",
        _ => protocol,
    }
}

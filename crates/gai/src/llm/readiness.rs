//! Whether the embedding provider can serve requests, and Python's bounded local recovery:
//! the LM Studio service start and model load, and the Ollama model pull
//! (src/gobby/cli/services.py:285–529, src/gobby/ai/embeddings.py:220–271). Only `localhost`
//! or a literal loopback IP on the provider's default port starts a process.

use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;

use axum::http::Uri;
use gobby_core::route_family::BoxFut;
use tokio::time::Instant;

use crate::AiState;
use crate::config::EmbeddingBinding;
use crate::host::{CommandError, CommandOutput};
use crate::registry::display_api_base;

use super::embed::health_check;
pub use super::embed_transport::strip_local_prefix;
use super::embed_transport::{PreparedEmbedding, models_ready};

const LM_STUDIO_PORT: u16 = 1234;
const OLLAMA_PORT: u16 = 11434;
const COOLDOWN: Duration = Duration::from_secs(60);
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const START_TIMEOUT: Duration = Duration::from_secs(30);
const LOAD_TIMEOUT: Duration = Duration::from_secs(120);
const PULL_TIMEOUT: Duration = Duration::from_secs(300);
/// The LM Studio identifier loaded for a model without its own (`_LMSTUDIO_MODEL_ID`,
/// src/gobby/cli/installers/embedding.py:29), as the recorded no-models reload loads it.
const LM_STUDIO_MODEL_ID: &str = "qwen/qwen3-embedding-0.6b@q8_0";

/// The readiness verdict. `reason` may reach the startup-progress row (S4 rows 17 and 18).
/// `log_detail` is the text of Python's log line, held to the same redaction: the display
/// form of the base, and no key, provider text or command output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Readiness {
    pub healthy: bool,
    pub reason: Option<String>,
    pub log_detail: Option<String>,
}

impl Readiness {
    fn ready() -> Self {
        Self {
            healthy: true,
            reason: None,
            log_detail: None,
        }
    }

    fn failed(reason: Option<String>) -> Self {
        Self {
            healthy: false,
            log_detail: reason.clone(),
            reason,
        }
    }
}

/// Python's two module-level recovery cooldowns, kept apart: model reload and LM Studio
/// service recovery. A slot is stamped before the recovery's first await.
#[derive(Default)]
pub(crate) struct Cooldowns {
    reload: Mutex<Option<Instant>>,
    lm_studio: Mutex<Option<Instant>>,
}

fn claim(slot: &Mutex<Option<Instant>>) -> bool {
    let now = Instant::now();
    let mut last = slot.lock().expect("recovery cooldown lock");
    if last.is_some_and(|last| now.duration_since(last) < COOLDOWN) {
        return false;
    }
    *last = Some(now);
    true
}

pub(crate) fn is_lm_studio_endpoint(base: &str) -> bool {
    local_port(base) == Some(LM_STUDIO_PORT)
}

pub(crate) fn is_ollama_endpoint(base: &str) -> bool {
    local_port(base) == Some(OLLAMA_PORT)
}

/// The explicit port of a base whose host is `localhost` or a literal loopback IP, decided
/// without DNS (`_is_loopback_host`).
fn local_port(base: &str) -> Option<u16> {
    let base = base.split_once('#').map_or(base, |(base, _)| base);
    let uri: Uri = base.parse().ok()?;
    let authority = uri.authority()?;
    let host = authority.host();
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    loopback.then(|| authority.port_u16()).flatten()
}

/// Python's `ensure_local_embedding_service_ready`.
pub async fn ensure_ready(state: &AiState, binding: &EmbeddingBinding) -> Readiness {
    let Some(base) = binding
        .api_base
        .as_deref()
        .map(str::trim)
        .filter(|base| !base.is_empty())
    else {
        return Readiness::failed(None);
    };
    let local_model = strip_local_prefix(&binding.model);
    if !is_lm_studio_endpoint(base) {
        if healthy(state, binding).await {
            return Readiness::ready();
        }
        if !is_ollama_endpoint(base) || !autoload(state, local_model, base).await {
            return Readiness::failed(None);
        }
        return if healthy(state, binding).await {
            Readiness::ready()
        } else {
            Readiness::failed(None)
        };
    }
    let fail = |reason: String| Readiness::failed(Some(reason));
    let host = state.host();
    if host.which("lms").is_none() {
        return fail("LM Studio CLI not found on PATH".into());
    }
    let status = match host.run(&["lms", "server", "status"], STATUS_TIMEOUT).await {
        Ok(status) => status,
        Err(error) => {
            return fail(format!(
                "LM Studio server status failed: {}",
                error_kind(&error)
            ));
        }
    };
    let running = status.code == Some(0)
        && format!("{}{}", status.stdout, status.stderr)
            .to_lowercase()
            .contains("running");
    if !running {
        match host.run(&["lms", "server", "start"], START_TIMEOUT).await {
            Ok(output) if output.code == Some(0) => {}
            Ok(output) => {
                return fail(format!(
                    "LM Studio server start failed: {}",
                    exit_text(&output)
                ));
            }
            Err(error) => {
                return fail(format!(
                    "LM Studio server start failed: {}",
                    error_kind(&error)
                ));
            }
        }
    }
    let display = display_api_base(base);
    if !models_ready(state, base, binding.api_key.as_deref()).await {
        return fail(format!("LM Studio readiness timed out at {display}"));
    }
    if healthy(state, binding).await {
        return Readiness::ready();
    }
    if !autoload(state, local_model, base).await {
        return fail(format!("LM Studio model load failed for {}", binding.model));
    }
    if !healthy(state, binding).await {
        return fail(format!("LM Studio final health check failed at {display}"));
    }
    Readiness::ready()
}

/// S4 row 17: a failed command names only its kind, never its output or error text.
fn error_kind(error: &CommandError) -> &'static str {
    match error {
        CommandError::Timeout => "timed out",
        CommandError::NotFound => "not found",
        CommandError::Other(_) => "could not run",
    }
}

fn exit_text(output: &CommandOutput) -> String {
    output
        .code
        .map_or_else(|| "could not run".into(), |code| format!("exit {code}"))
}

/// Python's `is_embedding_healthy`: one health embedding of the binding's endpoint.
async fn healthy(state: &AiState, binding: &EmbeddingBinding) -> bool {
    match PreparedEmbedding::new(binding, None) {
        Ok(prepared) => health_check(state, &prepared).await,
        Err(_) => false,
    }
}

/// Python's `_try_reload_model`: one cooled-down model load after an eviction error.
pub(crate) async fn reload_model(state: &AiState, model: &str, base: &str) -> bool {
    if !claim(&state.recovery.reload) {
        return false;
    }
    autoload(state, model, base).await
}

/// Python's `_try_recover_local_lm_studio_service`: one cooled-down readiness pass after a
/// connection failure, with the configured key. Boxed with a named type: its health check
/// embeds through the caller again, and the box keeps that cycle out of the caller's
/// inferred future type.
pub(crate) fn recover_lm_studio<'a>(
    state: &'a AiState,
    prepared: &'a PreparedEmbedding,
) -> BoxFut<'a, bool> {
    Box::pin(async move {
        if !claim(&state.recovery.lm_studio) {
            return false;
        }
        ensure_ready(state, &prepared.recovery_binding())
            .await
            .healthy
    })
}

/// Python's `try_autoload_embedding_model`. A model that reads as an option never reaches a
/// command line (coordinator ruling 4738c4a6; Python passes it to `ollama pull`).
async fn autoload(state: &AiState, model: &str, base: &str) -> bool {
    let host = state.host();
    if is_ollama_endpoint(base) {
        if model.starts_with('-') || host.which("ollama").is_none() {
            return false;
        }
        return succeeded(host.run(&["ollama", "pull", model], PULL_TIMEOUT).await);
    }
    if !is_lm_studio_endpoint(base) || host.which("lms").is_none() {
        return false;
    }
    let load_id = lm_studio_load_id(model);
    let Ok(ps) = host.run(&["lms", "ps"], STATUS_TIMEOUT).await else {
        return false;
    };
    if ps.code == Some(0) && model_loaded(&format!("{}{}", ps.stdout, ps.stderr), model, load_id) {
        return true;
    }
    succeeded(
        host.run(&["lms", "load", load_id, "-y"], LOAD_TIMEOUT)
            .await,
    )
}

/// Resolve the LM Studio load operand from a provider model ID.
pub fn lm_studio_load_id(model: &str) -> &str {
    if model.starts_with("text-embedding-") && model.contains('@') {
        model
    } else {
        LM_STUDIO_MODEL_ID
    }
}

fn succeeded(result: Result<CommandOutput, CommandError>) -> bool {
    result.is_ok_and(|output| output.code == Some(0))
}

/// Python's `_lm_studio_model_loaded`.
fn model_loaded(ps_output: &str, model: &str, load_id: &str) -> bool {
    let output = ps_output.to_lowercase();
    let model = model.to_lowercase();
    let bare = model
        .strip_prefix("text-embedding-")
        .unwrap_or(&model)
        .to_owned();
    [model.clone(), load_id.to_lowercase(), bare]
        .iter()
        .any(|candidate| !candidate.is_empty() && output.contains(candidate.as_str()))
}

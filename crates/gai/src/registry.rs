//! The capability registry: which providers can satisfy each AI capability.

use std::collections::BTreeMap;

use axum::http::Uri;
use serde_json::{Map, Value, json};

use crate::AiState;
use crate::config::{AiConfigSnapshot, DecisionKind, DecisionRoute, GenerationEndpoint};
use crate::providers::version_gate;

/// The canonical capabilities, in Python's `AICapability` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Capability {
    Embed,
    AudioTranscribe,
    AudioTranslate,
    TextGenerate,
    ToolChat,
    AgentSpawn,
    WebChat,
    Decide,
}

impl Capability {
    pub const ALL: [Capability; 8] = [
        Capability::Embed,
        Capability::AudioTranscribe,
        Capability::AudioTranslate,
        Capability::TextGenerate,
        Capability::ToolChat,
        Capability::AgentSpawn,
        Capability::WebChat,
        Capability::Decide,
    ];

    /// The wire value.
    pub fn value(self) -> &'static str {
        match self {
            Capability::Embed => "embed",
            Capability::AudioTranscribe => "audio_transcribe",
            Capability::AudioTranslate => "audio_translate",
            Capability::TextGenerate => "text_generate",
            Capability::ToolChat => "tool_chat",
            Capability::AgentSpawn => "agent_spawn",
            Capability::WebChat => "web_chat",
            Capability::Decide => "decide",
        }
    }
}

/// The adapter families that can satisfy a binding, as Python's `AIAdapterStyle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterStyle {
    Acp,
    Cli,
    Daemon,
    LlmProvider,
    Local,
    OpenaiCompatible,
    Unavailable,
}

impl AdapterStyle {
    pub(crate) fn value(self) -> &'static str {
        match self {
            Self::Acp => "acp",
            Self::Cli => "cli",
            Self::Daemon => "daemon",
            Self::LlmProvider => "llm_provider",
            Self::Local => "local",
            Self::OpenaiCompatible => "openai_compatible",
            Self::Unavailable => "unavailable",
        }
    }
}

/// One provider's binding to a capability, with the fields of Python's `to_dict` in order.
#[derive(Clone, Debug, PartialEq)]
pub struct CapabilityBinding {
    pub capability: Capability,
    pub provider: String,
    pub adapter_style: AdapterStyle,
    pub available: bool,
    pub reason: Option<String>,
    pub models: Vec<String>,
    pub strict_models: bool,
    pub metadata: serde_json::Map<String, serde_json::Value>,
}

/// The status of one capability across its bindings.
#[derive(Clone, Debug, PartialEq)]
pub struct CapabilityStatus {
    pub capability: Capability,
    pub bindings: Vec<CapabilityBinding>,
}

impl CapabilityStatus {
    /// True when at least one binding is available.
    pub fn available(&self) -> bool {
        self.bindings.iter().any(|binding| binding.available)
    }

    /// Why the capability is unavailable, or `None` when it is available.
    pub fn reason(&self) -> Option<String> {
        if self.available() {
            return None;
        }
        let value = self.capability.value();
        if self.bindings.is_empty() {
            return Some(format!("No capability bindings registered for {value}."));
        }
        let reasons: Vec<&str> = self
            .bindings
            .iter()
            .filter_map(|binding| binding.reason.as_deref())
            .filter(|reason| !reason.is_empty())
            .collect();
        if reasons.is_empty() {
            return Some(format!("No available bindings for {value}."));
        }
        Some(reasons.join("; "))
    }
}

/// The bindings built from one AI state.
#[derive(Debug, Default)]
pub struct CapabilityRegistry {
    bindings: Vec<CapabilityBinding>,
}

impl CapabilityRegistry {
    pub fn build(state: &AiState) -> CapabilityRegistry {
        let config = state.config();
        let config = config.as_deref();
        let models = feature_models(config);
        let mut bindings = vec![embedding_binding(config), decision_binding(config)];
        if let Some(config) = config {
            for (name, endpoint) in config.generation_endpoints() {
                bindings.extend(endpoint_bindings(&name, &endpoint, &models));
            }
        }
        add_cli_bindings(&mut bindings, state, &models);
        CapabilityRegistry { bindings }
    }

    pub fn status(&self, capability: Capability) -> CapabilityStatus {
        CapabilityStatus {
            capability,
            bindings: self
                .bindings
                .iter()
                .filter(|binding| binding.capability == capability)
                .cloned()
                .collect(),
        }
    }

    pub fn status_snapshot(&self) -> Value {
        let capabilities: Map<String, Value> = Capability::ALL
            .into_iter()
            .map(|capability| {
                let status = self.status(capability);
                let available = status.available();
                let bindings: Vec<_> = status
                    .bindings
                    .iter()
                    .map(|binding| {
                        json!({
                            "capability": capability.value(),
                            "provider": binding.provider,
                            "adapter_style": binding.adapter_style.value(),
                            "available": binding.available,
                            "reason": binding.reason,
                            "models": binding.models,
                            "strict_models": binding.strict_models,
                            "metadata": binding.metadata,
                        })
                    })
                    .collect();
                (
                    capability.value().to_owned(),
                    json!({
                        "capability": capability.value(),
                        "available": available,
                        "state": if available { "available" } else { "unavailable" },
                        "reason": status.reason(),
                        "bindings": bindings,
                    }),
                )
            })
            .collect();
        json!({"capabilities": capabilities})
    }
}

fn binding(
    capability: Capability,
    provider: &str,
    adapter_style: AdapterStyle,
    reason: Option<String>,
    models: Vec<String>,
    metadata: Value,
) -> CapabilityBinding {
    let Value::Object(metadata) = metadata else {
        unreachable!("binding metadata is an object");
    };
    CapabilityBinding {
        capability,
        provider: provider.into(),
        adapter_style,
        available: reason.is_none(),
        reason,
        models,
        strict_models: false,
        metadata,
    }
}

fn feature_models(config: Option<&AiConfigSnapshot>) -> BTreeMap<String, Vec<String>> {
    let mut models = BTreeMap::<String, Vec<String>>::new();
    if let Some(config) = config {
        for candidate in config.feature_candidates() {
            if let Some((provider, model)) = candidate.split_once('/') {
                let provider = provider.to_ascii_lowercase();
                let entry = models.entry(provider.clone()).or_default();
                let model = binding_model(&provider, model);
                if !entry.iter().any(|known| known == model) {
                    entry.push(model.to_owned());
                }
            }
        }
    }
    models
}

fn binding_model<'a>(provider: &str, model: &'a str) -> &'a str {
    let model = model.trim();
    let native = match model.split_once('/') {
        Some((prefix, native)) if prefix.trim().eq_ignore_ascii_case(provider) => native.trim(),
        Some(_) => return model,
        None => model,
    };
    if provider == "claude" {
        let lower = native.to_ascii_lowercase();
        let alias = match lower
            .strip_prefix("claude-")
            .or_else(|| lower.strip_prefix("claude_"))
        {
            Some(parts) => parts
                .split(['-', '_'])
                .find(|part| matches!(*part, "haiku" | "sonnet")),
            None => Some(lower.as_str()),
        };
        return match alias {
            Some("haiku") => "haiku",
            Some("sonnet") => "sonnet",
            _ => native,
        };
    }
    native
}

pub(crate) fn embedding_binding(config: Option<&AiConfigSnapshot>) -> CapabilityBinding {
    let Some((config, model, api_base, dim)) = config.and_then(|config| {
        let (model, api_base, dim) = config.embedding_status_fields()?;
        Some((config, model, api_base, dim))
    }) else {
        return binding(
            Capability::Embed,
            "local",
            AdapterStyle::OpenaiCompatible,
            Some("No daemon embedding config supplied.".into()),
            Vec::new(),
            json!({}),
        );
    };
    let cloud_model = match model.split_once('/') {
        Some((provider, native)) if provider.eq_ignore_ascii_case("openai") => native,
        _ => model,
    };
    let configured = api_base
        || (matches!(
            cloud_model,
            "text-embedding-3-small" | "text-embedding-3-large" | "text-embedding-ada-002"
        ) && config.has_secret_value("ai.embeddings.api_key"));
    let provider = if configured && !api_base {
        "openai"
    } else {
        "local"
    };
    binding(
        Capability::Embed, provider, AdapterStyle::OpenaiCompatible,
        (!configured).then(|| "Embedding capability requires an API base for local/OpenAI-compatible models or an API key for OpenAI cloud models.".into()),
        vec![model.into()], json!({"api_base_configured": api_base, "dim": dim}),
    )
}

fn decision_binding(config: Option<&AiConfigSnapshot>) -> CapabilityBinding {
    let default_provider = config.map_or("systemone", AiConfigSnapshot::default_decision_provider);
    let mut models = Vec::new();
    let mut routes = Map::new();
    let mut first_provider = None;
    let mut default_serves = false;
    for (kind, name) in DecisionKind::ALL
        .into_iter()
        .zip(["choice", "noul", "score", "box"])
    {
        let route = config.map_or_else(
            || DecisionRoute::Unavailable {
                reason: format!("no decisions endpoint serves {name}"),
            },
            |config| config.decision_route(kind),
        );
        let route = match route {
            DecisionRoute::Available {
                provider,
                wire_api,
                model,
                max_input_tokens,
            } => {
                if !models.contains(&model) {
                    models.push(model.clone());
                }
                default_serves |= config.is_some_and(|config| !config.decision_uses_override(kind));
                first_provider.get_or_insert_with(|| provider.clone());
                json!({"available": true, "provider": provider, "wire_api": wire_api, "model": model, "max_input_tokens": max_input_tokens})
            }
            DecisionRoute::Unavailable { reason } => json!({"available": false, "reason": reason}),
        };
        routes.insert(name.into(), route);
    }
    let provider = if default_serves {
        default_provider
    } else {
        first_provider.as_deref().unwrap_or(default_provider)
    };
    binding(
        Capability::Decide, provider, AdapterStyle::LlmProvider,
        models.is_empty().then(|| "Decision capability requires ai.decisions.api_base and model, or an ai.decisions.overrides entry for a type.".into()),
        models, json!({"routes": routes}),
    )
}

fn endpoint_bindings(
    name: &str,
    endpoint: &GenerationEndpoint,
    models: &BTreeMap<String, Vec<String>>,
) -> Vec<CapabilityBinding> {
    let provider = format!("endpoint:{name}");
    let mut models = models.get(&provider).cloned().unwrap_or_default();
    let default_model = binding_model(&provider, &endpoint.model);
    if !models.iter().any(|model| model == default_model) {
        models.push(default_model.to_owned());
    }
    let responses = endpoint.wire_api == "responses";
    let (adapter_style, execution_provider) = if responses {
        (AdapterStyle::Daemon, "codex")
    } else {
        (AdapterStyle::OpenaiCompatible, provider.as_str())
    };
    let metadata = json!({
        "display_name": name,
        "api_base": display_api_base(&endpoint.api_base),
        "endpoint": name,
        "execution_provider": execution_provider,
        "protocol": endpoint.protocol,
        "wire_api": endpoint.wire_api,
    });
    let mut text_metadata = metadata.clone();
    text_metadata["model"] = json!(endpoint.model);
    text_metadata["probed_model"] = json!(endpoint.probed_model);
    text_metadata["input_modalities"] = json!(endpoint.input_modalities);
    let text = binding(
        Capability::TextGenerate,
        &provider,
        adapter_style,
        None,
        models.clone(),
        text_metadata,
    );
    if !endpoint.tool_chat {
        return vec![text];
    }

    let reason = tool_chat_reason(name, endpoint);
    let mut tool_metadata = metadata;
    tool_metadata["supports_tools"] = json!(reason.is_none());
    let tools = binding(
        Capability::ToolChat,
        &provider,
        adapter_style,
        reason,
        models,
        tool_metadata,
    );
    vec![text, tools]
}

fn tool_chat_reason(name: &str, endpoint: &GenerationEndpoint) -> Option<String> {
    if endpoint.probed_tools == Some(false) {
        let mut reason = format!(
            "Tool-call probe failed for endpoint '{name}'; tool_chat remains configured but unavailable until a successful activation."
        );
        if endpoint.protocol == "vllm" {
            reason.push_str(" Fix: start vLLM with --enable-auto-tool-choice --tool-call-parser <parser> (hermes for Qwen models), then re-activate the endpoint.");
        }
        return Some(reason);
    }
    if endpoint.wire_api != "responses"
        && !matches!(endpoint.protocol.as_str(), "openai-compatible" | "vllm")
    {
        return Some(format!(
            "Local client for endpoint '{name}' is unavailable: {} endpoints use a native API without an OpenAI tool-calling client",
            endpoint.protocol
        ));
    }
    None
}

pub(crate) fn display_api_base(url: &str) -> String {
    const INVALID: &str = "[invalid]";
    let input = url.split_once('#').map_or(url, |(input, _)| input);
    let Ok(uri) = input.parse::<Uri>() else {
        return INVALID.into();
    };
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return INVALID.into();
    };
    let host_port = authority.as_str().rsplit('@').next().unwrap_or_default();
    if host_port.is_empty() {
        return INVALID.into();
    }
    let host = authority.host();
    if host.is_empty() {
        return INVALID.into();
    }
    let mut base = format!("{scheme}://{}", host.to_ascii_lowercase());
    if !matches!(host_port.strip_prefix(host), Some("" | ":")) {
        let Some(port) = authority.port_u16() else {
            return INVALID.into();
        };
        base.push(':');
        base.push_str(&port.to_string());
    }
    // http::Uri supplies `/` for an empty absolute path. Preserve Python's empty path.
    if input.split_once("://").is_some_and(|(_, tail)| {
        let before_query = tail
            .split_once('?')
            .map_or(tail, |(before_query, _)| before_query);
        before_query.contains('/')
    }) {
        base.push_str(uri.path());
    }
    base
}

// Python's provider registry order and the strict bundled AGY model catalog.
pub(crate) const CLI_PROVIDERS: [(&str, &str); 5] = [
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("droid", "Droid"),
    ("grok", "Grok"),
    ("agy", "Antigravity"),
];
const AGY_MODELS: [&str; 7] = [
    "gemini-3.7-flash",
    "gemini-3.6-flash",
    "gemini-3.5-flash",
    "gemini-3.1-pro",
    "claude-sonnet-4-6",
    "claude-opus-4-6",
    "gpt-oss-120b",
];

fn add_cli_bindings(
    bindings: &mut Vec<CapabilityBinding>,
    state: &AiState,
    feature_models: &BTreeMap<String, Vec<String>>,
) {
    for (provider, name) in CLI_PROVIDERS {
        let reason = state
            .host()
            .which(provider)
            .is_none()
            .then(|| format!("{name} CLI is not installed."));
        let models = feature_models.get(provider).cloned().unwrap_or_default();
        let metadata =
            json!({"display_name": name, "deprecated": false, "deprecation_message": null});
        let text_style = match provider {
            "claude" => AdapterStyle::LlmProvider,
            "codex" => AdapterStyle::Daemon,
            _ => AdapterStyle::Cli,
        };
        if provider == "agy" {
            let mut text_metadata = metadata;
            text_metadata["model_catalog_source"] = json!("bundled");
            let mut text = binding(
                Capability::TextGenerate,
                provider,
                text_style,
                reason,
                AGY_MODELS.map(str::to_owned).into(),
                text_metadata,
            );
            text.strict_models = true;
            bindings.push(text);
            continue;
        }
        bindings.push(binding(
            Capability::TextGenerate,
            provider,
            text_style,
            reason.clone(),
            models.clone(),
            metadata.clone(),
        ));
        let tool_style = if provider == "grok" {
            AdapterStyle::Acp
        } else {
            text_style
        };
        let mut tool_metadata = metadata.clone();
        tool_metadata["supports_tools"] = json!(true);
        bindings.push(binding(
            Capability::ToolChat,
            provider,
            tool_style,
            reason.clone(),
            models.clone(),
            tool_metadata,
        ));
        bindings.push(binding(
            Capability::AgentSpawn,
            provider,
            AdapterStyle::Cli,
            reason.clone(),
            models.clone(),
            metadata.clone(),
        ));
        let web_style = match provider {
            "codex" => AdapterStyle::Daemon,
            "grok" => AdapterStyle::Acp,
            _ => AdapterStyle::Cli,
        };
        bindings.push(binding(
            Capability::WebChat,
            provider,
            web_style,
            reason,
            models,
            metadata,
        ));
    }
    let agy = version_gate::peek(state);
    let metadata = json!({"agy_installed_version": agy.installed_version, "agy_required_version": agy.required_version, "agy_supported": agy.supported});
    for capability in [Capability::AgentSpawn, Capability::WebChat] {
        bindings.push(binding(
            capability,
            "agy",
            AdapterStyle::Cli,
            (!agy.supported).then(|| agy.reason.clone()),
            Vec::new(),
            metadata.clone(),
        ));
    }
    bindings.push(binding(Capability::ToolChat, "agy", AdapterStyle::Unavailable,
        Some("Antigravity configures MCP servers only globally; a per-request controlled-tool set cannot be confined to one process".into()),
        Vec::new(), metadata));
}

#[cfg(test)]
mod tests {
    use super::display_api_base;

    #[test]
    fn status_url_keeps_only_scheme_host_port_and_path() {
        for (input, expected) in [
            (
                "https://fixture:synthetic@api.example.test:443/v1?q=discard#discard",
                "https://api.example.test:443/v1",
            ),
            (
                "https://API.EXAMPLE.TEST/v1/A%2FB",
                "https://api.example.test/v1/A%2FB",
            ),
            (
                "https://[2001:DB8::1]:8443/v1",
                "https://[2001:db8::1]:8443/v1",
            ),
            ("https://api.example.test", "https://api.example.test"),
            ("https:///v1", "[invalid]"),
        ] {
            assert_eq!(display_api_base(input), expected);
        }
    }
}

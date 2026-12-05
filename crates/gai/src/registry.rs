//! The capability registry: which providers can satisfy each AI capability.

use crate::AiState;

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
pub struct CapabilityRegistry {}

impl CapabilityRegistry {
    pub fn build(_state: &AiState) -> CapabilityRegistry {
        CapabilityRegistry::default()
    }

    pub fn status(&self, capability: Capability) -> CapabilityStatus {
        CapabilityStatus {
            capability,
            bindings: Vec::new(),
        }
    }

    pub fn status_snapshot(&self) -> serde_json::Value {
        serde_json::Value::Object(serde_json::Map::new())
    }
}

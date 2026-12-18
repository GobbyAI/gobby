//! Dormant adapter from the native web chat runtime's provider health to the providers
//! family's `WebChatHealth` seam. CP-WAVE3-CUT binds it with the runtime.

use std::sync::Arc;

use gobby_ai::AiState;
use gobby_ai::providers::health::{ProviderHealth, WebChatHealth};
use gobby_ai::providers::version_gate;
use gobby_chat::runtime_health::{HealthProbe, ProviderHealthState};

/// Reads the runtime's health with the AI host's `PATH` lookup and Antigravity version gate.
pub struct WebChatHealthAdapter {
    runtime: Arc<ProviderHealthState>,
    ai: Arc<AiState>,
}

impl WebChatHealthAdapter {
    pub fn new(runtime: Arc<ProviderHealthState>, ai: Arc<AiState>) -> Self {
        Self { runtime, ai }
    }
}

impl WebChatHealth for WebChatHealthAdapter {
    fn health(&self, provider: &str) -> ProviderHealth {
        let health = self.runtime.health(provider, &AiProbe(&self.ai));
        ProviderHealth {
            available: health.available,
            startup_error: health.startup_error,
        }
    }
}

struct AiProbe<'a>(&'a AiState);

impl HealthProbe for AiProbe<'_> {
    fn on_path(&self, binary: &str) -> bool {
        self.0.host().which(binary).is_some()
    }

    fn agy_unsupported(&self) -> Option<String> {
        let record = version_gate::peek(self.0);
        (!record.supported).then_some(record.reason)
    }
}

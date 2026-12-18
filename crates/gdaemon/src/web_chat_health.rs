//! Dormant adapter from the native web chat runtime's provider health to the providers
//! family's `WebChatHealth` seam. CP-WAVE3-CUT binds it with the runtime.

use std::sync::Arc;

use gobby_ai::AiState;
use gobby_ai::providers::health::{ProviderHealth, WebChatHealth};
use gobby_chat::runtime_health::ProviderHealthState;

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
    fn health(&self, _provider: &str) -> ProviderHealth {
        let _ = (&self.runtime, &self.ai);
        ProviderHealth {
            available: false,
            startup_error: None,
        }
    }
}

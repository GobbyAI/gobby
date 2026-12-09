//! The web chat health seam. The chat runtime publishes each provider's availability and
//! startup error through this interface; the providers list reads it.

use std::sync::Arc;

/// One provider's web chat health, as the chat runtime reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderHealth {
    pub available: bool,
    pub startup_error: Option<String>,
}

/// The chat runtime's health view of each provider.
pub trait WebChatHealth: Send + Sync {
    fn health(&self, provider: &str) -> ProviderHealth;
}

/// The family-context extension that carries the chat runtime's health source.
pub struct WebChatHealthSource(pub Arc<dyn WebChatHealth>);

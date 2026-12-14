//! The AI route families: embeddings, LLM status and generation, providers and the embedding
//! switch. The families are dormant: the front door proxies their prefixes to Python until a
//! later chunk mounts native rows.

pub mod config;
mod families;
pub mod handlers;
pub mod host;
pub mod llm;
pub mod providers;
pub mod registry;

/// The embedding switch's extension point. AI-2 adds its rows here.
pub mod switch {}

use std::sync::Arc;

use tokio::sync::watch;

pub use families::{AI, AI_EMBEDDING_SWITCH, DormantFamily, PROVIDERS};

use config::{AiConfigSnapshot, SecretSource};
use host::AiHost;
use providers::version_gate::VersionGate;

/// The shared state of the AI family: the published configuration, the secret source and the
/// host seam that every provider call and child process goes through.
pub struct AiState {
    config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
    secrets: Arc<dyn SecretSource>,
    host: Arc<dyn AiHost>,
    version_gate: VersionGate,
    pub(crate) embedding_cache: llm::embed_cache::EmbeddingCache,
    pub(crate) recovery: llm::readiness::Cooldowns,
}

impl AiState {
    pub fn new(
        config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
        secrets: Arc<dyn SecretSource>,
        host: Arc<dyn AiHost>,
    ) -> Arc<AiState> {
        Arc::new(AiState {
            config,
            secrets,
            host,
            version_gate: VersionGate::default(),
            embedding_cache: llm::embed_cache::EmbeddingCache::default(),
            recovery: llm::readiness::Cooldowns::default(),
        })
    }

    /// The configuration snapshot published most recently, if one has been captured.
    pub fn config(&self) -> Option<Arc<AiConfigSnapshot>> {
        self.config.borrow().clone()
    }

    pub fn secrets(&self) -> &dyn SecretSource {
        self.secrets.as_ref()
    }

    pub fn host(&self) -> &dyn AiHost {
        self.host.as_ref()
    }
}

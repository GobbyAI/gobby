//! The AI route families: embeddings, LLM status and generation, providers and the embedding
//! switch. The families are dormant: the front door proxies their prefixes to Python until a
//! later chunk mounts native rows.

pub mod config;
pub mod decisions;
mod families;
pub mod handlers;
pub mod host;
pub mod llm;
pub mod local_context;
pub mod providers;
pub mod registry;

/// Native embedding catalog and switch lifecycle.
pub mod switch;

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use tokio::sync::watch;

pub use families::{AI, AiFamily, DormantFamily};
pub use providers::{PROVIDERS, ProvidersFamily};
pub use switch::AI_EMBEDDING_SWITCH;

use config::{AiConfigSnapshot, SecretSource};
use host::{AiHost, HostRequest, HostResponse, TransportError};
use local_context::LocalContextService;
use providers::version_gate::VersionGate;

/// Local observation storage and the identity of the serving machine.
#[derive(Clone)]
pub struct LocalStore {
    pub pool: Arc<Pool>,
    pub machine_id: String,
}

/// A sender for endpoint-health probes with the snapshot used to build the request.
pub trait EndpointHealthHttp: Send + Sync {
    fn send(
        &self,
        snapshot: Arc<AiConfigSnapshot>,
        request: HostRequest,
    ) -> BoxFut<'_, Result<HostResponse, TransportError>>;
}

/// The shared state of the AI family: the published configuration, the secret source and the
/// host seam that every provider call and child process goes through.
pub struct AiState {
    config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
    secrets: Arc<dyn SecretSource>,
    host: Arc<dyn AiHost>,
    version_gate: VersionGate,
    local_store: Option<LocalStore>,
    local_context: Option<Arc<LocalContextService>>,
    pub(crate) embedding_cache: llm::embed_cache::EmbeddingCache,
    pub(crate) recovery: llm::readiness::Cooldowns,
    decision_cooldowns: decisions::Cooldowns,
}

impl AiState {
    pub fn new(
        config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
        secrets: Arc<dyn SecretSource>,
        host: Arc<dyn AiHost>,
    ) -> Arc<AiState> {
        Self::with_serve_pool(config, secrets, host, None)
    }

    /// Constructs shared AI state with an explicit endpoint-health sender.
    pub fn with_endpoint_health_http(
        config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
        secrets: Arc<dyn SecretSource>,
        host: Arc<dyn AiHost>,
        _health_http: Arc<dyn EndpointHealthHttp>,
    ) -> Arc<Self> {
        Self::new(config, secrets, host)
    }

    /// Construct family state with the daemon's optional local observation store.
    pub fn with_serve_pool(
        config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
        secrets: Arc<dyn SecretSource>,
        host: Arc<dyn AiHost>,
        local_store: Option<LocalStore>,
    ) -> Arc<AiState> {
        let local_context = local_store
            .as_ref()
            .map(|store| Arc::new(LocalContextService::new(store.clone(), host.clone())));
        Arc::new(AiState {
            config,
            secrets,
            host,
            version_gate: VersionGate::default(),
            local_store,
            local_context,
            embedding_cache: llm::embed_cache::EmbeddingCache::default(),
            recovery: llm::readiness::Cooldowns::default(),
            decision_cooldowns: decisions::Cooldowns::default(),
        })
    }

    pub fn local_store(&self) -> Option<&LocalStore> {
        self.local_store.as_ref()
    }

    /// Local context service is available only for a serving state with persistent storage.
    pub fn local_context(&self) -> Option<&Arc<LocalContextService>> {
        self.local_context.as_ref()
    }

    /// The configuration snapshot published most recently, if one has been captured.
    pub fn config(&self) -> Option<Arc<AiConfigSnapshot>> {
        self.config.borrow().clone()
    }

    /// A receiver of every configuration snapshot published after its own last read.
    pub(crate) fn config_updates(&self) -> watch::Receiver<Option<Arc<AiConfigSnapshot>>> {
        self.config.clone()
    }

    pub fn secrets(&self) -> &dyn SecretSource {
        self.secrets.as_ref()
    }

    pub fn host(&self) -> &dyn AiHost {
        self.host.as_ref()
    }
}

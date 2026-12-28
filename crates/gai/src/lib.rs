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
    /// Admits one probe request. The caller holds the published configuration's read guard
    /// across this call, so it must return its future at once: never block or await, never
    /// read or publish the AI configuration (that would deadlock its publisher), and do no
    /// I/O before returning. All I/O belongs to the returned future, which the caller owns and
    /// may drop at any point to retire the request.
    fn send(
        &self,
        snapshot: Arc<AiConfigSnapshot>,
        endpoint: String,
        request: HostRequest,
    ) -> BoxFut<'_, Result<HostResponse, TransportError>>;
}

/// The shared state of the AI family: the published configuration, the secret source and the
/// host seam that every provider call and child process goes through.
pub struct AiState {
    config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
    secrets: Arc<dyn SecretSource>,
    host: Arc<dyn AiHost>,
    health_http: Option<Arc<dyn EndpointHealthHttp>>,
    version_gate: VersionGate,
    local_store: Option<LocalStore>,
    provider_usage: std::sync::Mutex<std::sync::Weak<providers::usage::UsageService>>,
    local_context: Option<Arc<LocalContextService>>,
    pub(crate) embedding_cache: llm::embed_cache::EmbeddingCache,
    pub(crate) recovery: llm::readiness::Cooldowns,
    spawn_cold: Arc<llm::generation::SpawnColdGate>,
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

    /// Constructs shared AI state with an explicit endpoint-health sender. Only endpoint health
    /// probes use it; every other call still goes through `host`.
    pub fn with_endpoint_health_http(
        config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
        secrets: Arc<dyn SecretSource>,
        host: Arc<dyn AiHost>,
        health_http: Arc<dyn EndpointHealthHttp>,
    ) -> Arc<Self> {
        Self::build(
            config,
            secrets,
            host,
            None,
            Some(health_http),
            Arc::default(),
        )
    }

    /// Construct family state with the daemon's optional local observation store.
    pub fn with_serve_pool(
        config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
        secrets: Arc<dyn SecretSource>,
        host: Arc<dyn AiHost>,
        local_store: Option<LocalStore>,
    ) -> Arc<AiState> {
        Self::build(config, secrets, host, local_store, None, Arc::default())
    }

    /// Compose the native daemon routes, local diagnostics, and config-bound health probes.
    pub fn with_native_services(
        config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
        secrets: Arc<dyn SecretSource>,
        host: Arc<dyn AiHost>,
        local_store: Option<LocalStore>,
        health_http: Arc<dyn EndpointHealthHttp>,
    ) -> Arc<Self> {
        Self::build(
            config,
            secrets,
            host,
            local_store,
            Some(health_http),
            Arc::default(),
        )
    }

    /// Shares the live configuration and CLI admission budget with a separate generation host.
    pub fn with_isolated_generation_host(
        &self,
        secrets: Arc<dyn SecretSource>,
        host: Arc<dyn AiHost>,
    ) -> Arc<Self> {
        Self::build(
            self.config.clone(),
            secrets,
            host,
            None,
            None,
            Arc::clone(&self.spawn_cold),
        )
    }

    fn build(
        config: watch::Receiver<Option<Arc<AiConfigSnapshot>>>,
        secrets: Arc<dyn SecretSource>,
        host: Arc<dyn AiHost>,
        local_store: Option<LocalStore>,
        health_http: Option<Arc<dyn EndpointHealthHttp>>,
        spawn_cold: Arc<llm::generation::SpawnColdGate>,
    ) -> Arc<AiState> {
        let local_context = local_store
            .as_ref()
            .map(|store| Arc::new(LocalContextService::new(store.clone(), host.clone())));
        Arc::new(AiState {
            config,
            secrets,
            host,
            health_http,
            version_gate: VersionGate::default(),
            local_store,
            provider_usage: Default::default(),
            local_context,
            embedding_cache: llm::embed_cache::EmbeddingCache::default(),
            recovery: llm::readiness::Cooldowns::default(),
            spawn_cold,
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

    /// The explicitly owned endpoint-health sender, when one was bound.
    pub(crate) fn endpoint_health_http(&self) -> Option<&dyn EndpointHealthHttp> {
        self.health_http.as_deref()
    }
}

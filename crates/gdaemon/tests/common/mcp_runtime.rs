use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::family::{
    BackendStatus, ConfigEpoch, ConfigEpochPublisher, ContextParts, DegradedServices,
    Extensions as ContextExtensions, FamilyContext, FramePublisher, PublishRefused, config_channel,
};
use gobby_daemon::mcp::runtime::{NodeNameRead, start};
use gobby_daemon::mcp::surface::GatewayMount;
use serde_json::Value;
use tokio::sync::watch;

/// The bind host every gateway test listens on (the bootstrap default).
pub(crate) const BIND: &str = "127.0.0.1";

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// The handles a family context is built over, kept so that a context holding the
/// runtime can be built over the same channels the runtime was started from.
pub(crate) struct ContextHandles {
    pub(crate) backend: Option<watch::Receiver<BackendStatus>>,
    pub(crate) config_publisher: Arc<ConfigEpochPublisher>,
    pub(crate) config: watch::Receiver<ConfigEpoch>,
    pub(crate) serve_pool: Option<Arc<gobby_core::postgres_pool::Pool>>,
}

impl ContextHandles {
    /// Handles over `backend` and a configuration channel seeded with `epoch`.
    pub(crate) fn new(backend: Option<watch::Receiver<BackendStatus>>, epoch: ConfigEpoch) -> Self {
        let (config_publisher, config) = config_channel(epoch);
        Self {
            backend,
            config_publisher,
            config,
            serve_pool: None,
        }
    }

    /// A family context over these handles holding `extensions`.
    pub(crate) fn context(&self, extensions: ContextExtensions) -> FamilyContext {
        FamilyContext::new(ContextParts {
            publisher: Arc::new(NoFrames),
            backend: self.backend.clone(),
            lease: None,
            budget: None,
            serve_pool: self.serve_pool.clone(),
            config: self.config.clone(),
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher: Arc::clone(&self.config_publisher),
            startup: None,
            extensions,
        })
    }

    /// Starts the native runtime of a [`BIND`] listener under `mount` over a context holding
    /// `extensions`, and returns a context over the same handles that holds `extensions`
    /// and the runtime.
    pub(crate) async fn install(
        &self,
        mut extensions: ContextExtensions,
        mount: GatewayMount,
        node_name: NodeNameRead,
    ) -> FamilyContext {
        let runtime = start(&self.context(extensions.clone()), BIND, mount, node_name).await;
        extensions.insert(runtime);
        self.context(extensions)
    }
}

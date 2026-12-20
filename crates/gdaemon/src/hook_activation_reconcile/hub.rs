//! The hub's session activation (session_activation.py), the one the hook door and the MCP
//! gateway share (result_handling.py:139-149).

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use tokio::sync::watch;
use uuid::Uuid;

use crate::front_door::hook_runtime::policy::{SessionActivation, UnboundActivation};

/// What the hub's activation is built from: the hub pool, which must hold the write fence, the
/// daemon's one session coordinator, and the folders its transcript recheck reads.
pub struct HubActivationInputs {
    pub pool: Arc<Pool>,
    pub hub: Uuid,
    pub coordinator: Arc<SessionCoordinator>,
    pub user_home: PathBuf,
    pub config: watch::Receiver<ConfigEpoch>,
    /// The daemon's home; agent workspaces live under it.
    pub home: PathBuf,
}

/// The hub's session activation. RED 5279: still unbound.
pub fn hub_session_activation(_inputs: HubActivationInputs) -> Arc<dyn SessionActivation> {
    Arc::new(UnboundActivation)
}

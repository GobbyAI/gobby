//! The hub's session activation (session_activation.py), the one the hook door and the MCP
//! gateway share (result_handling.py:139-149).

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use tokio::sync::watch;
use uuid::Uuid;

use super::PooledAgentRunRecovery;
use super::agent_activation::DefinitionAgentActivation;
use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::front_door::hook_runtime::policy::SessionActivation;
use crate::hook_dispatch_composition::HookDispatchComposition;
use crate::hook_preparation::SessionStartTranscriptActivation;
use crate::sessions_ports::PoolTerminalPickup;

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

/// The hub's session activation: the SessionStart transcript recheck under the configured
/// transcript folders, then the reconcile body with its pooled run recovery, terminal pickup and
/// definition activation. Every seam is built from the one pool, so the fence entry gate covers
/// all of their writes. The recheck publishes no status change, as the activation it replaces
/// published none.
pub fn hub_session_activation(inputs: HubActivationInputs) -> Arc<dyn SessionActivation> {
    let folders = TranscriptFolders::new(&inputs.user_home, Some(&inputs.config.borrow()));
    let transcript = SessionStartTranscriptActivation::new(
        Arc::clone(&inputs.pool),
        Arc::new(|_| {}),
        inputs.coordinator,
        inputs.hub,
        Some(folders),
    );
    let workspace = AgentWorkspaceBinding::new(inputs.home.join("agents_workspaces"));
    Arc::new(HookDispatchComposition::session_activation(
        Arc::clone(&inputs.pool),
        inputs.hub,
        transcript,
        Arc::new(PooledAgentRunRecovery::new(Arc::clone(&inputs.pool))),
        Arc::new(PoolTerminalPickup(Arc::clone(&inputs.pool))),
        Arc::new(DefinitionAgentActivation::new(inputs.pool, workspace)),
    ))
}

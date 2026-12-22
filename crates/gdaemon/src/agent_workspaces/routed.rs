//! Transactional workspace binding for hub and node sessions.

use gobby_agents::activation::ActivationError;
use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceRebind, WorkspaceUnavailable,
};
use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use tokio::time::Instant;
use uuid::Uuid;

use super::{AgentWorkspaceBinding, unavailable};
use crate::nodes::HubNodes;

/// Hub-wide source of persistent workspace fences.
pub struct FenceClock;

impl FenceClock {
    pub fn seeded(_last_issued: u64) -> Self {
        Self
    }

    pub fn issue(&self) -> u64 {
        0
    }
}

/// Shared routing state for one hub.
#[derive(Default)]
pub struct WorkspaceRouteState {
    _stub: (),
}

/// Definition binder for a single activation.
pub struct RoutedWorkspaceBinding<'hub> {
    _hub_machine: Uuid,
    _hub: &'hub AgentWorkspaceBinding,
    _state: &'hub WorkspaceRouteState,
}

impl<'hub> RoutedWorkspaceBinding<'hub> {
    pub fn new(
        hub_machine: Uuid,
        hub: &'hub AgentWorkspaceBinding,
        state: &'hub WorkspaceRouteState,
    ) -> Self {
        Self {
            _hub_machine: hub_machine,
            _hub: hub,
            _state: state,
        }
    }
}

impl DefinitionWorkspaceBinding for RoutedWorkspaceBinding<'_> {
    type Receipt = ();

    fn bind_unchanged<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        _request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<String, WorkspaceUnavailable>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn rebind<'a>(
        &'a self,
        _tx: &'a Transaction<'_>,
        _request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<WorkspaceRebind<Self::Receipt>, WorkspaceUnavailable>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn rollback(&self, (): Self::Receipt) -> BoxFut<'_, Result<(), WorkspaceUnavailable>> {
        Box::pin(async { Ok(()) })
    }
}

/// Runs the caller's transactional activation attempt.
pub async fn bind_through_node<T>(
    binding: &RoutedWorkspaceBinding<'_>,
    _nodes: Option<&HubNodes>,
    _deadline: Instant,
    mut attempt: impl AsyncFnMut(&RoutedWorkspaceBinding<'_>) -> Result<T, ActivationError>,
) -> Result<T, ActivationError> {
    attempt(binding).await
}

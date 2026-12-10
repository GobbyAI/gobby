//! Dormant definition-to-workspace transition seam. No production implementation or caller.

use gobby_core::route_family::BoxFut;
use gobby_templates::AgentDefinitionPin;

/// Existing session authority and the definition resolved for the transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefinitionBindingRequest {
    pub session_id: String,
    pub project_id: String,
    pub definition: Option<AgentDefinitionPin>,
    pub persistent: bool,
}

/// A workspace transition could not be completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceUnavailable {
    pub reason: String,
}

/// Rebinds an existing session without discarding historical workspace files.
pub trait DefinitionWorkspaceBinding: Send + Sync {
    /// Owned transition evidence, consumed if the caller rolls back the transition.
    type Receipt: Send;

    fn rebind<'a>(
        &'a self,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<Self::Receipt, WorkspaceUnavailable>>;

    fn rollback(&self, receipt: Self::Receipt) -> BoxFut<'_, Result<(), WorkspaceUnavailable>>;
}

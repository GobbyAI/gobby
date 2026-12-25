//! Dormant definition-to-workspace transition seam. No production implementation or caller.

use gobby_core::postgres_pool::Transaction;
use gobby_core::route_family::BoxFut;
use gobby_templates::AgentDefinitionPin;

/// Existing session authority and the definition resolved for the transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefinitionBindingRequest {
    pub session_id: String,
    pub machine_id: String,
    pub project_id: String,
    pub seq_num: i32,
    pub definition: Option<AgentDefinitionPin>,
    pub persistent: bool,
}

/// A workspace transition could not be completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceUnavailable {
    pub reason: String,
}

/// Resolved folder and owned evidence for undoing a rebind.
#[derive(Debug)]
pub struct WorkspaceRebind<R> {
    pub receipt: R,
    pub dir: String,
}

/// Rebinds an existing session without discarding historical workspace files.
pub trait DefinitionWorkspaceBinding: Send + Sync {
    /// Owned transition evidence, consumed if the caller rolls back the transition.
    type Receipt: Send;

    /// Binds the current definition without creating a transition receipt.
    fn bind_unchanged<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<String, WorkspaceUnavailable>>;

    /// Runs inside the caller's step lock (875) and before its variable lock (950).
    /// While Python shares the folders, persistent binding takes its advisory lock
    /// on this transaction using `hashtext('persistent-workspace:{project_id}:{definition}')`.
    fn rebind<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<WorkspaceRebind<Self::Receipt>, WorkspaceUnavailable>>;

    /// Called after a definite transaction failure ends. A newer bind must be preserved.
    fn rollback(&self, receipt: Self::Receipt) -> BoxFut<'_, Result<(), WorkspaceUnavailable>>;
}

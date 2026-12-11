//! The adapter execution binding: one admitted Claude or Codex delivery through its
//! adapter, the hook's project and session, and the rule pass (Python's
//! `adapter.handle_native(payload, hook_manager)`).
//!
//! Every read binds the admitted machine. A missing piece answers `Unavailable`, so the
//! door fails closed instead of treating it as an allow that skips the rule pass.

use std::sync::Arc;

use gobby_core::family::FamilyContext;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery,
};
use gobby_ingress::adapters::codex::CodexObservations;
use gobby_ingress::envelope::AdapterDelivery;
use gobby_ingress::project::ProjectError;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::driver::RuleDriver;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
use uuid::Uuid;

/// The rule pass a delivery runs through. The driver owns audit records and session
/// variables, and derives whether it may rewrite tool input from the event's source.
pub struct RulePass {
    pub driver: Arc<dyn RuleDriver>,
    pub tool_classes: ToolClassPolicy,
}

/// Where the session reads report status effects.
pub struct HookStatusSink(pub StatusSink);

/// Builds the Codex observations for one delivery. Observations are read before
/// translation, when no session row is known yet.
pub type CodexObservationsFactory =
    dyn Fn(EpochScope, &AdapterDelivery<'_>) -> Box<dyn CodexObservations> + Send + Sync;

/// The Codex observations factory, as a context extension.
pub struct CodexObservationsPort(pub Arc<CodexObservationsFactory>);

/// The node checkout transport, until the node hook transport binds it. Every node read
/// fails closed as a closed channel.
pub struct UnboundCheckoutBackend;

impl NodeCheckoutBackend for UnboundCheckoutBackend {
    fn read(
        &mut self,
        _machine_id: Uuid,
        _request: NodeRequest,
    ) -> Result<NodeReply, NodeReadError> {
        Err(NodeReadError::TransportClosed)
    }
}

/// The door's answer for a project the hook could not resolve.
pub fn project_error(error: &ProjectError) -> AdapterExecutionError {
    let _ = error;
    not_ported()
}

/// The adapter execution binding over the daemon's handles.
pub struct HookExecution {
    context: FamilyContext,
}

impl HookExecution {
    pub fn new(context: FamilyContext) -> Self {
        Self { context }
    }
}

impl AdapterExecution for HookExecution {
    fn execute(
        &self,
        delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        let _ = (&self.context, delivery);
        Box::pin(async { Err(not_ported()) })
    }
}

fn not_ported() -> AdapterExecutionError {
    AdapterExecutionError::DaemonNotReady {
        reason: "hook execution not ported".to_owned(),
    }
}

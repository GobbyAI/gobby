//! Session preparation for the admitted hook dispatcher.

use std::time::Instant;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{
    engine::tool_class::ToolClassPolicy,
    event::{HookEvent, HookResponse},
};
use serde_json::Value;

use crate::pipeline::{DispatchError, ordering::SessionPreparation};

use super::{
    coordinator::{SessionCoordinator, StartupRegistration},
    lookup::{BindingRow, BoundSession, TerminalChecks},
    managed::ManagedRunOwner,
    refs::SessionRefResolver,
};

#[cfg(test)]
mod tests;

/// Reads that can provide a candidate, in the manager's fallback sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection<'a> {
    PlatformId(&'a str),
    ProjectCache,
    Mapping,
    NativeGrokChild,
    NamedLiveGit,
    Exact,
    Recover,
    Compact,
    AcpParent,
}

/// The owner may supply the run identity associated with its candidate row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCandidate {
    pub row: BindingRow,
    pub expected_run_id: Option<String>,
}

/// Compact resolution can stop lookup without yielding a candidate.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectedSession {
    Miss,
    Candidate(SessionCandidate),
    CompactRefusal(Value),
}

/// Owner effects sequenced by the manager after admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparationEffect {
    /// Reads the owning task context and enriches the event only.
    EnrichTaskContext,
    BackfillTerminal,
    ReviveExpired,
    RepairCodexSeat,
    SettleReceipts,
    ActivityPulse,
    MachineIngress,
    RecheckTranscript,
    ReconcileNativeBindings,
}

/// The dormant dispatcher composes these operations without owning their persistence.
pub trait PreparationOwner: StartupRegistration {
    fn select<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: EpochScope,
        how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>>;

    fn effect<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        session: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;

    fn reconcile<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>>;

    fn tool_classes<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>>;
}

/// A session preparation port for one manager, composed with the owning services.
pub struct CoordinatedPreparation<'p> {
    pub coordinator: &'p SessionCoordinator,
    pub hub_machine: &'p str,
    pub owner: &'p dyn PreparationOwner,
    pub terminal: &'p dyn TerminalChecks,
    pub managed: &'p dyn ManagedRunOwner,
    pub refs: Option<&'p dyn SessionRefResolver>,
}

impl SessionPreparation for CoordinatedPreparation<'_> {
    fn prepare<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _scope: EpochScope,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn post_activation<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _scope: EpochScope,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }

    fn reconcile<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        self.owner.reconcile(event)
    }

    fn tool_classes<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        self.owner.tool_classes(event)
    }
}

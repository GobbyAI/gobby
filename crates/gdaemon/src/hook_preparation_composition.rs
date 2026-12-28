//! Dormant owner composition for admitted hook session preparation.

use std::path::Path;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        coordinator::{StartupKey, StartupMark, StartupRegistration},
        lookup::{BindingRow, BoundSession},
        preparation::{PreparationEffect, PreparationOwner, SelectedSession, Selection},
    },
};
use gobby_sessions::{
    activity_pulse::ActivityPulse, ports::AutomaticTerminalRepair, processor::Processor,
};
use gobby_workflows::{
    engine::tool_class::ToolClassPolicy,
    event::{HookDecision, HookEvent, HookEventType, HookResponse},
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::codex_thread_seat::ThreadSeat;
use crate::front_door::hook_runtime::observer_host::ComposedObserverReads;
use crate::hook_handlers::session_start::terminal_owner::native::ProvenPane;
use crate::hook_preparation::HookPreparationOwner;

/// Combines the scoped Sessions owner with the caller's remaining preparation effects.
pub struct ComposedPreparationOwner<'a> {
    sessions: HookPreparationOwner<'a>,
    remaining: &'a dyn PreparationOwner,
    receipt_inbox: Option<&'a Path>,
    automatic_terminal_repair: Option<&'a dyn AutomaticTerminalRepair>,
    proven_pane: Option<&'a ProvenPane>,
    thread_seat: Option<ThreadSeat>,
    activity_pulse: Option<&'a ActivityPulse>,
    machine_ingress: bool,
    native_binding_reads: Option<&'a ComposedObserverReads>,
}

impl<'a> ComposedPreparationOwner<'a> {
    pub fn new(sessions: HookPreparationOwner<'a>, remaining: &'a dyn PreparationOwner) -> Self {
        Self {
            sessions,
            remaining,
            receipt_inbox: None,
            automatic_terminal_repair: None,
            proven_pane: None,
            thread_seat: None,
            activity_pulse: None,
            machine_ingress: false,
            native_binding_reads: None,
        }
    }

    pub(crate) fn with_receipt_inbox(mut self, inbox: Option<&'a Path>) -> Self {
        self.receipt_inbox = inbox;
        self
    }

    /// Bind the shared transcript processor for verified local associations.
    pub fn with_processor(mut self, processor: &'a Processor) -> Self {
        self.sessions.attach_processor(processor);
        self
    }

    /// Bind the daemon's process-local activity handle for this hook composition.
    pub fn with_activity_pulse(mut self, pulse: &'a ActivityPulse) -> Self {
        self.activity_pulse = Some(pulse);
        self
    }

    /// Enable existing-machine refresh for admitted hooks in this composition.
    pub fn with_machine_ingress(mut self) -> Self {
        self.machine_ingress = true;
        self
    }

    pub(crate) fn with_native_binding_reconciliation(
        mut self,
        reads: &'a ComposedObserverReads,
    ) -> Self {
        self.native_binding_reads = Some(reads);
        self
    }

    /// Supply the owner of automatic native terminal repair.
    pub fn with_automatic_terminal_repair(
        mut self,
        repair: &'a dyn AutomaticTerminalRepair,
    ) -> Self {
        self.automatic_terminal_repair = Some(repair);
        self
    }

    /// Supply the pane a local terminal hook stores and binds once its peer is proven to sit in it.
    pub fn with_proven_pane(mut self, pane: &'a ProvenPane) -> Self {
        self.sessions.attach_proven_pane(pane);
        self.proven_pane = Some(pane);
        self
    }

    /// Supply what the claim decided about the TUI of a thread on a shared Codex host.
    pub(crate) fn with_thread_seat(mut self, seat: Option<ThreadSeat>) -> Self {
        self.thread_seat = seat;
        self
    }
}

impl StartupRegistration for ComposedPreparationOwner<'_> {
    fn read_mark<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        self.sessions.read_mark(key)
    }

    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        event: &'a HookEvent,
        mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        self.sessions.register(key, event, mark)
    }

    fn delete_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        self.sessions.delete_mark(key)
    }

    fn proven_parent_birth(&self) -> Option<f64> {
        Some(self.thread_seat?.proven()?.create_time)
    }
}

impl PreparationOwner for ComposedPreparationOwner<'_> {
    fn select<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: EpochScope,
        how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        self.sessions.select(event, scope, how)
    }

    fn effect<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        session: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        if effect == PreparationEffect::SettleReceipts
            && matches!(
                event.event_type,
                HookEventType::BeforeTool | HookEventType::PermissionRequest
            )
            && matches!(scope, EpochScope::Local)
            && let (Some(inbox), Some(session)) = (self.receipt_inbox, session)
        {
            return Box::pin(self.sessions.settle_receipts(inbox, scope, session));
        }
        if let (PreparationEffect::ActivityPulse, Some(pulse), Some(session)) =
            (effect, self.activity_pulse, session)
        {
            return Box::pin(self.sessions.record_activity_pulse(scope, session, pulse));
        }
        if let (
            PreparationEffect::ReconcileNativeBindings,
            EpochScope::Local,
            Some(reads),
            Some(session),
        ) = (effect, scope, self.native_binding_reads, session)
        {
            return Box::pin(async move {
                let abandoned = match Uuid::parse_str(&session.row().id) {
                    Ok(id) => reads.reconcile_native_bindings(id, event).await,
                    Err(_) => None,
                };
                if event.event_type == HookEventType::AfterTool && abandoned != Some(false) {
                    // Unavailable completion is insufficient for adoption or validation credit.
                    return Ok(Some(HookResponse {
                        decision: HookDecision::Allow,
                        ..Default::default()
                    }));
                }
                Ok(None)
            });
        }
        match effect {
            PreparationEffect::MachineIngress if self.machine_ingress => {
                Box::pin(self.sessions.record_machine_ingress(event, scope))
            }
            PreparationEffect::BackfillTerminal
            | PreparationEffect::RecoverCompact
            | PreparationEffect::ReviveExpired
            | PreparationEffect::EnrichTaskContext => {
                self.sessions.effect(event, scope, session, effect)
            }
            PreparationEffect::RecheckTranscript if self.sessions.has_processor() => {
                self.sessions.effect(event, scope, session, effect)
            }
            _ => self.remaining.effect(event, scope, session, effect),
        }
    }

    fn reconcile<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        self.remaining.reconcile(event)
    }

    fn repair_codex_seat<'a>(
        &'a self,
        event: &'a mut HookEvent,
        session: &'a BoundSession,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        let (repair, pane) = (self.automatic_terminal_repair, self.proven_pane);
        if repair.is_none() && pane.is_none() {
            return self.remaining.repair_codex_seat(event, session);
        }
        Box::pin(async move {
            self.sessions
                .repair_terminal_seat(event.event_type, session, repair, pane)
                .await?;
            Ok(None)
        })
    }

    fn record_post_compact<'a>(
        &'a self,
        event: &'a HookEvent,
        parent_id: Uuid,
        received_at: OffsetDateTime,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(
            self.sessions
                .record_post_compact(event, parent_id, received_at),
        )
    }

    fn tool_classes<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        self.remaining.tool_classes(event)
    }
}

#[cfg(test)]
pub(crate) use tests::test_processor;

#[cfg(test)]
mod activity_machine_tests;
#[cfg(test)]
mod compact_recovery_tests;

#[cfg(test)]
mod native_bindings_tests;

#[cfg(test)]
mod native_bindings_rebind_tests;

#[cfg(test)]
mod tests;

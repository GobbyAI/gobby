//! Session preparation for the admitted hook dispatcher.

use std::time::Instant;

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_workflows::{
    engine::{driver::SessionBinding, tool_class::ToolClassPolicy},
    event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource},
};
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::pipeline::{
    DispatchError, compaction::VerifiedPostCompact, ordering::SessionPreparation,
};

use super::{
    coordinator::{SessionCoordinator, StartupRegistration, register_startup},
    lookup::{
        BindingOrigin, BindingRow, BoundSession, TerminalChecks, TerminalDisposition,
        bind_lookup_row, terminal_disposition,
    },
    managed::{ManagedDisposition, ManagedIdentity, ManagedRunOwner, managed_run_gate},
    refs::{SessionRefResolver, prepare_session_refs},
    terminal_context::enrich_seated_context,
};

#[cfg(test)]
mod tests;

/// Reads that can provide a candidate, in the manager's fallback sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection<'a> {
    PlatformId(&'a str),
    ProjectCache(Option<&'a CachedProjectSession>),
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

/// A session row supplied by trusted project resolution for the same delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedProjectSession {
    pub project_id: Uuid,
    pub candidate: SessionCandidate,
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
    RecoverCompact,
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
    /// The owner reads only within the admitted scope and validates each selection's
    /// eligibility before returning a candidate. Selection performs no durable writes.
    fn select<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: EpochScope,
        how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>>;

    /// Effects take the validated row identity. An operation that depends on an
    /// earlier write must use the owner's current row, not the selection snapshot.
    fn effect<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        session: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>>;

    fn reconcile<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>>;

    /// Called for an admitted local binding after terminal backfill and revival.
    /// Owners with stored-session access can decide eligibility from the current row.
    fn repair_codex_seat<'a>(
        &'a self,
        event: &'a mut HookEvent,
        session: &'a BoundSession,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        if event.source == SessionSource::Codex {
            self.effect(
                event,
                EpochScope::Local,
                Some(session),
                PreparationEffect::RepairCodexSeat,
            )
        } else {
            Box::pin(async { Ok(None) })
        }
    }

    fn record_post_compact<'a>(
        &'a self,
        _event: &'a HookEvent,
        _parent_id: Uuid,
        _received_at: OffsetDateTime,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async { Ok(()) })
    }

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

enum Resolution {
    Candidate(SessionCandidate, BindingOrigin),
    CompactRefusal(Value),
    Registered(BindingRow),
}

impl SelectedSession {
    fn at_origin(self, origin: BindingOrigin) -> Option<Resolution> {
        match self {
            Self::Miss => None,
            Self::Candidate(candidate) => Some(Resolution::Candidate(candidate, origin)),
            Self::CompactRefusal(detail) => Some(Resolution::CompactRefusal(detail)),
        }
    }
}

impl CoordinatedPreparation<'_> {
    async fn enrich(&self, event: &mut HookEvent, scope: EpochScope) {
        enrich_seated_context(event, scope, self.owner.proven_parent_birth()).await;
    }

    async fn validate_platform_id(
        &self,
        event: &mut HookEvent,
        scope: EpochScope,
        origin: BindingOrigin,
    ) -> Result<Option<(BoundSession, Option<String>)>, DispatchError> {
        let (candidate, origin) = if let Some(id) = event
            .metadata
            .get("_platform_session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            match self
                .owner
                .select(event, scope, Selection::PlatformId(id))
                .await?
            {
                SelectedSession::Candidate(candidate) if candidate.row.id == id => {
                    (Some(candidate), origin)
                }
                SelectedSession::Miss
                    if event.source == SessionSource::Grok
                        && !event.session_id.is_empty()
                        && event.event_type != HookEventType::SessionStart
                        && matches!(scope, EpochScope::Local) =>
                {
                    // An inherited hint is valid only when the live terminal proves that row.
                    match self
                        .owner
                        .select(event, scope, Selection::NativeGrokChild)
                        .await?
                    {
                        SelectedSession::Candidate(candidate) if candidate.row.id == id => {
                            (Some(candidate), BindingOrigin::NativeChild)
                        }
                        _ => (None, origin),
                    }
                }
                _ => (None, origin),
            }
        } else {
            (None, origin)
        };
        let (row, expected_run_id) = match candidate {
            Some(candidate) => (Some(candidate.row), candidate.expected_run_id),
            None => (None, None),
        };
        Ok(bind_lookup_row(event, scope, self.hub_machine, row, origin)
            .map(|binding| (binding, expected_run_id)))
    }

    async fn select_ordinary(
        &self,
        event: &HookEvent,
        scope: EpochScope,
        selection: Selection<'_>,
    ) -> Result<Option<Resolution>, DispatchError> {
        let origin = if matches!(selection, Selection::Compact) {
            BindingOrigin::Compact
        } else {
            BindingOrigin::Ordinary
        };
        Ok(self
            .owner
            .select(event, scope, selection)
            .await?
            .at_origin(origin))
    }

    async fn resolve_non_start(
        &self,
        event: &HookEvent,
        scope: EpochScope,
        cached_session: Option<&CachedProjectSession>,
    ) -> Result<Option<Resolution>, DispatchError> {
        if event.session_id.is_empty() {
            return Ok(None);
        }
        for selection in [Selection::ProjectCache(cached_session), Selection::Mapping] {
            if let Some(resolved) = self.select_ordinary(event, scope, selection).await? {
                return Ok(Some(resolved));
            }
        }
        if event.source == SessionSource::Grok
            && matches!(scope, EpochScope::Local)
            && let Some(child) = self
                .owner
                .select(event, scope, Selection::NativeGrokChild)
                .await?
                .at_origin(BindingOrigin::NativeChild)
        {
            return Ok(Some(child));
        }
        if event.source == SessionSource::Git {
            return self
                .select_ordinary(event, scope, Selection::NamedLiveGit)
                .await;
        }
        self.coordinator
            .lookup_after_miss(
                &event.session_id,
                event.source,
                async { self.select_ordinary(event, scope, Selection::Mapping).await },
                self.resolve_uncached(event, scope),
            )
            .await
    }

    async fn resolve_uncached(
        &self,
        event: &HookEvent,
        scope: EpochScope,
    ) -> Result<Option<Resolution>, DispatchError> {
        for selection in [Selection::Exact, Selection::Recover, Selection::Compact] {
            if let Some(resolved) = self.select_ordinary(event, scope, selection).await? {
                return Ok(Some(resolved));
            }
        }
        if no_auto_registration(event.event_type) {
            return Ok(None);
        }
        if event
            .data
            .get("terminal_context")
            .and_then(|context| context.get("gobby_acp_child"))
            .and_then(Value::as_str)
            == Some("1")
        {
            return self
                .select_ordinary(event, scope, Selection::AcpParent)
                .await;
        }
        Ok(register_startup(self.owner, event, scope, self.hub_machine)
            .await?
            .map(Resolution::Registered))
    }

    async fn run_effects(
        &self,
        event: &mut HookEvent,
        scope: EpochScope,
        session: Option<&BoundSession>,
        effects: &[PreparationEffect],
    ) -> Result<Option<HookResponse>, DispatchError> {
        for &effect in effects {
            if let Some(response) = self.owner.effect(event, scope, session, effect).await? {
                return Ok(Some(response));
            }
        }
        Ok(None)
    }

    async fn prepare_bound(
        &self,
        event: &mut HookEvent,
        scope: EpochScope,
        binding: &BoundSession,
        expected_run_id: Option<&str>,
    ) -> Result<Option<HookResponse>, DispatchError> {
        use PreparationEffect::*;

        let gated = matches!(
            event.event_type,
            HookEventType::SessionEnd | HookEventType::Stop | HookEventType::AfterAgent
        );
        let session = Some(binding);
        if gated {
            if let Some(response) = self
                .run_effects(event, scope, session, &[EnrichTaskContext])
                .await?
            {
                return Ok(Some(response));
            }
            match terminal_disposition(event, scope, self.hub_machine, session, self.terminal).await
            {
                TerminalDisposition::SkipNativeChild => {
                    tracing::debug!(
                        event_type = event.event_type.as_str(),
                        "Ignoring process-bound native child terminal hook"
                    );
                    return Ok(Some(HookResponse::default()));
                }
                TerminalDisposition::SkipLiveCli => {
                    tracing::info!("Ignoring SESSION_END for live terminal CLI session");
                    return Ok(Some(HookResponse::default()));
                }
                TerminalDisposition::Continue => {}
            }
            let identity = expected_run_id.map(|expected_run_id| ManagedIdentity {
                session: binding,
                expected_run_id,
            });
            match managed_run_gate(event, identity, self.managed).await? {
                ManagedDisposition::SkipAmbiguous => {
                    tracing::warn!(
                        event_type = event.event_type.as_str(),
                        "Discarding ambiguous managed terminal hook envelope"
                    );
                    return Ok(Some(HookResponse::default()));
                }
                ManagedDisposition::SkipStale => {
                    tracing::info!(
                        event_type = event.event_type.as_str(),
                        "Ignoring stale managed hook"
                    );
                    return Ok(Some(HookResponse::default()));
                }
                ManagedDisposition::ContinueUnmanaged | ManagedDisposition::ContinueManaged => {}
            }
        }

        if binding.origin() == BindingOrigin::Compact && matches!(scope, EpochScope::Local) {
            let response = self
                .owner
                .effect(event, scope, session, RecoverCompact)
                .await?;
            if response.is_some() || !event.metadata.contains_key("_platform_session_id") {
                self.enrich(event, scope).await;
                return Ok(response);
            }
        }

        // Terminal and managed checks need the original sender before any rewrite.
        self.enrich(event, scope).await;
        if let Some(response) = self
            .run_effects(event, scope, session, &[BackfillTerminal, ReviveExpired])
            .await?
        {
            return Ok(Some(response));
        }
        if matches!(scope, EpochScope::Local)
            && event.event_type != HookEventType::SessionEnd
            && let Some(response) = self.owner.repair_codex_seat(event, binding).await?
        {
            return Ok(Some(response));
        }
        let effects: &[PreparationEffect] = if gated {
            &[SettleReceipts]
        } else {
            &[EnrichTaskContext, SettleReceipts]
        };
        self.run_effects(event, scope, session, effects).await
    }
}

fn no_auto_registration(kind: HookEventType) -> bool {
    use HookEventType::*;
    matches!(
        kind,
        SessionEnd
            | Notification
            | Setup
            | InstructionsLoaded
            | ConfigChange
            | CwdChanged
            | FileChanged
            | DirectoryAdded
            | MessageDisplay
            | TeammateIdle
            | PreModelSwitch
            | PostModelSwitch
            | SubagentStart
            | SubagentStop
    )
}

impl SessionPreparation for CoordinatedPreparation<'_> {
    fn prepare<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        cached_session: Option<&'a CachedProjectSession>,
        _deadline: Instant,
        admitted: &'a mut Option<SessionBinding>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            // Activation skips its deferred check for a marked delivery, so only the
            // registration below may mark one; an inbound marker proves nothing.
            event.metadata.remove("_session_just_materialized");
            let explicit = self
                .validate_platform_id(event, scope, BindingOrigin::Ordinary)
                .await?;
            if event.event_type == HookEventType::SessionStart {
                return Ok(None);
            }
            if let Some((binding, expected_run_id)) = explicit {
                *admitted = binding.session_binding();
                return self
                    .prepare_bound(event, scope, &binding, expected_run_id.as_deref())
                    .await;
            }
            let Some(resolved) = self.resolve_non_start(event, scope, cached_session).await? else {
                self.enrich(event, scope).await;
                return Ok(None);
            };
            let (row, origin, expected_run_id, materialized) = match resolved {
                Resolution::Candidate(candidate, origin) => {
                    (candidate.row, origin, candidate.expected_run_id, false)
                }
                Resolution::Registered(row) => (row, BindingOrigin::Ordinary, None, true),
                Resolution::CompactRefusal(detail) => {
                    event
                        .metadata
                        .insert("_session_resolution_error".into(), detail);
                    self.enrich(event, scope).await;
                    return Ok(None);
                }
            };
            let Some(binding) = bind_lookup_row(event, scope, self.hub_machine, Some(row), origin)
            else {
                self.enrich(event, scope).await;
                return Ok(None);
            };
            if materialized {
                event
                    .metadata
                    .insert("_session_just_materialized".into(), Value::Bool(true));
            }
            *admitted = binding.session_binding();
            self.prepare_bound(event, scope, &binding, expected_run_id.as_deref())
                .await
        })
    }

    fn post_activation<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        admitted: &'a mut Option<SessionBinding>,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            use PreparationEffect::*;

            // prepare cleared provider-supplied native markers. Carry a marker
            // produced by a verified lookup only if the canonical row still binds.
            let origin = if event.source == SessionSource::Grok
                && event.metadata.get("_native_subagent_binding") == Some(&Value::Bool(true))
            {
                BindingOrigin::NativeChild
            } else {
                BindingOrigin::Ordinary
            };
            let binding = self
                .validate_platform_id(event, scope, origin)
                .await?
                .map(|(binding, _)| binding);
            let session = binding.as_ref();
            *admitted = session.and_then(BoundSession::session_binding);
            if matches!(scope, EpochScope::Local)
                && event.event_type == HookEventType::SessionEnd
                && let Some(session) = session
                && let Ok(id) = Uuid::parse_str(&session.row().id)
            {
                self.coordinator.clear_transcript_rechecks(id);
            }
            if event.event_type == HookEventType::SessionStart {
                self.enrich(event, scope).await;
            }
            let effects: &[PreparationEffect] =
                if session.is_some() && event.event_type != HookEventType::SessionStart {
                    &[ActivityPulse, MachineIngress]
                } else {
                    &[MachineIngress]
                };
            if let Some(response) = self.run_effects(event, scope, session, effects).await? {
                return Ok(Some(response));
            }
            if let Some(reason) = prepare_session_refs(
                event,
                session.map(|binding| binding.row().id.as_str()),
                self.refs,
            )
            .await
            {
                return Ok(Some(HookResponse {
                    decision: HookDecision::Block,
                    reason: Some(reason),
                    ..Default::default()
                }));
            }
            if session.is_none() || event.event_type == HookEventType::SessionEnd {
                return Ok(None);
            }
            let native_tool = event.source == SessionSource::Codex
                && matches!(
                    (
                        event.event_type,
                        event
                            .metadata
                            .get("_native_hook_type")
                            .and_then(Value::as_str)
                    ),
                    (HookEventType::BeforeTool, Some("PreToolUse"))
                        | (HookEventType::AfterTool, Some("PostToolUse"))
                );
            let remaining: &[PreparationEffect] = if native_tool {
                &[RecheckTranscript, ReconcileNativeBindings]
            } else {
                &[RecheckTranscript]
            };
            self.run_effects(event, scope, session, remaining).await
        })
    }

    fn reconcile<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        binding: &'a mut Option<SessionBinding>,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            if event.event_type == HookEventType::SessionStart {
                let local = matches!(scope, EpochScope::Local);
                // Only a local start's event takes the check's metadata, as before; any other
                // start is checked on a copy, so its event is left as it was.
                let mut copy;
                let checked = if local {
                    &mut *event
                } else {
                    copy = event.clone();
                    &mut copy
                };
                if let Some((session, _)) = self
                    .validate_platform_id(checked, scope, BindingOrigin::Ordinary)
                    .await?
                {
                    // The row verified for this scope; the caller checks it against the
                    // handler's response and the identity admitted before the handler ran.
                    *binding = session.session_binding();
                    if local && let Ok(id) = Uuid::parse_str(&session.row().id) {
                        self.coordinator.clear_transcript_rechecks(id);
                    }
                }
            }
            self.owner.reconcile(event).await
        })
    }

    fn record_post_compact<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        verified: VerifiedPostCompact,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            if !matches!(scope, EpochScope::Local) {
                return Ok(());
            }
            let Some((session, _)) = self
                .validate_platform_id(event, scope, BindingOrigin::Ordinary)
                .await?
            else {
                return Ok(());
            };
            if Uuid::parse_str(&session.row().id).ok() != Some(verified.parent_id) {
                return Ok(());
            }
            self.owner
                .record_post_compact(event, verified.parent_id, verified.received_at)
                .await
        })
    }

    fn tool_classes<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        self.owner.tool_classes(event)
    }
}

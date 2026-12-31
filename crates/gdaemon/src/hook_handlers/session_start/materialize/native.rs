//! Native row operations for the dormant SessionStart lifecycle.

use std::path::Path;

use gobby_agents::session_start_activation::{
    VerifiedSessionStartActivation, reconcile_bound_session_start_activation,
    reconcile_expired_session_start_activation,
};
use gobby_agents::spawn_resume_metadata::record_provider_native_session;
use gobby_core::{domain_error::DomainError, postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::clear_lineage::{
    ClearSuccessorClaims, VerifiedClearSuccessor, bind_verified_clear_successor,
};
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::{
    hook_rows::{
        HookLaunchBinding, HookLaunchRowKind, HookMutationScope, HookRegistration, HookRows,
        HookStartRefresh, RegistrationParent, StartRefreshKind,
        resume::HookResumeRebind,
        start_refresh::{CompactRefresh, HookStartTarget, StartFact},
    },
    processor::Processor,
    store::{RowLock, SessionSelector, session_rows},
    transcripts::paths::{TranscriptFolders, find_deferred_hook_transcript},
};
use gobby_tasks::write::claims::release_retired_session_claim;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    LifecycleEffect, LifecycleRow, LifecycleScope, MaterializedStart, RowAdmission,
    SessionStartWrite, StartLifecyclePorts, StartRow, StartRowKind, StartWrite, TerminalBinding,
    current_terminal_context, materialize_session_start,
};
use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::hook_handlers::{
    droid_compact_start::{DroidCompactStart, DroidCompactWitness, droid_compact_start},
    session_start::admission::{StartDisposition, StartMode, native::start_row},
};

/// Evidence from the native transcript owner for this delivery's admitted identity.
#[derive(Clone, Copy)]
pub struct AcceptedStartTranscript<'a> {
    pub machine: Uuid,
    pub project: Uuid,
    pub source: SessionSource,
    pub external_id: &'a str,
    pub path: &'a str,
}

pub struct NativeStartRows<'a> {
    pub pool: &'a Pool,
    pub rows: &'a HookRows<'a>,
    pub transcript_folders: &'a TranscriptFolders,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalBindAttempt {
    Initial,
    RetryAfterExpiry,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalBindOutcome {
    Bound,
    HeldByAnother,
    NoCandidate,
}

impl From<TerminalBindOutcome> for TerminalBinding {
    fn from(outcome: TerminalBindOutcome) -> Self {
        match outcome {
            TerminalBindOutcome::Bound => Self::Settled,
            TerminalBindOutcome::HeldByAnother => Self::RetryAfterExpiry,
            TerminalBindOutcome::NoCandidate => Self::NoCandidate,
        }
    }
}

impl From<TerminalBinding> for TerminalBindOutcome {
    fn from(binding: TerminalBinding) -> Self {
        match binding {
            TerminalBinding::Settled => Self::Bound,
            TerminalBinding::RetryAfterExpiry => Self::HeldByAnother,
            TerminalBinding::NoCandidate => Self::NoCandidate,
        }
    }
}

/// Physical terminal effects for a live start. Current context is untrusted evidence.
pub trait StartTerminalEffects: Sync {
    fn bind<'a>(
        &'a self,
        row: &'a LifecycleRow,
        current: Option<&'a Map<String, Value>>,
        attempt: TerminalBindAttempt,
    ) -> BoxFut<'a, Result<TerminalBindOutcome, HandlerError>>;

    fn expire_stale<'a>(
        &'a self,
        row: &'a LifecycleRow,
        current: Option<&'a Map<String, Value>>,
        initial: TerminalBindOutcome,
    ) -> BoxFut<'a, Result<(), HandlerError>>;

    fn record_clear_submit<'a>(
        &'a self,
        row: &'a LifecycleRow,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// Supporting owners and admitted inputs supplied by the composer.
pub struct NativeStartInputs<'a> {
    pub registration: HookRegistration<'a>,
    pub accepted_transcript: Option<AcceptedStartTranscript<'a>>,
    pub status: &'a StatusSink,
    pub workspace: &'a AgentWorkspaceBinding,
    pub processor: &'a Processor,
}

struct NativeStartLifecycle<'a> {
    rows: &'a NativeStartRows<'a>,
    scope: &'a LifecycleScope,
    predecessor: Option<StartRow>,
    input: NativeStartInputs<'a>,
    terminal: Option<&'a dyn StartTerminalEffects>,
    binding: Option<(Uuid, HookMutationScope)>,
}

struct ClearClaims<'a>(&'a Pool);

impl ClearSuccessorClaims for ClearClaims<'_> {
    fn release_if_owned(
        &self,
        task_id: Uuid,
        predecessor_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        Box::pin(async move {
            release_retired_session_claim(self.0, task_id, predecessor_id)
                .await
                .map_err(DomainError::internal)
        })
    }
}

pub async fn materialize_native_session_start(
    event: &mut HookEvent,
    scope: &LifecycleScope,
    admission: StartDisposition,
    rows: &NativeStartRows<'_>,
    input: NativeStartInputs<'_>,
    terminal: &dyn StartTerminalEffects,
) -> Result<MaterializedStart, HandlerError> {
    materialize_with_binding(event, scope, admission, rows, input, Some(terminal), None).await
}

pub(crate) async fn materialize_with_binding(
    event: &mut HookEvent,
    scope: &LifecycleScope,
    admission: StartDisposition,
    rows: &NativeStartRows<'_>,
    mut input: NativeStartInputs<'_>,
    terminal: Option<&dyn StartTerminalEffects>,
    binding: Option<(Uuid, HookMutationScope)>,
) -> Result<MaterializedStart, HandlerError> {
    if !rows.rows.is_local_session_start(scope.machine) {
        return Ok(MaterializedStart::Refuse(
            "SessionStart has no local lifecycle authority".into(),
        ));
    }
    // Admission strips an inherited launch from a fresh start's event (strip_inherited_launch),
    // so the registration follows the event as admitted, never the payload as delivered.
    if !event.data.contains_key("parent_session_id") {
        input.registration.parent = RegistrationParent::Infer;
    }
    if !event.data.contains_key("workflow_name") {
        input.registration.workflow_name = None;
    }
    if !event.data.contains_key("agent_depth") {
        input.registration.agent_depth = 0;
    }
    if matches!(
        &admission,
        StartDisposition::Materialize {
            mode: StartMode::Resume,
            row: None,
            ..
        }
    ) {
        input.registration.parent = RegistrationParent::Explicit(None);
        input.registration.workflow_name = None;
        input.registration.agent_depth = 0;
        input.registration.sandbox_enabled = None;
    }
    let predecessor = match &admission {
        StartDisposition::Materialize { clear_owner, .. } => clear_owner.clone(),
        _ => None,
    };
    let ports = NativeStartLifecycle {
        rows,
        scope,
        predecessor,
        input,
        terminal,
        binding,
    };
    materialize_session_start(event, scope, admission, &ports).await
}

impl StartLifecyclePorts for NativeStartLifecycle<'_> {
    fn derive_transcript<'a>(
        &'a self,
        event: &'a HookEvent,
        row: Option<&'a StartRow>,
        external_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(self.rows.derive_transcript(
            event,
            self.scope,
            row,
            external_id,
            self.input.accepted_transcript,
        ))
    }

    fn write<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: &'a LifecycleScope,
        write: SessionStartWrite<'a>,
        transcript: Option<&'a str>,
    ) -> BoxFut<'a, Result<StartWrite, HandlerError>> {
        Box::pin(self.rows.start_write_with_binding(
            event,
            scope,
            write,
            transcript,
            HookRegistration {
                ..self.input.registration
            },
            self.binding,
        ))
    }

    fn read(&self, id: Uuid) -> BoxFut<'_, Result<Option<LifecycleRow>, HandlerError>> {
        Box::pin(self.rows.read(id))
    }

    fn bind_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        retry: bool,
    ) -> BoxFut<'a, Result<TerminalBinding, HandlerError>> {
        Box::pin(async move {
            match self.terminal {
                Some(terminal) => bind_terminal(terminal, event, row, retry).await,
                // A held start has no refused bind to clean up and no terminal to settle.
                None => Ok(TerminalBinding::Settled),
            }
        })
    }

    fn expire_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        initial: TerminalBinding,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        match self.terminal {
            Some(terminal) => expire_terminal(terminal, event, row, initial),
            None => Box::pin(async { Ok(()) }),
        }
    }

    fn effect<'a>(
        &'a self,
        _event: &'a HookEvent,
        row: &'a LifecycleRow,
        effect: LifecycleEffect,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            use LifecycleEffect::*;
            let identity = &row.identity;
            let fact = match effect {
                ResetFreshIdentity => StartFact::FreshIdentity,
                PrepareIndex => StartFact::IndexAvailable,
                SeedParentTurn => StartFact::ParentTurn,
                RestoreFoundWorkGate => StartFact::RestoreFoundWork,
                RetireClearPredecessor => {
                    self.rows
                        .retire_clear_predecessor(
                            row,
                            self.predecessor.as_ref(),
                            &ClearClaims(self.rows.pool),
                            self.input.status,
                        )
                        .await?;
                    if let Some(predecessor) = self.predecessor.as_ref() {
                        self.input.processor.unregister(predecessor.id);
                    }
                    return Ok(());
                }
                BindWorkspace => {
                    return bind_workspace(self.rows.pool, self.input.workspace, row).await;
                }
                RecordClearSubmit => {
                    return match self.terminal {
                        Some(terminal) => terminal.record_clear_submit(row).await,
                        None => Ok(()),
                    };
                }
                RegisterTranscript => {
                    let Some(path) = row.transcript_path.as_deref() else {
                        return Ok(());
                    };
                    return register_current_transcript(
                        self.rows.pool,
                        self.input.processor,
                        identity,
                        path,
                    )
                    .await;
                }
                ExpireStaleTerminal => return Err(unavailable()),
                ExpireRegisteredParent => {
                    if self.binding.is_some() {
                        return Ok(());
                    }
                    let RegistrationParent::Explicit(Some(parent)) =
                        &self.input.registration.parent
                    else {
                        return Ok(());
                    };
                    if *parent == identity.id {
                        return Ok(());
                    }
                    // Only a parent of the admitted machine and project is expired; a failure
                    // keeps the answer (flow.py:426-427).
                    let scope = mutation_scope(self.scope.machine, self.scope.project);
                    if let Err(error) = self
                        .rows
                        .rows
                        .expire_registered_parent(*parent, scope)
                        .await
                    {
                        tracing::warn!(
                            error_class = error.class().as_str(),
                            "Failed to mark parent session as expired"
                        );
                    }
                    return Ok(());
                }
                RecordRunNativeSession => {
                    let Some(run) = row.agent_run_id else {
                        return Ok(());
                    };
                    // A database error is logged and the start continues (flow.py:744).
                    if let Err(error) = record_provider_native_session(
                        self.rows.pool,
                        run,
                        self.scope.machine,
                        identity.id,
                        &identity.external_id,
                    )
                    .await
                    {
                        tracing::debug!(?error, "Failed to record provider native session id");
                    }
                    return Ok(());
                }
            };
            let target = start_target(identity);
            match row.admission {
                RowAdmission::Live => self.rows.rows.settle_start_fact(target, fact).await,
                RowAdmission::OwnExpired => {
                    self.rows.rows.settle_expired_start_fact(target, fact).await
                }
            }
            .map_err(|_| unavailable())
        })
    }
}

fn lifecycle_row(mut row: SessionRow) -> Option<LifecycleRow> {
    let parent_id = row.parent_session_id;
    let agent_run_id = row.agent_run_id;
    let transcript_path = row.transcript_path.take();
    let terminal_context = row.terminal_context.take().and_then(|value| match value {
        Value::Object(context) => Some(context),
        _ => None,
    });
    Some(LifecycleRow {
        identity: start_row(row)?,
        parent_id,
        agent_run_id,
        transcript_path,
        terminal_context,
        admission: RowAdmission::Live,
    })
}

pub(crate) async fn register_current_transcript(
    pool: &Pool,
    processor: &Processor,
    identity: &StartRow,
    path: &str,
) -> Result<(), HandlerError> {
    let current = pool
        .transaction(None, async |tx| {
            let ids = [identity.id];
            session_rows(tx, SessionSelector::SessionIds(&ids), RowLock::None)
                .await
                .map(|mut rows| rows.pop())
        })
        .await
        .map_err(|_| unavailable())?;
    if !current.and_then(lifecycle_row).is_some_and(|current| {
        current.identity == *identity && current.transcript_path.as_deref() == Some(path)
    }) {
        return Ok(());
    }
    processor
        .register(identity.id, Path::new(path), identity.source.as_str())
        .await
        .map_err(|_| unavailable())
}

/// The terminal effects a deferred start owes its session on the first work prompt, in
/// Python's order (materialize.py:232-236, :272-284): the initial bind with the delivery's
/// terminal context, the context-reuse expiry of the session the same CLI ran before, then the
/// bind retry that expiry frees. A row that is not a start row has no terminal to settle.
pub async fn settle_deferred_terminal(
    terminal: &dyn StartTerminalEffects,
    event: &HookEvent,
    session: SessionRow,
) -> Result<(), HandlerError> {
    let Some(row) = lifecycle_row(session) else {
        return Ok(());
    };
    let binding = bind_terminal(terminal, event, &row, false).await?;
    expire_terminal(terminal, event, &row, binding).await?;
    if binding == TerminalBinding::RetryAfterExpiry {
        bind_terminal(terminal, event, &row, true).await?;
    }
    Ok(())
}

pub(super) async fn bind_terminal(
    terminal: &dyn StartTerminalEffects,
    event: &HookEvent,
    row: &LifecycleRow,
    retry: bool,
) -> Result<TerminalBinding, HandlerError> {
    let attempt = if retry {
        TerminalBindAttempt::RetryAfterExpiry
    } else {
        TerminalBindAttempt::Initial
    };
    terminal
        .bind(row, current_terminal_context(event), attempt)
        .await
        .map(Into::into)
}

pub(super) fn expire_terminal<'a>(
    terminal: &'a dyn StartTerminalEffects,
    event: &'a HookEvent,
    row: &'a LifecycleRow,
    initial: TerminalBinding,
) -> BoxFut<'a, Result<(), HandlerError>> {
    terminal.expire_stale(row, current_terminal_context(event), initial.into())
}

pub(crate) fn start_target(row: &StartRow) -> HookStartTarget<'_> {
    HookStartTarget {
        session_id: row.id,
        scope: mutation_scope(row.machine_id, row.project_id),
        source: row.source.as_str(),
        external_id: &row.external_id,
        session_type: session_type(row.kind),
    }
}

async fn bind_workspace(
    pool: &Pool,
    workspace: &AgentWorkspaceBinding,
    lifecycle: &LifecycleRow,
) -> Result<(), HandlerError> {
    let row = &lifecycle.identity;
    let input = VerifiedSessionStartActivation {
        session_id: row.id,
        project_id: Some(row.project_id),
        machine_id: row.machine_id,
        source: row.source,
    };
    let (external_id, kind) = (&row.external_id, session_type(row.kind));
    match lifecycle.admission {
        RowAdmission::Live => {
            reconcile_bound_session_start_activation(pool, workspace, input, external_id, kind)
                .await
        }
        RowAdmission::OwnExpired => {
            reconcile_expired_session_start_activation(pool, workspace, input, external_id, kind)
                .await
        }
    }
    .map(drop)
    .map_err(|_| unavailable())
}

impl NativeStartRows<'_> {
    pub async fn retire_clear_predecessor(
        &self,
        successor: &LifecycleRow,
        predecessor: Option<&StartRow>,
        claims: &dyn ClearSuccessorClaims,
        status: &StatusSink,
    ) -> Result<(), HandlerError> {
        let Some(predecessor) = predecessor else {
            return Ok(());
        };
        let current = &successor.identity;
        let retired = bind_verified_clear_successor(
            self.pool,
            VerifiedClearSuccessor {
                scope: mutation_scope(current.machine_id, current.project_id),
                source: current.source.as_str(),
                predecessor_id: predecessor.id,
                predecessor_external_id: &predecessor.external_id,
                successor_id: current.id,
                successor_external_id: &current.external_id,
            },
            claims,
            status,
        )
        .await
        .map_err(|_| unavailable())?;
        if retired.is_none() {
            return Err(HandlerError::Ingress {
                reason: "SessionStart clear predecessor changed".into(),
            });
        }
        Ok(())
    }

    pub async fn read(&self, id: Uuid) -> Result<Option<LifecycleRow>, HandlerError> {
        let row = self.rows.get(id).await.map_err(|_| unavailable())?;
        Ok(row.and_then(lifecycle_row))
    }

    pub async fn derive_transcript(
        &self,
        event: &HookEvent,
        scope: &LifecycleScope,
        selected: Option<&StartRow>,
        external_id: &str,
        accepted: Option<AcceptedStartTranscript<'_>>,
    ) -> Result<Option<String>, HandlerError> {
        let project = selected
            .filter(|row| scope.verified_precreated == Some(row.id))
            .map_or(scope.project, |row| row.project_id);
        if let Some(accepted) = accepted.filter(|accepted| {
            accepted.machine == scope.machine
                && accepted.project == project
                && accepted.source == event.source
                && accepted.external_id == external_id
                && !accepted.path.is_empty()
        }) {
            return Ok(Some(accepted.path.to_owned()));
        }
        let stored = if let Some(selected) = selected {
            let row = self
                .rows
                .get(selected.id)
                .await
                .map_err(|_| unavailable())?;
            row.filter(|row| {
                row.machine_id == scope.machine
                    && row.project_id == selected.project_id
                    && row.source == event.source.as_str()
                    && row.external_id == external_id
                    && row.session_type == session_type(selected.kind)
            })
            .and_then(|row| row.transcript_path)
        } else {
            None
        };
        let folders = self.transcript_folders.clone();
        let source = event.source.as_str();
        let external_id = external_id.to_owned();
        let cwd = event.cwd.clone();
        let reported = event
            .data
            .get("transcript_path")
            .and_then(Value::as_str)
            .map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            find_deferred_hook_transcript(
                &folders,
                source,
                &external_id,
                cwd.as_deref().map(Path::new),
                reported.as_deref().map(Path::new),
                stored.as_deref().map(Path::new),
            )
            .and_then(|path| path.into_os_string().into_string().ok())
        })
        .await
        .map_err(|_| unavailable())
    }

    /// The row a write answers with, when it answers with one.
    pub async fn write(
        &self,
        event: &HookEvent,
        scope: &LifecycleScope,
        request: SessionStartWrite<'_>,
        transcript: Option<&str>,
        registration: HookRegistration<'_>,
    ) -> Result<Option<Uuid>, HandlerError> {
        let written = self
            .start_write(event, scope, request, transcript, registration)
            .await?;
        Ok(match written {
            StartWrite::Row(id) => Some(id),
            StartWrite::Unavailable | StartWrite::Refused(_) => None,
        })
    }

    pub async fn start_write(
        &self,
        event: &HookEvent,
        scope: &LifecycleScope,
        request: SessionStartWrite<'_>,
        transcript: Option<&str>,
        registration: HookRegistration<'_>,
    ) -> Result<StartWrite, HandlerError> {
        self.start_write_with_binding(event, scope, request, transcript, registration, None)
            .await
    }

    async fn start_write_with_binding(
        &self,
        event: &HookEvent,
        scope: &LifecycleScope,
        request: SessionStartWrite<'_>,
        transcript: Option<&str>,
        registration: HookRegistration<'_>,
        binding: Option<(Uuid, HookMutationScope)>,
    ) -> Result<StartWrite, HandlerError> {
        let answer = |id: Option<Uuid>| id.map_or(StartWrite::Unavailable, StartWrite::Row);
        if event.event_type != HookEventType::SessionStart
            || event
                .machine_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
                != Some(scope.machine)
        {
            return Ok(StartWrite::Unavailable);
        }
        let observed = event.session_id.trim();
        if observed.is_empty() {
            return Ok(StartWrite::Unavailable);
        }
        let source = event.source.as_str();
        if let Some(binding) = binding {
            // A detached delivery can refresh only its admitted row. The other start
            // dispositions require a live proof of the caller.
            if !matches!(request, SessionStartWrite::Register { .. }) {
                return Ok(StartWrite::Unavailable);
            }
            let result = self
                .rows
                .register_bound_session(
                    HookRegistration {
                        external_id: observed,
                        source,
                        transcript_path: transcript,
                        ..registration
                    },
                    binding,
                )
                .await
                .map_err(|_| unavailable())?;
            return result.map(StartWrite::Row).ok_or_else(unavailable);
        }
        match request {
            SessionStartWrite::Register { .. } => self
                .rows
                .register_session(HookRegistration {
                    external_id: observed,
                    source,
                    machine_id: Some(scope.machine),
                    project_id: Some(scope.project),
                    transcript_path: transcript,
                    ..registration
                })
                .await
                .map(answer)
                .map_err(|_| unavailable()),
            SessionStartWrite::Refresh(row) => {
                if scope.verified_precreated != Some(row.id) || row.source != event.source {
                    return Ok(StartWrite::Unavailable);
                }
                let scope = mutation_scope(scope.machine, row.project_id);
                let external = observed;
                if !self
                    .rows
                    .bind_launch(HookLaunchBinding {
                        session_id: row.id,
                        scope,
                        source,
                        kind: match row.kind {
                            StartRowKind::Terminal => HookLaunchRowKind::Terminal,
                            StartRowKind::WebChat => HookLaunchRowKind::WebChat,
                        },
                        expected_external_id: &row.external_id,
                        observed_external_id: external,
                    })
                    .await
                    .map_err(|_| unavailable())?
                {
                    return Ok(StartWrite::Unavailable);
                }
                self.rows
                    .refresh_session_start(HookStartRefresh {
                        target: HookStartTarget {
                            scope,
                            external_id: external,
                            ..start_target(row)
                        },
                        accepted_transcript_path: transcript,
                        kind: StartRefreshKind::PreCreated {
                            terminal_context: registration.terminal_context,
                        },
                    })
                    .await
                    .map(|row| answer(row.map(|row| row.id)))
                    .map_err(|_| unavailable())
            }
            SessionStartWrite::Resume(row) => {
                let Some(resume) = scope
                    .verified_resume
                    .filter(|resume| resume.session_id == row.id && row.source == event.source)
                else {
                    return Ok(StartWrite::Unavailable);
                };
                self.rows
                    .rebind_resumed_terminal(HookResumeRebind {
                        session_id: row.id,
                        observed_owner: resume.owner,
                        scope: mutation_scope(scope.machine, row.project_id),
                        target_project_id: scope.project,
                        source,
                        observed_external_id: observed,
                        transcript_path: transcript,
                        terminal_context: registration.terminal_context,
                        workflow_name: registration.workflow_name,
                        agent_depth: registration.agent_depth,
                        sandbox_enabled: registration.sandbox_enabled,
                    })
                    .await
                    .map(|row| answer(row.map(|row| row.id)))
                    .map_err(|_| unavailable())
            }
            SessionStartWrite::Compact {
                row,
                rotated_external_id,
            } => {
                let Some(witness) = scope.verified_compact.as_ref().filter(|witness| {
                    witness.session_id == row.id
                        && witness.previous_external_id == row.external_id
                        && witness.rotated_external_id.as_deref() == rotated_external_id
                        && row.source == event.source
                        && row.kind == StartRowKind::Terminal
                }) else {
                    return Ok(StartWrite::Unavailable);
                };
                let scope = mutation_scope(scope.machine, scope.project);
                if let Some(rotated) = rotated_external_id {
                    if rotated != observed {
                        return Ok(StartWrite::Unavailable);
                    }
                    // An unsettled rotation reaches Python's reconcile with a rebind, which
                    // fails with its default text (flow.py:328-347).
                    let settled = droid_compact_start(
                        event,
                        DroidCompactStart {
                            scope,
                            witness: Some(DroidCompactWitness {
                                session_id: row.id,
                                previous_external_id: &witness.previous_external_id,
                            }),
                            accepted_transcript_path: transcript,
                        },
                        self.pool,
                        self.rows,
                    )
                    .await?;
                    return Ok(if settled {
                        StartWrite::Row(row.id)
                    } else {
                        compact_refused(&CompactRefresh::Unreconciled, row.id)
                    });
                }
                let target = HookStartTarget {
                    scope,
                    ..start_target(row)
                };
                let refreshed = self
                    .rows
                    .refresh_compact_start(target, transcript)
                    .await
                    .map_err(|_| unavailable())?;
                Ok(match refreshed {
                    CompactRefresh::Activated(activated) => StartWrite::Row(activated.id),
                    refused => compact_refused(&refused, row.id),
                })
            }
        }
    }
}

/// Python's compact refusal, `"{error_code}: {error}"` (flow.py:344-347,
/// session_activity.py:103-158).
fn compact_refused(refusal: &CompactRefresh, session: Uuid) -> StartWrite {
    StartWrite::Refused(match refusal {
        CompactRefresh::NotFound => {
            format!("session_not_found: Compact session {session} was not found.")
        }
        CompactRefresh::Deleted => {
            format!("session_deleted: Compact session {session} is deleted.")
        }
        CompactRefresh::Conflict => "compact_identity_conflict: Compact session identity \
            conflicts with populated or retained terminal rows."
            .to_owned(),
        CompactRefresh::Activated(_) | CompactRefresh::Unreconciled => {
            "compact_identity_reconciliation_failed: Compact session activity reconciliation \
             failed."
                .to_owned()
        }
    })
}

fn mutation_scope(machine_id: Uuid, project_id: Uuid) -> HookMutationScope {
    HookMutationScope {
        machine_id,
        project_id,
    }
}

fn session_type(kind: StartRowKind) -> &'static str {
    match kind {
        StartRowKind::Terminal => "terminal",
        StartRowKind::WebChat => "web_chat",
    }
}

fn unavailable() -> HandlerError {
    HandlerError::Handler {
        message: "SessionStart lifecycle storage operation failed".into(),
    }
}

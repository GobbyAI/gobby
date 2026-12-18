//! Native row operations for the dormant SessionStart lifecycle.

use std::path::Path;

use gobby_agents::session_start_activation::{
    VerifiedSessionStartActivation, reconcile_bound_session_start_activation,
};
use gobby_core::{domain_error::DomainError, postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::clear_lineage::{
    ClearSuccessorClaims, VerifiedClearSuccessor, bind_verified_clear_successor,
};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::{
    hook_rows::{
        HookLaunchBinding, HookLaunchRowKind, HookMutationScope, HookRegistration, HookRows,
        HookStartRefresh, RegistrationParent, StartRefreshKind,
        resume::HookResumeRebind,
        start_refresh::{HookStartTarget, StartFact},
    },
    processor::Processor,
    transcripts::paths::{TranscriptFolders, find_deferred_hook_transcript},
};
use gobby_tasks::write::claims::release_retired_session_claim;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    LifecycleEffect, LifecycleRow, LifecycleScope, MaterializedStart, SessionStartWrite,
    StartLifecyclePorts, StartRow, StartRowKind, TerminalBinding, current_terminal_context,
    materialize_session_start,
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
    terminal: &'a dyn StartTerminalEffects,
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
    mut input: NativeStartInputs<'_>,
    terminal: &dyn StartTerminalEffects,
) -> Result<MaterializedStart, HandlerError> {
    if !rows.rows.is_local_session_start(scope.machine) {
        return Ok(MaterializedStart::Refuse(
            "SessionStart has no local lifecycle authority".into(),
        ));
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
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>> {
        Box::pin(self.rows.write(
            event,
            scope,
            write,
            transcript,
            HookRegistration {
                ..self.input.registration
            },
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
        Box::pin(async move { bind_terminal(self.terminal, event, row, retry).await })
    }

    fn expire_terminal<'a>(
        &'a self,
        event: &'a HookEvent,
        row: &'a LifecycleRow,
        initial: TerminalBinding,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        expire_terminal(self.terminal, event, row, initial)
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
                    return self
                        .rows
                        .retire_clear_predecessor(
                            row,
                            self.predecessor.as_ref(),
                            &ClearClaims(self.rows.pool),
                            self.input.status,
                        )
                        .await;
                }
                BindWorkspace => {
                    return bind_workspace(self.rows.pool, self.input.workspace, identity).await;
                }
                RecordClearSubmit => return self.terminal.record_clear_submit(row).await,
                RegisterTranscript => {
                    let Some(path) = row.transcript_path.as_deref() else {
                        return Ok(());
                    };
                    if !self.rows.read(identity.id).await?.is_some_and(|current| {
                        current.identity == *identity
                            && current.transcript_path.as_deref() == Some(path)
                    }) {
                        return Ok(());
                    }
                    return self
                        .input
                        .processor
                        .register(identity.id, Path::new(path), identity.source.as_str())
                        .await
                        .map_err(|_| unavailable());
                }
                ExpireStaleTerminal => return Err(unavailable()),
            };
            self.rows
                .rows
                .settle_start_fact(start_target(identity), fact)
                .await
                .map_err(|_| unavailable())
        })
    }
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

fn start_target(row: &StartRow) -> HookStartTarget<'_> {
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
    row: &StartRow,
) -> Result<(), HandlerError> {
    reconcile_bound_session_start_activation(
        pool,
        workspace,
        VerifiedSessionStartActivation {
            session_id: row.id,
            project_id: Some(row.project_id),
            machine_id: row.machine_id,
            source: row.source,
        },
        &row.external_id,
        session_type(row.kind),
    )
    .await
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
        Ok(row.and_then(|mut row| {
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
            })
        }))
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

    pub async fn write(
        &self,
        event: &HookEvent,
        scope: &LifecycleScope,
        request: SessionStartWrite<'_>,
        transcript: Option<&str>,
        registration: HookRegistration<'_>,
    ) -> Result<Option<Uuid>, HandlerError> {
        if event.event_type != HookEventType::SessionStart
            || event
                .machine_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
                != Some(scope.machine)
        {
            return Ok(None);
        }
        let observed = event.session_id.trim();
        if observed.is_empty() {
            return Ok(None);
        }
        let source = event.source.as_str();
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
                .map_err(|_| unavailable()),
            SessionStartWrite::Refresh(row) => {
                if scope.verified_precreated != Some(row.id) || row.source != event.source {
                    return Ok(None);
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
                    return Ok(None);
                }
                self.refresh(
                    row,
                    scope,
                    external,
                    transcript,
                    StartRefreshKind::PreCreated {
                        terminal_context: registration.terminal_context,
                    },
                )
                .await
            }
            SessionStartWrite::Resume(row) => {
                let Some(resume) = scope
                    .verified_resume
                    .filter(|resume| resume.session_id == row.id && row.source == event.source)
                else {
                    return Ok(None);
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
                    .map(|row| row.map(|row| row.id))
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
                    return Ok(None);
                };
                let scope = mutation_scope(scope.machine, scope.project);
                if let Some(rotated) = rotated_external_id {
                    if rotated != observed {
                        return Ok(None);
                    }
                    return droid_compact_start(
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
                    .await
                    .map(|settled| settled.then_some(row.id));
                }
                self.refresh(
                    row,
                    scope,
                    &row.external_id,
                    transcript,
                    StartRefreshKind::CanonicalCompact,
                )
                .await
            }
        }
    }

    async fn refresh(
        &self,
        row: &StartRow,
        scope: HookMutationScope,
        external_id: &str,
        transcript: Option<&str>,
        kind: StartRefreshKind<'_>,
    ) -> Result<Option<Uuid>, HandlerError> {
        self.rows
            .refresh_session_start(HookStartRefresh {
                target: HookStartTarget {
                    scope,
                    external_id,
                    ..start_target(row)
                },
                accepted_transcript_path: transcript,
                kind,
            })
            .await
            .map(|row| row.map(|row| row.id))
            .map_err(|_| unavailable())
    }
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

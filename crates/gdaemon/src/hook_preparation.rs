//! Dormant Sessions owner for hook preparation.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use gobby_agents::activation::ActivationOutcome;
use gobby_agents::session_start_activation::{
    VerifiedSessionStartActivation, reconcile_session_start_activation,
};
use gobby_core::{
    hook_ledger::EpochScope,
    postgres_pool::{Pool, TransactionError},
    route_family::BoxFut,
    session_variables::{SessionVariableMutation, mutate_in},
};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        coordinator::{SessionCoordinator, StartupKey, StartupMark, StartupRegistration},
        lookup::{BindingRow, BoundSession},
        preparation::{PreparationEffect, PreparationOwner, SelectedSession, Selection},
    },
};
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::hook_rows::{CompactRecovery, HookMutationScope, HookRows};
use gobby_sessions::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::ports::AutomaticTerminalRepair;
use gobby_sessions::processor::Processor;
use gobby_sessions::transcripts::paths::{
    TranscriptFolders, find_hook_transcript_replacement, usable_hook_transcript,
};
use gobby_tasks::detail::get_worked_on_task;
use gobby_workflows::{
    engine::{
        driver::{DriverError, PassProject},
        tool_class::ToolClassPolicy,
    },
    event::{HookEvent, HookEventType, HookResponse, SessionSource},
};
use serde_json::{Map, Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::front_door::hook_runtime::policy::SessionActivation;
use crate::hook_handlers::session_start::terminal_owner::native::ProvenPane;
use crate::hook_handlers::session_start::terminal_owner::native::reported_pane::without_pane;
use crate::hook_preparation_reads::read_preparation_selection;
use crate::hook_receipt_settlement::settle_session_receipts;
use crate::hook_startup_registration::HookStartupRegistration;

/// Dormant activation binding for verified local SessionStart definitions.
pub struct SessionStartDefinitionActivation {
    pool: Arc<Pool>,
    workspace: AgentWorkspaceBinding,
    hub_machine: Uuid,
}

impl SessionStartDefinitionActivation {
    pub fn new(pool: Arc<Pool>, workspace: AgentWorkspaceBinding, hub_machine: Uuid) -> Self {
        Self {
            pool,
            workspace,
            hub_machine,
        }
    }
}

impl SessionActivation for SessionStartDefinitionActivation {
    fn reconcile<'a>(
        &'a self,
        event: &'a HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        hook_scope: Option<EpochScope>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if (event.event_type, hook_scope)
                != (HookEventType::SessionStart, Some(EpochScope::Local))
            {
                return Ok(());
            }
            let input = VerifiedSessionStartActivation {
                session_id,
                project_id: project,
                machine_id: self.hub_machine,
                source: event.source,
            };
            let outcome = reconcile_session_start_activation(&self.pool, &self.workspace, input)
                .await
                .map_err(|error| {
                    tracing::debug!(?error, "SessionStart definition activation failed");
                    DriverError::SeamUnavailable
                })?;
            // The owner has completed any authorized writes. The rule pass has no
            // definition fallback to apply for a held or unbound session here.
            if let Some(ActivationOutcome::Held { status, .. }) = outcome {
                tracing::debug!(status, "SessionStart definition activation held");
            }
            Ok(())
        })
    }
}

/// Dormant activation binding for the SessionStart transcript recheck.
pub struct SessionStartTranscriptActivation {
    pool: Arc<Pool>,
    status: StatusSink,
    coordinator: Arc<SessionCoordinator>,
    hub_machine: Uuid,
    folders: Option<TranscriptFolders>,
}

impl SessionStartTranscriptActivation {
    /// `folders` are the configured transcript folders; without them no transcript is discovered.
    pub fn new(
        pool: Arc<Pool>,
        status: StatusSink,
        coordinator: Arc<SessionCoordinator>,
        hub_machine: Uuid,
        folders: Option<TranscriptFolders>,
    ) -> Self {
        Self {
            pool,
            status,
            coordinator,
            hub_machine,
            folders,
        }
    }
}

impl SessionActivation for SessionStartTranscriptActivation {
    fn reconcile<'a>(
        &'a self,
        event: &'a HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
        hook_scope: Option<EpochScope>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let (HookEventType::SessionStart, Some(EpochScope::Local), Some(project_id)) =
                (event.event_type, hook_scope, project)
            else {
                return Ok(());
            };
            let rows = HookRows::new(&self.pool, &self.status, None, self.hub_machine);
            let mut owner = HookPreparationOwner::new(
                &self.pool,
                &rows,
                &self.coordinator,
                self.hub_machine,
                PassProject::Project(project_id),
            );
            if let Some(folders) = &self.folders {
                owner.attach_transcript_folders(folders);
            }
            owner
                .recheck_transcript(
                    event,
                    session_id,
                    HookMutationScope {
                        machine_id: self.hub_machine,
                        project_id,
                    },
                )
                .await
                .map_err(|_| DriverError::SeamUnavailable)
        })
    }
}

/// Binds the session-row preparation effects to the admitted project's Sessions owner.
pub struct HookPreparationOwner<'a> {
    pool: &'a Pool,
    startup: HookStartupRegistration<'a>,
    rows: &'a HookRows<'a>,
    coordinator: &'a SessionCoordinator,
    hub_machine: Uuid,
    project: PassProject,
    processor: Option<&'a Processor>,
    transcript_folders: Option<&'a TranscriptFolders>,
    proven_pane: Option<&'a ProvenPane>,
    /// This delivery's preparation brought its expired session back.
    revived: AtomicBool,
}

impl<'a> HookPreparationOwner<'a> {
    pub fn new(
        pool: &'a Pool,
        rows: &'a HookRows<'a>,
        coordinator: &'a SessionCoordinator,
        hub_machine: Uuid,
        project: PassProject,
    ) -> Self {
        Self {
            pool,
            startup: HookStartupRegistration::new(pool, rows),
            rows,
            coordinator,
            hub_machine,
            project,
            processor: None,
            transcript_folders: None,
            proven_pane: None,
            revived: AtomicBool::new(false),
        }
    }

    /// The proof a reported pane needs. Without it no reported pane is stored.
    pub(crate) fn attach_proven_pane(&mut self, pane: &'a ProvenPane) {
        self.proven_pane = Some(pane);
    }

    /// The configured transcript folders the transcript recheck discovers in.
    pub(crate) fn attach_transcript_folders(&mut self, folders: &'a TranscriptFolders) {
        self.transcript_folders = Some(folders);
    }

    pub(crate) fn attach_processor(&mut self, processor: &'a Processor) {
        self.processor = Some(processor);
    }

    pub(crate) fn has_processor(&self) -> bool {
        self.processor.is_some()
    }

    pub(crate) async fn record_activity_pulse(
        &self,
        scope: EpochScope,
        session: &BoundSession,
        pulse: &ActivityPulse,
    ) -> Result<Option<HookResponse>, DispatchError> {
        let PassProject::Project(project_id) = self.project else {
            return Err(DispatchError::CallerScopeRefused);
        };
        let session_id = &session.row().id;
        let id = Uuid::parse_str(session_id).map_err(|_| DispatchError::CallerScopeRefused)?;
        let machine_id = scope.machine().unwrap_or(self.hub_machine);
        self.pool
            .transaction(None, async |tx| -> Result<_, TransactionError> {
                // An end or prune must take the row after this pulse, or commit first
                // and make this lookup ineligible. No pulse survives an ended-row replay.
                if tx
                    .query_opt(
                        "SELECT 1 FROM sessions
                         WHERE id = $1 AND machine_id = $2 AND project_id = $3 AND status = ANY($4)
                         FOR SHARE",
                        &[
                            &id,
                            &machine_id,
                            &project_id,
                            &TERMINAL_OWNER_STATUSES.as_slice(),
                        ],
                    )
                    .await?
                    .is_some()
                {
                    pulse.record(session_id, chrono::Utc::now());
                }
                Ok(None)
            })
            .await
            .map_err(|_| DispatchError::SeamUnavailable)
    }

    pub(crate) async fn record_machine_ingress(
        &self,
        event: &HookEvent,
        scope: EpochScope,
    ) -> Result<Option<HookResponse>, DispatchError> {
        let machine = scope.machine().unwrap_or(self.hub_machine);
        let field = |aliases: &[&str]| {
            aliases.iter().find_map(|key| {
                event
                    .data
                    .get(*key)?
                    .as_str()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            })
        };
        let metadata = gobby_sessions::register::MachineIngressMetadata {
            hostname: field(&["hostname", "host_name", "host"]),
            os: field(&["os", "platform", "operating_system"]),
            label: field(&["machine_label", "machineLabel"]),
            tailscale_name: field(&["tailscale_name", "tailscaleName"]),
        };
        if let Err(error) =
            gobby_sessions::register::refresh_machine_ingress(self.pool, machine, metadata).await
        {
            tracing::debug!(%machine, %error, "Could not refresh machine from hook ingress");
        }
        Ok(None)
    }

    pub(crate) async fn settle_receipts(
        &self,
        inbox: &Path,
        scope: EpochScope,
        session: &BoundSession,
    ) -> Result<Option<HookResponse>, DispatchError> {
        let PassProject::Project(project_id) = self.project else {
            return Err(DispatchError::CallerScopeRefused);
        };
        let admitted = HookMutationScope {
            machine_id: scope.machine().unwrap_or(self.hub_machine),
            project_id,
        };
        settle_session_receipts(self.pool, inbox, session, admitted).await?;
        Ok(None)
    }

    pub(crate) async fn record_post_compact(
        &self,
        event: &HookEvent,
        parent_id: Uuid,
        received_at: OffsetDateTime,
    ) -> Result<(), DispatchError> {
        const MARKER: &str = "compact_notification_started_at";
        let PassProject::Project(project_id) = self.project else {
            return Ok(());
        };
        let value = Value::String(received_at.format(&Rfc3339).map_err(storage_unavailable)?);
        let lock = SessionVariableMutation {
            session_id: parent_id,
        };
        let source = event.source.as_str();
        self.pool
            .transaction(Some(&lock), async |tx| {
                let parent = tx
                    .query_opt(
                        "SELECT id FROM sessions
                         WHERE id = $1 AND machine_id = $2 AND project_id = $3
                           AND source = $4 AND external_id = $5
                         FOR SHARE",
                        &[
                            &parent_id,
                            &self.hub_machine,
                            &project_id,
                            &source,
                            &event.session_id,
                        ],
                    )
                    .await?;
                if parent.is_some() {
                    mutate_in(tx, parent_id, &[MARKER], false, |variables| {
                        let changed = variables.get(MARKER) != Some(&value);
                        if changed {
                            variables.insert(MARKER.to_owned(), value);
                        }
                        ((), changed)
                    })
                    .await?;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await
            .map_err(storage_unavailable)
    }

    /// Repairs a Codex terminal's saved native seat, then binds the pane the row stores when
    /// the delivery's peer is proven to sit in it.
    pub(crate) async fn repair_terminal_seat(
        &self,
        event: HookEventType,
        session: &BoundSession,
        repair: Option<&dyn AutomaticTerminalRepair>,
        pane: Option<&ProvenPane>,
    ) -> Result<(), DispatchError> {
        let PassProject::Project(project_id) = self.project else {
            return Err(DispatchError::CallerScopeRefused);
        };
        let id =
            Uuid::parse_str(&session.row().id).map_err(|_| DispatchError::CallerScopeRefused)?;
        let row = self
            .rows
            .get(id)
            .await
            .map_err(storage_unavailable)?
            .filter(|row| row.machine_id == self.hub_machine && row.project_id == project_id)
            .ok_or(DispatchError::CallerScopeRefused)?;
        if let Some(repair) = repair
            && row.session_type == "terminal"
        {
            let claude_prompt =
                row.source == SessionSource::Claude.as_str() && event == HookEventType::BeforeAgent;
            let should_repair = if claude_prompt {
                self.pool
                    .read_snapshot(async |tx| -> Result<_, TransactionError> {
                        Ok(tx
                            .query_opt(
                                "SELECT 1 FROM terminals
                                 WHERE session_id = $1 AND machine_id = $2
                                   AND state IN ('pending', 'live') LIMIT 1",
                                &[&id, &self.hub_machine],
                            )
                            .await?
                            .is_none())
                    })
                    .await
                    .map_err(storage_unavailable)?
            } else {
                row.source == SessionSource::Codex.as_str()
            };
            if should_repair {
                let refusal = repair.repair(&row).await.map_err(storage_unavailable)?;
                // Codex repairs on every hook; the prompt alone keeps this to a line a turn.
                if event == HookEventType::BeforeAgent
                    && let Some(reason) = refusal
                {
                    tracing::info!(target: "gobby.hooks", session = %id, reason, "seat repair refused");
                }
            }
        }
        if let Some(pane) = pane {
            let revived = self.revived.load(Ordering::Relaxed);
            pane.attempt(event, &row, revived).await;
        }
        Ok(())
    }

    async fn enrich_task_context(&self, event: &mut HookEvent, session: &BoundSession) {
        if event.task_id.is_some() {
            event
                .metadata
                .insert("_task_id_origin".into(), json!("explicit"));
        }
        let PassProject::Project(project) = self.project else {
            return;
        };
        let result = async {
            let client = self.pool.get().await?;
            let task = get_worked_on_task(
                &client,
                &session.row().id,
                project,
                event.task_id.as_deref(),
            )
            .await?;
            Ok::<_, anyhow::Error>(task)
        }
        .await;
        let task = match result {
            Ok(Some(task)) => task,
            Ok(None) => return,
            Err(_) => {
                tracing::warn!("Failed to resolve active task");
                return;
            }
        };
        let (Some(id), Some(title)) = (
            task.get("id").and_then(Value::as_str),
            task.get("title").and_then(Value::as_str),
        ) else {
            return;
        };
        let state = task.get("state").unwrap_or(&Value::Null);
        let label = if state["is_closed"] == true {
            "closed"
        } else if state["is_escalated"] == true {
            "escalated"
        } else {
            "ready"
        };
        if event.task_id.is_none() {
            event.task_id = Some(id.to_owned());
            event
                .metadata
                .insert("_task_id_origin".into(), json!("session_context"));
        }
        event.metadata.insert(
            "_task_context".into(),
            json!({"id": id, "title": title, "state": label}),
        );
        event.metadata.insert("_task_title".into(), json!(title));
    }

    async fn recheck_transcript(
        &self,
        event: &HookEvent,
        id: Uuid,
        scope: HookMutationScope,
    ) -> Result<(), DispatchError> {
        let row = self
            .rows
            .get(id)
            .await
            .map_err(storage_unavailable)?
            .filter(|row| row.machine_id == scope.machine_id && row.project_id == scope.project_id)
            .ok_or(DispatchError::CallerScopeRefused)?;
        if let Some(stored) = row.transcript_path.as_deref()
            && {
                let folders = self.transcript_folders.cloned();
                let (source, path) = (row.source.clone(), Path::new(stored).to_owned());
                tokio::task::spawn_blocking(move || {
                    usable_hook_transcript(folders.as_ref(), &source, &path)
                })
                .await
                .map_err(storage_unavailable)?
            }
        {
            if let Some(processor) = self.processor {
                processor
                    .register(id, Path::new(stored), &row.source)
                    .await
                    .map_err(storage_unavailable)?;
            }
            return Ok(());
        }
        if !self.coordinator.reserve_transcript_recheck(id) {
            return Ok(());
        }
        let source = row.source.clone();
        let external_id = row.external_id.clone();
        let cwd = event
            .data
            .get("cwd")
            .and_then(Value::as_str)
            .or(event.cwd.as_deref())
            .map(str::to_owned);
        let reported = event
            .data
            .get("transcript_path")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let folders = self.transcript_folders.cloned();
        let discovered = tokio::task::spawn_blocking(move || {
            find_hook_transcript_replacement(
                folders.as_ref(),
                &source,
                &external_id,
                cwd.as_deref().map(Path::new),
                reported.as_deref().map(str::trim).map(Path::new),
            )
        })
        .await
        .map_err(storage_unavailable)?
        .map_err(storage_unavailable)?;
        if let Some(path) = discovered.as_deref().and_then(Path::to_str) {
            let associated = self
                .rows
                .update_transcript_path_in_scope(scope, &row, path)
                .await
                .map_err(storage_unavailable)?
                .ok_or(DispatchError::CallerScopeRefused)?;
            if associated.transcript_path.as_deref() == Some(path) {
                self.coordinator.clear_transcript_rechecks(id);
                if let Some(processor) = self.processor {
                    processor
                        .register(id, Path::new(path), &associated.source)
                        .await
                        .map_err(storage_unavailable)?;
                }
            }
        }
        Ok(())
    }
}

impl StartupRegistration for HookPreparationOwner<'_> {
    fn read_mark<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        self.startup.read_mark(key)
    }

    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        event: &'a HookEvent,
        mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        self.startup.register(key, event, mark)
    }

    fn delete_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        self.startup.delete_mark(key)
    }
}

impl PreparationOwner for HookPreparationOwner<'_> {
    fn select<'a>(
        &'a self,
        event: &'a HookEvent,
        scope: EpochScope,
        how: Selection<'a>,
    ) -> BoxFut<'a, Result<SelectedSession, DispatchError>> {
        Box::pin(read_preparation_selection(
            self.rows,
            scope.machine().unwrap_or(self.hub_machine),
            self.project,
            event,
            how,
        ))
    }

    fn effect<'a>(
        &'a self,
        event: &'a mut HookEvent,
        scope: EpochScope,
        session: Option<&'a BoundSession>,
        effect: PreparationEffect,
    ) -> BoxFut<'a, Result<Option<HookResponse>, DispatchError>> {
        Box::pin(async move {
            match effect {
                PreparationEffect::EnrichTaskContext => {
                    if let Some(session) = session {
                        self.enrich_task_context(event, session).await;
                    }
                    return Ok(None);
                }
                PreparationEffect::ReviveExpired
                    if event.event_type == HookEventType::SessionEnd =>
                {
                    return Ok(None);
                }
                PreparationEffect::RecheckTranscript
                    if !matches!(scope, EpochScope::Local)
                        || !matches!(
                            event.event_type,
                            HookEventType::BeforeTool
                                | HookEventType::AfterTool
                                | HookEventType::AfterAgent
                                | HookEventType::Stop
                        ) =>
                {
                    return Ok(None);
                }
                PreparationEffect::RecoverCompact if !matches!(scope, EpochScope::Local) => {
                    return Ok(None);
                }
                PreparationEffect::RecoverCompact
                | PreparationEffect::BackfillTerminal
                | PreparationEffect::ReviveExpired
                | PreparationEffect::RecheckTranscript => {}
                _ => return Err(DispatchError::SeamUnavailable),
            }
            let Some(session) = session else {
                return Ok(None);
            };
            let PassProject::Project(project) = self.project else {
                return Err(DispatchError::CallerScopeRefused);
            };
            let id = Uuid::parse_str(&session.row().id)
                .map_err(|_| DispatchError::CallerScopeRefused)?;
            let mutation_scope = HookMutationScope {
                machine_id: scope.machine().unwrap_or(self.hub_machine),
                project_id: project,
            };
            if effect == PreparationEffect::RecoverCompact {
                self.recover_compact(event, id, mutation_scope).await?;
                return Ok(None);
            }
            if effect == PreparationEffect::RecheckTranscript {
                self.recheck_transcript(event, id, mutation_scope).await?;
                return Ok(None);
            }
            if effect == PreparationEffect::BackfillTerminal {
                let context = event
                    .data
                    .get("terminal_context")
                    .and_then(Value::as_object);
                match (context, scope) {
                    (Some(context), EpochScope::Local) => {
                        return self
                            .backfill_local(id, mutation_scope, context)
                            .await?
                            .map(|_| None)
                            .ok_or(DispatchError::CallerScopeRefused);
                    }
                    // This host's kernel proves nothing about another machine's pane.
                    _ => {
                        self.rows
                            .backfill_terminal_context_in_scope(id, mutation_scope, context)
                            .await
                    }
                }
            } else {
                let revived = self
                    .rows
                    .revive_expired_terminal_session_reporting(id, Some(mutation_scope), false)
                    .await;
                if let Ok(Some((_, true))) = revived {
                    self.revived.store(true, Ordering::Relaxed);
                }
                revived.map(|revived| revived.map(|(row, _)| row))
            }
            .map_err(storage_unavailable)?
            .ok_or(DispatchError::CallerScopeRefused)?;
            Ok(None)
        })
    }

    fn reconcile<'a>(&'a self, _event: &'a mut HookEvent) -> BoxFut<'a, Result<(), DispatchError>> {
        unavailable()
    }

    fn tool_classes<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<ToolClassPolicy, DispatchError>> {
        unavailable()
    }
}

impl HookPreparationOwner<'_> {
    /// Merges a local hook's terminal context, its pane only as far as the delivery proves it.
    async fn backfill_local(
        &self,
        id: Uuid,
        scope: HookMutationScope,
        context: &Map<String, Value>,
    ) -> Result<Option<SessionRow>, DispatchError> {
        if let Some(pane) = self.proven_pane {
            return pane
                .backfill(self.rows, id, scope, context)
                .await
                .map_err(storage_unavailable);
        }
        self.rows
            .backfill_terminal_context_in_scope(id, scope, Some(&without_pane(context)))
            .await
            .map_err(storage_unavailable)
    }

    async fn recover_compact(
        &self,
        event: &mut HookEvent,
        id: Uuid,
        scope: HookMutationScope,
    ) -> Result<(), DispatchError> {
        let Some(context) = event
            .data
            .get("terminal_context")
            .and_then(Value::as_object)
        else {
            return Err(DispatchError::CallerScopeRefused);
        };
        let result = self
            .rows
            .recover_compact_in_scope(id, scope, event.source.as_str(), context)
            .await
            .map_err(|_| DispatchError::SeamUnavailable)?;
        let (code, error, conflicting_ids) = match result {
            CompactRecovery::Recovered(external_id) => {
                let observed = std::mem::replace(&mut event.session_id, external_id);
                event
                    .metadata
                    .insert("_observed_external_id".into(), Value::String(observed));
                event.metadata.remove("_session_resolution_error");
                return Ok(());
            }
            CompactRecovery::Conflict(ids) => (
                "compact_identity_conflict",
                "Compact session identity conflicts with populated or retained terminal rows.",
                ids,
            ),
            CompactRecovery::Ambiguous(ids) => (
                "compact_identity_ambiguous",
                "Compact continuation matches multiple persisted sessions.",
                ids,
            ),
            CompactRecovery::Changed => (
                "compact_identity_conflict",
                "Compact continuation changed before it could be recovered.",
                Vec::new(),
            ),
        };
        event.metadata.remove("_platform_session_id");
        event.metadata.remove("_observed_external_id");
        event.metadata.insert(
            "_session_resolution_error".into(),
            serde_json::json!({
                "error": error, "error_code": code, "conflicting_session_ids": conflicting_ids,
            }),
        );
        Ok(())
    }
}

fn unavailable<T: 'static>() -> BoxFut<'static, Result<T, DispatchError>> {
    Box::pin(async { Err(DispatchError::SeamUnavailable) })
}

fn storage_unavailable(error: impl std::fmt::Display) -> DispatchError {
    tracing::debug!(%error, "Hook preparation session storage unavailable");
    DispatchError::SeamUnavailable
}

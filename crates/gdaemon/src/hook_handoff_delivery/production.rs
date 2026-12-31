use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use gobby_agents::messaging::mailbox::{Mailbox, Message, WakeDispatcher, WakeOutcome};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::postgres_pool::Pool;
use gobby_core::recovery_step::{NativeRecoveryStep, StepInput, StepOutput};
use gobby_core::route_family::BoxFut;
use gobby_core::tool_outcomes::hook_event_tool_outcome;
use gobby_sessions::compact_continuation::SameTerminal;
use gobby_sessions::handoff_dispatch::ClaimSite;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::model::SessionRow;
use gobby_sessions::tail_cursor::TailCursor;
use gobby_sessions::transcript_service::{HubTranscripts, TranscriptHost};
use gobby_terminals::repository::{self, Terminal, session_binding};
use gobby_terminals::write::verified_submit::VerifiedSubmitRequest;
use gobby_terminals::write_api::{ActionHold, Route};
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::Value;
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use super::boundary::{BoundaryBinding, TerminalProcess};
use super::owner::{CodexReadiness, ContinuationScheduler};
use super::watch::{Readiness, observe_compact_transcript};
use super::{ContinuationTarget, Owner, StagedDelivery, command::command_for_source};
use crate::hook_handlers::compact_continuation::{
    BoundaryWaiter, ContinuationError, Delivery, Effect, Owner as ContinuationOwner, Target,
    TypedDelivery, compact_text,
};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::continuation_delivery::{
    ContinuationDelivery, ContinuationHost, NativeCompactComposer, NativeContinuationHost,
    PromptReceiptBook, RecoveredLocalPane, VerifiedLocalPane, open_compact_cursor,
};
use crate::run_terminal::{GtermRunHost, RunHost};
use crate::state::TerminalRouteSlot;
use crate::wake_host::{LedgerProbe, NativeComposerLedger};

type ResolveContinuation =
    Box<dyn FnOnce(Uuid) -> BoxFut<'static, Option<ContinuationTarget>> + Send>;
type DeliveryInputs = StagedDelivery<
    BoxFut<'static, Option<NativeCompactComposer>>,
    BoxFut<'static, bool>,
    ResolveContinuation,
>;

struct PaneHost {
    pool: Arc<Pool>,
    machine: Uuid,
    route: TerminalRouteSlot,
    ledger: Arc<NativeComposerLedger>,
    receipts: Arc<PromptReceiptBook>,
    screen: Arc<dyn RunHost>,
}

pub(crate) struct ProductionHandoff {
    owner: Arc<Owner>,
    panes: Arc<PaneHost>,
    continuation: Arc<ContinuationOwner>,
    transcripts: Arc<TranscriptHost>,
    config: watch::Receiver<ConfigEpoch>,
}

/// The dead handoff slot. It runs on every worker start; the daemon's one `Owner` keeps its
/// own live attempts, so a respawn resumes only what no live owner holds.
impl NativeRecoveryStep for ProductionHandoff {
    fn run<'a>(
        &'a self,
        _: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            if input.barrier_complete == Some(true) {
                self.resume().await.map_err(|error| HookError::Ordinary {
                    message: format!(
                        "Native handoff recovery could not start: {}",
                        error.class().as_str()
                    ),
                })?;
            }
            Ok(StepOutput::Done)
        })
    }
}

impl ProductionHandoff {
    pub(crate) fn new(
        owner: Arc<Owner>,
        pool: Arc<Pool>,
        machine: Uuid,
        (route, ledger): (TerminalRouteSlot, Arc<NativeComposerLedger>),
        transcripts: Arc<TranscriptHost>,
        config: watch::Receiver<ConfigEpoch>,
        home: &Path,
    ) -> Self {
        let panes = Arc::new(PaneHost {
            pool: Arc::clone(&pool),
            machine,
            route,
            ledger,
            receipts: Arc::default(),
            screen: Arc::new(GtermRunHost::new(
                Arc::clone(&pool),
                home.to_path_buf(),
                machine,
            )),
        });
        let continuation = Arc::new(ContinuationOwner::new(
            Arc::clone(&pool),
            Arc::new(Mailbox::new(pool, Arc::new(QueuedOnly))),
            Arc::new(CompactBoundary(Arc::downgrade(&owner), Arc::clone(&panes))),
            Arc::new(TerminalContinuation {
                panes: Arc::clone(&panes),
                pane: None,
                attempt: None,
            }),
            Arc::new(ContinuationScheduler(Arc::downgrade(&owner))),
        ));
        Self {
            owner,
            panes,
            continuation,
            transcripts,
            config,
        }
    }

    pub(crate) fn receipts(&self) -> &PromptReceiptBook {
        &self.panes.receipts
    }

    pub(crate) async fn prompt_terminal(&self, binding: WakeBinding<'_>) -> Option<Uuid> {
        let (row, terminal) = self.panes.bound_rows(binding.session).await?;
        matches_binding(&row, binding).then_some(terminal.id)
    }

    pub(crate) async fn continue_handoff(&self, binding: WakeBinding<'_>) {
        let Some(row) = self.panes.local_session(binding.session).await else {
            return;
        };
        if !matches_binding(&row, binding) {
            return;
        }
        let Some(target) = target(&row) else {
            return;
        };
        let pane = self.panes.continuation_proof(&row).await;
        let proof = pane.as_ref().map(|pane| pane as &dyn SameTerminal);
        if self
            .continuation
            .schedule(&target, proof, chrono::Utc::now())
            .await
            .is_err()
        {
            tracing::warn!(session_id = %row.id, "compact continuation could not be scheduled");
        }
    }

    async fn transcripts(&self) -> Option<HubTranscripts> {
        let host = Arc::clone(&self.transcripts);
        let config = self.config.borrow().clone();
        tokio::task::spawn_blocking(move || host.hub_transcripts(Some(&config)))
            .await
            .ok()?
    }

    async fn resume(&self) -> Result<(), DomainError> {
        let transcripts = self.transcripts().await;
        self.owner
            .resume(
                &self.panes.pool,
                self.panes.machine,
                transcripts.as_ref(),
                |id, attempt| self.staged(id, None, attempt, ClaimSite::Stop),
            )
            .await
    }

    pub(crate) async fn after_tool(&self, binding: WakeBinding<'_>, event: &HookEvent) {
        let Some(attempt) = completed_attempt(binding.session, event) else {
            return;
        };
        self.dispatch(binding, attempt.to_owned(), ClaimSite::AfterTool)
            .await;
    }

    pub(crate) async fn stop(&self, binding: WakeBinding<'_>) {
        let attempt = self
            .panes
            .pool
            .read_snapshot(async |tx| -> anyhow::Result<_> {
                let row = tx
                    .query_opt(
                        "SELECT variables -> 'set_handoff_pending' ->> 'attempt_id'
                 FROM session_variables WHERE session_id = $1
                 AND variables -> 'set_handoff_pending' -> 'clear_session' = 'false'::jsonb",
                        &[&binding.session],
                    )
                    .await?;
                Ok(row.and_then(|row| row.get::<_, Option<String>>(0)))
            })
            .await
            .ok()
            .flatten();
        if let Some(attempt) = attempt {
            self.dispatch(binding, attempt, ClaimSite::Stop).await;
        }
    }

    async fn dispatch(&self, binding: WakeBinding<'_>, attempt: String, site: ClaimSite) {
        if let Some(delivery) = self
            .staged(binding.session, Some(binding), attempt, site)
            .await
        {
            self.owner.schedule(Arc::clone(&self.panes.pool), delivery);
        }
    }

    async fn staged(
        &self,
        id: Uuid,
        admitted: Option<WakeBinding<'_>>,
        attempt_id: String,
        site: ClaimSite,
    ) -> Option<DeliveryInputs> {
        let (session, terminal) = match self.panes.bound_rows(id).await {
            Some((session, terminal)) => (session, Some(terminal)),
            None if admitted.is_none() => (self.panes.local_session(id).await?, None),
            None => return None,
        };
        if admitted.is_some_and(|admitted| !matches_binding(&session, admitted)) {
            return None;
        }
        let staged_target = target(&session)?;
        let command = command_for_source(&session.source)?;
        let pane = match terminal {
            Some(terminal) => {
                RecoveredLocalPane::from_bound_rows(terminal, &session, self.panes.machine).await
            }
            None => None,
        };
        if admitted.is_some() && pane.is_none() {
            return None;
        }
        let binding = boundary_binding(&staged_target, &session, pane.as_ref());
        let codex_readiness = if staged_target.source == SessionSource::Codex {
            let panes = Arc::clone(&self.panes);
            let target = staged_target.clone();
            let observe: CodexReadiness = Box::new(move || {
                let continuation = TerminalContinuation {
                    panes: Arc::clone(&panes),
                    pane: None,
                    attempt: None,
                };
                let target = target.clone();
                Box::pin(async move { continuation.codex_readiness(&target).await })
            });
            Some(observe)
        } else {
            None
        };
        let panes = Arc::clone(&self.panes);
        let action_key = format!("handoff-compact:{attempt_id}");
        let transcripts = self.transcripts().await;
        let transcript = transcripts
            .as_ref()
            .filter(|transcripts| transcripts.hub == session.machine_id)
            .cloned()
            .zip(session.transcript_path.as_ref().map(PathBuf::from));
        let recovery_cursor = if admitted.is_none() {
            open_compact_cursor(staged_target.source, transcript.clone()).await
        } else {
            None
        };
        let compact_cursor = Arc::new(Mutex::new(recovery_cursor));
        let cursor_for_composer = Arc::clone(&compact_cursor);
        let shutdown = self.owner.shutdown.subscribe();
        let composer: BoxFut<'static, Option<NativeCompactComposer>> = Box::pin(async move {
            let route = panes.route()?;
            let pane = Arc::new(pane?);
            let terminal_id = pane.terminal_id();
            let authority = Arc::<str>::from(action_key.as_str());
            let hold = route
                .acquire_action_hold(terminal_id, None, &authority)
                .await
                .ok()?;
            Some(NativeCompactComposer {
                pool: Arc::clone(&panes.pool),
                route,
                hold,
                ledger: Arc::clone(&panes.ledger.0),
                probe: Arc::new(LedgerProbe(Arc::clone(&panes.ledger.0))),
                pane,
                receipts: Arc::clone(&panes.receipts),
                target: staged_target,
                request: VerifiedSubmitRequest {
                    terminal_id,
                    idempotency_key: action_key.clone(),
                    action_key,
                    text: command.to_owned(),
                },
                baseline: OnceLock::new(),
                claim: OnceLock::new(),
                preparation_failure: OnceLock::new(),
                transcript,
                shutdown,
                screen: Arc::clone(&panes.screen),
                compact_cursor: cursor_for_composer,
            })
        });
        let panes = Arc::clone(&self.panes);
        let continuation_target: ResolveContinuation = Box::new(move |id| {
            Box::pin(async move {
                let row = panes.local_session(id).await?;
                let target = target(&row)?;
                let proof = panes
                    .continuation_proof(&row)
                    .await
                    .map(|pane| Arc::new(pane) as Arc<dyn SameTerminal>);
                Some(ContinuationTarget { target, proof })
            })
        });
        let observe_boundary: BoxFut<'static, bool> = Box::pin(async move {
            let cursor = compact_cursor.lock().await.take();
            if let Some((source, cursor)) = cursor {
                observe_compact_transcript(cursor, source).await
            } else {
                false
            }
        });
        Some(StagedDelivery {
            binding,
            attempt_id,
            site,
            composer,
            observe_boundary,
            agy_observer: None,
            codex_readiness,
            continuation_owner: Arc::clone(&self.continuation),
            continuation_target,
            transcripts,
        })
    }

    pub(crate) async fn compact_boundary(&self, binding: WakeBinding<'_>) {
        let Some(session) = self.panes.local_session(binding.session).await else {
            return;
        };
        if matches_binding(&session, binding)
            && let Some(target) = target(&session)
        {
            let pane = self.panes.continuation_proof(&session).await;
            let boundary = boundary_binding(&target, &session, pane.as_ref());
            let _ = self.owner.notify_compact(&self.panes.pool, &boundary).await;
        }
    }

    pub(crate) async fn codex_compact_watch(&self, binding: WakeBinding<'_>) {
        let Some(session) = self.panes.local_session(binding.session).await else {
            return;
        };
        if !matches_binding(&session, binding)
            || session.status.as_deref() != Some("awaiting_handoff")
        {
            return;
        }
        let (Some(target), Some(path), Some(transcripts)) = (
            target(&session),
            session.transcript_path,
            self.transcripts().await,
        ) else {
            return;
        };
        if transcripts.hub != binding.scope.machine_id {
            return;
        }
        let Ok(Ok(cursor)) = tokio::task::spawn_blocking(move || {
            TailCursor::at_eof(&transcripts.folders, "codex", Some(Path::new(&path)))
        })
        .await
        else {
            return;
        };
        self.owner.schedule_codex_watch(
            Arc::clone(&self.panes.pool),
            Arc::clone(&self.continuation),
            target,
            session.updated_at,
            cursor,
        );
    }
}

impl PaneHost {
    fn route(&self) -> Option<Arc<Route>> {
        self.route.read().ok()?.clone()
    }

    async fn continuation_proof(&self, hook_row: &SessionRow) -> Option<RecoveredLocalPane> {
        let context = hook_row.terminal_context.as_ref()?;
        let id = Uuid::parse_str(context.get("gobby_terminal_id")?.as_str()?).ok()?;
        let terminal = self
            .pool
            .read_snapshot(async |tx| repository::get(tx, id).await)
            .await
            .ok()??;
        let (owner, current) = self.bound_rows(terminal.session_id?).await?;
        if current.id != id
            || owner.project_id != hook_row.project_id
            || owner.source != hook_row.source
        {
            return None;
        }
        let pane = RecoveredLocalPane::from_bound_rows(current, &owner, self.machine).await?;
        pane.verifies(context).await.then_some(pane)
    }

    async fn local_session(&self, id: Uuid) -> Option<SessionRow> {
        self.pool
            .read_snapshot(async |tx| gobby_sessions::store::session_row(tx, id).await)
            .await
            .ok()?
            .filter(|row| {
                row.session_type == "terminal"
                    && row.machine_id == self.machine
                    && !matches!(row.status.as_deref(), Some("expired" | "deleted"))
            })
    }

    async fn bound_rows(&self, id: Uuid) -> Option<(SessionRow, Terminal)> {
        self.pool
            .read_snapshot(async |tx| -> anyhow::Result<_> {
                let Some(session) = gobby_sessions::store::session_row(tx, id).await? else {
                    return Ok(None);
                };
                let Some(terminal_id) = session_binding::live_for_session(tx, id).await? else {
                    return Ok(None);
                };
                let Some(terminal) = repository::get(tx, terminal_id).await? else {
                    return Ok(None);
                };
                Ok((session.session_type == "terminal"
                    && session.machine_id == self.machine
                    && terminal.machine_id == self.machine
                    && terminal.project_id == session.project_id
                    && terminal.session_id == Some(id)
                    && terminal.state == repository::State::Live)
                    .then_some((session, terminal)))
            })
            .await
            .ok()?
    }
}

fn target(row: &SessionRow) -> Option<Target> {
    Some(Target {
        session_id: row.id,
        external_id: row.external_id.clone(),
        scope: HookMutationScope {
            machine_id: row.machine_id,
            project_id: row.project_id,
        },
        source: SessionSource::from_wire(&row.source)?,
        compact: true,
    })
}

fn matches_binding(row: &SessionRow, binding: WakeBinding<'_>) -> bool {
    row.id == binding.session
        && row.machine_id == binding.scope.machine_id
        && row.project_id == binding.scope.project_id
        && row.source == binding.source
        && row.external_id == binding.external_id
}

fn boundary_binding(
    target: &Target,
    row: &SessionRow,
    pane: Option<&RecoveredLocalPane>,
) -> BoundaryBinding {
    let process = pane.and_then(|pane| {
        let context = row.terminal_context.as_ref()?;
        Some(TerminalProcess {
            terminal_id: pane.terminal_id(),
            pid: u32::try_from(context.get("parent_pid")?.as_u64()?).ok()?,
            started_at: context.get("parent_create_time")?.as_f64()?,
        })
    });
    BoundaryBinding {
        session_id: target.session_id,
        machine_id: target.scope.machine_id,
        project_id: Some(target.scope.project_id),
        source: target.source.as_str().into(),
        external_id: target.external_id.clone(),
        process,
    }
}

fn completed_attempt(session: Uuid, event: &HookEvent) -> Option<&str> {
    let data = &event.data;
    if event.event_type != HookEventType::AfterTool
        || data.get("mcp_server")?.as_str()? != "gobby-sessions"
        || data.get("mcp_tool")?.as_str()? != "set_handoff"
        || hook_event_tool_outcome(
            &Value::Object(data.clone()),
            &Value::Object(event.metadata.clone()),
        )
        .succeeded()
            != Some(true)
    {
        return None;
    }
    let envelope = data.get("tool_output")?;
    let result = match envelope.get("result").filter(|value| value.is_object()) {
        Some(result) if envelope.get("success")?.as_bool()? => result,
        Some(_) => return None,
        None => envelope,
    };
    if result.get("handoff_staged")?.as_bool() != Some(true)
        || result.get("delivery_pending")?.as_bool() != Some(true)
        || result.get("clear_session")?.as_bool() != Some(false)
        || result.get("session_id")?.as_str()? != session.to_string()
    {
        return None;
    }
    result
        .get("attempt_id")?
        .as_str()
        .filter(|id| !id.is_empty())
}

struct CompactBoundary(Weak<Owner>, Arc<PaneHost>);

impl BoundaryWaiter for CompactBoundary {
    fn notify<'a>(
        &'a self,
        target: &'a Target,
        _: Option<&'a dyn SameTerminal>,
    ) -> BoxFut<'a, Effect<()>> {
        Box::pin(async move {
            if let Some(owner) = self.0.upgrade()
                && let Some(row) = self.1.local_session(target.session_id).await
                && target.scope.machine_id == row.machine_id
                && target.scope.project_id == row.project_id
                && target.source.as_str() == row.source
                && target.external_id == row.external_id
            {
                let pane = match self.1.bound_rows(target.session_id).await {
                    Some((_, terminal)) => {
                        RecoveredLocalPane::from_bound_rows(terminal, &row, self.1.machine).await
                    }
                    None => None,
                };
                owner
                    .notify_compact(&self.1.pool, &boundary_binding(target, &row, pane.as_ref()))
                    .await
                    .map_err(ContinuationError::Mailbox)?;
            }
            Ok(())
        })
    }
}

struct TerminalContinuation {
    panes: Arc<PaneHost>,
    pane: Option<RecoveredLocalPane>,
    attempt: Option<String>,
}

impl Delivery for TerminalContinuation {
    fn bind_job<'a>(
        &'a self,
        target: &'a Target,
        attempt: Option<&'a str>,
    ) -> BoxFut<'a, Option<Arc<dyn Delivery>>> {
        Box::pin(async move {
            let pane = self.bound_pane(target).await;
            Some(Arc::new(Self {
                panes: Arc::clone(&self.panes),
                pane,
                attempt: attempt.map(str::to_owned),
            }) as Arc<dyn Delivery>)
        })
    }

    fn acknowledge_command<'a>(
        &'a self,
        _: &'a Target,
        _: &'static str,
    ) -> BoxFut<'a, Effect<bool>> {
        // Native admission and ledger acknowledgement both happen after the delay.
        Box::pin(async { Ok(true) })
    }

    fn submit<'a>(
        &'a self,
        target: &'a Target,
        prompt: &'a str,
    ) -> BoxFut<'a, Effect<TypedDelivery>> {
        Box::pin(async move {
            let (Some(route), Some(pane)) = (self.panes.route(), self.pane.as_ref()) else {
                return Ok(TypedDelivery::NotSent);
            };
            let authority: Arc<str> = format!("handoff-continue:{}", target.session_id).into();
            let Ok(hold) = route
                .acquire_action_hold(pane.terminal_id(), None, &authority)
                .await
            else {
                return Ok(TypedDelivery::NotSent);
            };
            let probe = LedgerProbe(Arc::clone(&self.panes.ledger.0));
            let delivery = ContinuationDelivery::new(self.host(&route, pane, &probe, Some(&hold)));
            if !delivery
                .acknowledge_command(target, compact_text(&target.source))
                .await?
            {
                return Ok(TypedDelivery::NotSent);
            }
            delivery.submit_once(target, prompt).await
        })
    }
}

impl TerminalContinuation {
    async fn codex_readiness(&self, target: &Target) -> Readiness {
        let (Some(route), Some(pane)) = (self.panes.route(), self.bound_pane(target).await) else {
            // The boundary is already durable. Without a pane, the job delivers a pull prompt.
            return Readiness::Ready;
        };
        let probe = LedgerProbe(Arc::clone(&self.panes.ledger.0));
        let host = self.host(&route, &pane, &probe, None);
        let ready =
            host.turn(target).await.is_ok_and(|turn| {
                turn.is_some_and(|turn| turn.writable() && turn.status != "active")
            }) && self
                .panes
                .ledger
                .0
                .lock()
                .await
                .tracked_read_for_delivery(&pane.terminal_id().to_string())
                .is_some();
        if ready {
            Readiness::Ready
        } else {
            Readiness::Waiting
        }
    }

    async fn bound_pane(&self, target: &Target) -> Option<RecoveredLocalPane> {
        let (row, terminal) = self.panes.bound_rows(target.session_id).await?;
        if row.project_id != target.scope.project_id
            || row.machine_id != target.scope.machine_id
            || row.external_id != target.external_id
            || row.source != target.source.as_str()
        {
            return None;
        }
        RecoveredLocalPane::from_bound_rows(terminal, &row, self.panes.machine).await
    }

    fn host<'a>(
        &'a self,
        route: &'a Route,
        pane: &'a RecoveredLocalPane,
        probe: &'a LedgerProbe,
        hold: Option<&'a ActionHold>,
    ) -> NativeContinuationHost<'a> {
        NativeContinuationHost {
            compact_claim: None,
            handoff_attempt: self.attempt.as_deref(),
            pool: &self.panes.pool,
            writer: route.coordinator(),
            action_hold: hold,
            ledger: &self.panes.ledger.0,
            probe,
            pane,
            receipts: self.panes.receipts.as_ref(),
        }
    }
}

struct QueuedOnly;

impl WakeDispatcher for QueuedOnly {
    fn dispatch<'a>(
        &'a self,
        _: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async {
            Err(DomainError::new(
                DomainErrorClass::Internal,
                "compact continuation uses queued delivery",
            ))
        })
    }
}

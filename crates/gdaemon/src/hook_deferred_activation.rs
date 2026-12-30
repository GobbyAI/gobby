//! Deferred session materialization for admitted deliveries
//! (`activate_deferred_session`, hooks/session_materialize.py). Dormant: nothing binds it into
//! a production composition until the joint switch.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::{SessionVariableError, merge_variables_in, mutate_in};
use gobby_ingress::adapters::help_routing::HelpRouting;
use gobby_ingress::handlers::agent::grok_pending::state::{
    BRIEFING_VARIABLE, DELIVERY_VARIABLE, GROK_PENDING_KEYS, TURN_CONTEXT_VARIABLE,
};
use gobby_ingress::handlers::responses::{SessionStartResponseInput, compose_session_response};
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::seams::{HandlerError, PendingContextError};
use gobby_ingress::sessions::activation::DeferredMaterialization;
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_sessions::model::{McpSessionBrief, SessionRow, TaskRefs};
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::transcripts::paths::{TranscriptFolders, find_deferred_hook_transcript};
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverInput, PassProject, RuleDriver, SessionBinding,
};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{ContextPart, HookDecision, HookEvent, HookEventType, HookResponse};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::front_door::hook_runtime::policy::RegisteredTools;

pub mod agent_instructions;
mod body;
pub use body::{CallerTerminal, HubMaterializedActivation};
pub use gobby_ingress::pipeline::ordering::STARTUP_STAGED_EFFECTS;

/// The session variable that holds a help-deferred startup (session_materialize.py:19).
const DEFERRED: &str = "_help_deferred_activation";
/// The event metadata key naming the delivery's bound session row.
const PLATFORM_SESSION: &str = "_platform_session_id";
/// The event metadata key naming the machine the binding admitted the row on.
const PLATFORM_SESSION_MACHINE: &str = "_platform_session_machine";
/// The event metadata flag the binding sets for a verified native child of the row.
const NATIVE_CHILD: &str = "_native_subagent_binding";
/// The startup context mode the session-start flow left on the event (materialize.py:42).
const CONTEXT_MODE: &str = "_session_start_context_mode";
/// The session-start activation body of a materialized session
/// (`activate_materialized_session`, event_handlers/_session_start/materialize.py:178).
pub trait MaterializedActivation: Send + Sync {
    /// Activate `session` for `event` and return the startup context it contributes, within
    /// the delivery's `deadline`.
    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        session: &'a SessionRow,
        transcript_path: Option<&'a str>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Vec<ContextPart>, HandlerError>>;
}

/// The transcript path of a deferred session (`_derive_transcript_path`), recorded on its row
/// when it changed.
pub trait TranscriptRederive: Send + Sync {
    fn rederive<'a>(
        &'a self,
        event: &'a HookEvent,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>>;
}

/// Transcript re-derivation for a materialized hub session.
pub struct HubTranscriptRederive {
    pool: Arc<Pool>,
    status: StatusSink,
    hub_machine: Uuid,
    folders: Arc<TranscriptFolders>,
}

impl HubTranscriptRederive {
    pub fn new(
        pool: Arc<Pool>,
        status: StatusSink,
        hub_machine: Uuid,
        folders: TranscriptFolders,
    ) -> Self {
        Self {
            pool,
            status,
            hub_machine,
            folders: Arc::new(folders),
        }
    }
}

impl TranscriptRederive for HubTranscriptRederive {
    fn rederive<'a>(
        &'a self,
        event: &'a HookEvent,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(async move {
            if self.hub_machine.is_nil() || session.machine_id != self.hub_machine {
                return Ok(None);
            }
            let folders = Arc::clone(&self.folders);
            let source = session.source.clone();
            let external_id = session.external_id.clone();
            let cwd = hook_cwd(event);
            let reported = event
                .data
                .get("transcript_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_owned);
            let stored = session.transcript_path.clone();
            let path = tokio::task::spawn_blocking(move || {
                find_deferred_hook_transcript(
                    &folders,
                    &source,
                    &external_id,
                    cwd.as_deref().map(Path::new),
                    reported.as_deref().map(Path::new),
                    stored.as_deref().map(Path::new),
                )
                .and_then(|path| path.into_os_string().into_string().ok())
            })
            .await
            .map_err(|error| handler(format!("deferred transcript discovery failed: {error}")))?;
            let Some(path) = path else {
                return Ok(None);
            };
            if session.transcript_path.as_deref() == Some(path.as_str()) {
                return Ok(Some(path));
            }

            let rows = HookRows::new(&self.pool, &self.status, None, self.hub_machine);
            let scope = HookMutationScope {
                machine_id: self.hub_machine,
                project_id: session.project_id,
            };
            let updated = rows
                .update_transcript_path_in_scope(scope, session, &path)
                .await
                .map_err(|error| handler(format!("deferred transcript update failed: {error:?}")))?
                .ok_or_else(|| HandlerError::Ingress {
                    reason: "the deferred session changed scope during transcript discovery"
                        .to_owned(),
                })?;
            Ok((updated.transcript_path.as_deref() == Some(path.as_str())).then_some(path))
        })
    }
}

/// The agent instructions a non-prompt activation adds to the startup response
/// (`_inject_agent_instructions_if_needed`). A `Handler` error is logged and skipped.
pub trait AgentInstructions: Send + Sync {
    fn inject<'a>(
        &'a self,
        event: &'a HookEvent,
        session: &'a SessionRow,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// The stashed startup claim a full-context activation commits
/// (`commit_stashed_startup_claim`).
pub trait StartupClaimCommit: Send + Sync {
    fn commit<'a>(
        &'a self,
        session: &'a SessionRow,
        metadata: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// A step with no owner bound: it refuses as unavailable.
pub struct UnboundStep;

fn unbound<T>(step: &str) -> Result<T, HandlerError> {
    Err(HandlerError::SeamUnavailable {
        message: step.to_owned(),
    })
}

impl MaterializedActivation for UnboundStep {
    fn activate<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _session: &'a SessionRow,
        _transcript_path: Option<&'a str>,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Vec<ContextPart>, HandlerError>> {
        Box::pin(async { unbound("materialized session activation") })
    }
}

impl TranscriptRederive for UnboundStep {
    fn rederive<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(async { unbound("deferred transcript re-derive") })
    }
}

impl AgentInstructions for UnboundStep {
    fn inject<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session: &'a SessionRow,
        _response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { unbound("agent instructions") })
    }
}

impl StartupClaimCommit for UnboundStep {
    fn commit<'a>(
        &'a self,
        _session: &'a SessionRow,
        _metadata: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { unbound("startup claim commit") })
    }
}

/// The hub's deferred materialization: a deferred session's startup runs on its first
/// activity hook, on the session row the admitted delivery bound.
pub struct HubDeferredMaterialization {
    pub pool: Arc<Pool>,
    pub status: StatusSink,
    pub hub_machine: Uuid,
    pub rules: Arc<dyn RuleDriver>,
    /// The gateway's registrations, which classify tools for the startup pass.
    pub tools: Arc<dyn RegisteredTools>,
    pub webhooks: Arc<dyn Webhooks>,
    pub help: Arc<dyn HelpRouting + Send + Sync>,
    pub body: Arc<dyn MaterializedActivation>,
    pub transcript: Arc<dyn TranscriptRederive>,
    pub agent_instructions: Arc<dyn AgentInstructions>,
    pub startup_claim: Arc<dyn StartupClaimCommit>,
}

impl DeferredMaterialization for HubDeferredMaterialization {
    fn has_deferred_help_activation<'a>(&'a self, event: &'a HookEvent) -> BoxFut<'a, bool> {
        Box::pin(async move {
            if event.event_type != HookEventType::BeforeAgent || self.is_help(event) {
                return false;
            }
            let session_id = match self.bound_session(event).await {
                Ok(Some(session)) => session.id,
                Ok(None) => return false,
                Err(_) => {
                    tracing::warn!("Deferred help activation read failed");
                    return false;
                }
            };
            let read = self
                .pool
                .transaction(None, async |tx| {
                    mutate_in(tx, session_id, &[DEFERRED], false, |variables| {
                        (variables.get(DEFERRED) == Some(&Value::Bool(true)), false)
                    })
                    .await
                })
                .await;
            read.unwrap_or_else(|_: SessionVariableError| {
                tracing::warn!("Deferred help activation read failed");
                false
            })
        })
    }

    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        binding: Option<&'a SessionBinding>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>> {
        Box::pin(self.activate_on(
            &*self.rules,
            &*self.webhooks,
            None,
            event,
            binding,
            deadline,
        ))
    }

    fn report_activation_error(&self, _error: &HandlerError) {
        tracing::error!("Deferred session activation failed");
    }

    fn report_flush_error(&self, _error: &PendingContextError) {
        tracing::error!("Grok materialization flush failed");
    }
}

impl HubDeferredMaterialization {
    /// Run the deferred startup on `rules` and `webhooks`: the startup pass, its blocking
    /// webhooks and its startup dispatch (session_materialize.py:132, :147). `delivery` receives
    /// the session the startup pass runs for.
    async fn activate_on(
        &self,
        rules: &dyn RuleDriver,
        webhooks: &dyn Webhooks,
        delivery: Option<&DeliveryDeferral<'_>>,
        event: &mut HookEvent,
        binding: Option<&SessionBinding>,
        deadline: Instant,
    ) -> Result<Option<HookResponse>, HandlerError> {
        let Some(session) = self.bound_session(event).await? else {
            return Ok(None);
        };
        if event.event_type == HookEventType::BeforeAgent && self.is_help(event) {
            // Help produces, claims and acknowledges no startup; activation waits.
            self.mark_deferred(session.id, true).await?;
            if let Some(delivery) = delivery {
                delivery.rows.finish_start();
            }
            return Ok(None);
        }
        let transcript_path = self.transcript.rederive(event, &session).await?;
        let mut context = self
            .body
            .activate(event, &session, transcript_path.as_deref(), deadline)
            .await?;
        let full_context = matches!(
            event.metadata.remove(CONTEXT_MODE),
            Some(Value::String(mode)) if mode == "full"
        );
        let mut start = synthetic_session_start(event, &session);

        let origin = if session.machine_id == self.hub_machine {
            EpochScope::Local
        } else {
            EpochScope::Remote(session.machine_id)
        };
        let tool_classes = self.tools.tool_classes();
        if let Some(delivery) = delivery {
            let _ = delivery.started.set(session.id);
        }
        let pass = rules
            .evaluate(DriverInput {
                event: &mut start,
                supports_model_context: false,
                session_id: Some(session.id),
                // The delivery's own proof, never one rebuilt from the row read above.
                session_binding: binding.cloned(),
                project: PassProject::Project(session.project_id),
                checkout_origin: origin,
                tool_classes: &tool_classes,
                deadline,
                admission: &mut NoAdmission,
                ownership: None,
                // The door's driver lends the hub's session and task reads to this pass.
                session_queries: None,
                task_queries: None,
            })
            .await
            .map_err(|error| handler(format!("{error:?}")))?;
        let mut staged = pass.staged_effects;
        if matches!(
            pass.response.decision,
            HookDecision::Block | HookDecision::Deny
        ) {
            carry_startup_effects(event, &staged)?;
            return Ok(Some(pass.response));
        }
        match webhooks.blocking(&start, deadline).await {
            Ok(None) => {}
            outcome => {
                carry_startup_effects(event, &staged)?;
                return outcome.map_err(|error| handler(error.to_string()));
            }
        }
        context.extend(pass.response.context_contributors());

        if let Err(error) = self.clear_queued_context(session.id).await {
            tracing::debug!(%error, "Skipping queued Grok context clear");
        }
        let id = session.id.to_string();
        let reference = McpSessionBrief::from_row(&session, TaskRefs::default()).session_ref;
        let parent = session.parent_session_id.map(|parent| parent.to_string());
        let machine = session.machine_id.to_string();
        let project = session.project_id.to_string();
        let mut startup = compose_session_response(SessionStartResponseInput {
            session_id: Some(&id),
            session_ref: Some(&reference),
            external_id: &event.session_id,
            parent_session_id: parent.as_deref(),
            machine_id: &machine,
            project_id: Some(&project),
            task_id: event.task_id.as_deref(),
            additional_context: &context,
            is_pre_created: false,
            terminal_context: terminal_context(event),
        });
        if event.event_type != HookEventType::BeforeAgent {
            let instructions = match self
                .agent_instructions
                .inject(event, &session, &mut startup)
                .await
            {
                Ok(()) => agent_instructions::take_staged_effects(&mut startup),
                Err(HandlerError::Handler { .. }) => {
                    tracing::warn!("Agent instructions refused during activation");
                    Ok(None)
                }
                Err(error) => Err(error),
            };
            match instructions {
                Ok(Some(instructions)) => staged = staged.merge(&instructions),
                Ok(None) => {}
                Err(error) => {
                    carry_startup_effects(event, &staged)?;
                    return Err(error);
                }
            }
        }
        carry_startup_effects(event, &staged)?;
        if webhooks.dispatch(&start, &startup).await.is_err() {
            tracing::warn!("Startup webhook dispatch failed");
        }
        event.metadata.insert(
            "_startup_context".to_owned(),
            json!(startup.context_contributors()),
        );
        event.metadata.insert(
            "_startup_system_message".to_owned(),
            json!(startup.system_message),
        );
        if full_context {
            self.startup_claim.commit(&session, &event.metadata).await?;
        }
        self.mark_deferred(session.id, false).await?;
        Ok(None)
    }
}

/// The hub deferral as one delivery runs it: its startup pass runs on the delivery's rule
/// driver and its blocking webhooks on the delivery's webhooks, so both spend the delivery's
/// one blocking budget (session_materialize.py:132, :147).
pub struct DeliveryDeferral<'a> {
    hub: &'a HubDeferredMaterialization,
    rules: &'a dyn RuleDriver,
    webhooks: &'a dyn Webhooks,
    admission: &'a dyn StartupAdmission,
    /// The delivery's own row store, which keeps what the delivery knows of the start.
    rows: &'a HookRows<'a>,
    started: OnceLock<Uuid>,
}

/// Which sessions the door admits for one delivery. A deferred start runs only for one of them
/// (stricter than session_materialize.py, which starts any materialized session).
pub trait StartupAdmission: Send + Sync {
    fn admits(&self, session: Uuid) -> BoxFut<'_, Result<bool, HandlerError>>;
}

impl DeliveryDeferral<'_> {
    /// The session this delivery's startup pass ran for, once it has run.
    pub fn started(&self) -> Option<Uuid> {
        self.started.get().copied()
    }

    /// Takes the session's unfinished start when this delivery may run it. A help prompt runs no
    /// start, so it leaves the mark to the next hook.
    async fn take_start(&self, event: &HookEvent) -> Result<bool, HandlerError> {
        let Some(session) = platform_session(event) else {
            return Ok(false);
        };
        let stored = |error| handler(format!("{error:?}"));
        if !self.rows.start_due(session).await.map_err(stored)?
            || (event.event_type == HookEventType::BeforeAgent && self.hub.is_help(event))
            || !self.admission.admits(session).await?
            || self.hub.bound_session(event).await?.is_none()
        {
            return Ok(false);
        }
        self.rows.take_start(session).await.map_err(stored)
    }
}

impl DeferredMaterialization for DeliveryDeferral<'_> {
    fn has_deferred_help_activation<'a>(&'a self, event: &'a HookEvent) -> BoxFut<'a, bool> {
        self.hub.has_deferred_help_activation(event)
    }

    fn take_unfinished_start<'a>(&'a self, event: &'a HookEvent) -> BoxFut<'a, bool> {
        Box::pin(async move {
            self.take_start(event).await.unwrap_or_else(|error| {
                tracing::warn!(?error, "Unfinished session start could not be taken");
                false
            })
        })
    }

    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        binding: Option<&'a SessionBinding>,
        deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>> {
        Box::pin(async move {
            // A session the door refuses for this delivery starts nothing and writes nothing.
            if let Some(session) = platform_session(event)
                && !self.admission.admits(session).await?
            {
                return Ok(None);
            }
            let response = self
                .hub
                .activate_on(
                    self.rules,
                    self.webhooks,
                    Some(self),
                    event,
                    binding,
                    deadline,
                )
                .await?;
            // A start its rules or webhooks block has finished too.
            if self.started().is_some() {
                self.rows.finish_start();
            }
            Ok(response)
        })
    }

    fn report_activation_error(&self, error: &HandlerError) {
        self.hub.report_activation_error(error);
    }

    fn report_flush_error(&self, error: &PendingContextError) {
        self.hub.report_flush_error(error);
    }
}

impl HubDeferredMaterialization {
    /// This deferral for one delivery, over that delivery's rule driver, webhooks, admitted
    /// sessions and row store.
    pub fn for_delivery<'a>(
        &'a self,
        rules: &'a dyn RuleDriver,
        webhooks: &'a dyn Webhooks,
        admission: &'a dyn StartupAdmission,
        rows: &'a HookRows<'a>,
    ) -> DeliveryDeferral<'a> {
        DeliveryDeferral {
            hub: self,
            rules,
            webhooks,
            admission,
            rows,
            started: OnceLock::new(),
        }
    }

    /// The delivery's bound session row, reread before any activation write. It answers the
    /// row only when the row sits in the delivery's admitted project on the machine the
    /// binding admitted, and the delivering CLI session is the row's own (source and a
    /// nonempty external id) or a native child the binding verified for this delivery.
    /// Anything else activates nothing.
    async fn bound_session(&self, event: &HookEvent) -> Result<Option<SessionRow>, HandlerError> {
        let Some(session_id) = platform_session(event) else {
            return Ok(None);
        };
        let rows = HookRows::new(&self.pool, &self.status, None, self.hub_machine);
        let session = rows
            .get(session_id)
            .await
            .map_err(|error| handler(format!("{error:?}")))?
            .ok_or_else(|| HandlerError::Ingress {
                reason: "the deferred session's row is not on the hub".to_owned(),
            })?;
        let uuid_at = |value: Option<&str>| value.and_then(|id| Uuid::parse_str(id).ok());
        let project = uuid_at(event.project_id.as_deref()) == Some(session.project_id);
        let machine = uuid_at(
            event
                .metadata
                .get(PLATFORM_SESSION_MACHINE)
                .and_then(Value::as_str),
        ) == Some(session.machine_id);
        let own = !event.session_id.is_empty()
            && session.source == event.source.as_str()
            && session.external_id == event.session_id;
        let child = event.metadata.get(NATIVE_CHILD) == Some(&Value::Bool(true));
        if project && machine && (own || child) {
            return Ok(Some(session));
        }
        tracing::warn!(
            session_id = %session.id,
            project,
            machine,
            own,
            child,
            "Deferred activation refused a delivery not bound to its session row"
        );
        Ok(None)
    }

    /// Whether `event` is a help prompt (`gobby_help_prefix(event.data.get("prompt"))`).
    fn is_help(&self, event: &HookEvent) -> bool {
        event
            .data
            .get("prompt")
            .and_then(Value::as_str)
            .and_then(|prompt| self.help.help_prefix(prompt))
            .is_some()
    }

    /// Record whether session `session_id`'s startup waits for a work prompt.
    async fn mark_deferred(&self, session_id: Uuid, deferred: bool) -> Result<(), HandlerError> {
        let updates = Map::from_iter([(DEFERRED.to_owned(), Value::Bool(deferred))]);
        self.pool
            .transaction(None, async |tx| {
                merge_variables_in(tx, session_id, &updates).await
            })
            .await
            .map_err(|error: SessionVariableError| handler(error.to_string()))
    }

    /// Drop the session's undelivered Grok briefing, turn context and in-flight delivery
    /// (`clear_queued_context`, grok_pending_context.py:316-345). A queue holding no valid
    /// component is left as stored.
    async fn clear_queued_context(&self, session_id: Uuid) -> Result<(), SessionVariableError> {
        self.pool
            .transaction(None, async |tx| {
                mutate_in(tx, session_id, GROK_PENDING_KEYS, false, |variables| {
                    let mut changed = false;
                    for key in [BRIEFING_VARIABLE, TURN_CONTEXT_VARIABLE] {
                        if has_components(variables.get(key)) {
                            variables.insert(key.to_owned(), Value::Array(Vec::new()));
                            changed = true;
                        }
                    }
                    if is_delivery(variables.get(DELIVERY_VARIABLE)) {
                        variables.insert(DELIVERY_VARIABLE.to_owned(), Value::Null);
                        changed = true;
                    }
                    ((), changed)
                })
                .await
            })
            .await
    }
}

/// The admission of the synthetic start pass, which the delivery's own pass holds.
struct NoAdmission;

impl AdmissionRelease for NoAdmission {
    fn release(&mut self) {}
}

fn handler(message: String) -> HandlerError {
    HandlerError::Handler { message }
}

fn carry_startup_effects(
    event: &mut HookEvent,
    staged: &StagedEffects,
) -> Result<(), HandlerError> {
    if *staged != StagedEffects::default() {
        let staged = serde_json::to_value(staged).map_err(|error| handler(error.to_string()))?;
        event
            .metadata
            .insert(STARTUP_STAGED_EFFECTS.to_owned(), staged);
    }
    Ok(())
}

/// The delivery's bound session row id, when it names one.
fn platform_session(event: &HookEvent) -> Option<Uuid> {
    event
        .metadata
        .get(PLATFORM_SESSION)
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
}

/// The delivery's terminal context, when it sent an object.
fn terminal_context(event: &HookEvent) -> Option<&Map<String, Value>> {
    event
        .data
        .get("terminal_context")
        .and_then(Value::as_object)
}

/// The first non-empty cwd from the hook data or the event (`hook_cwd`).
fn hook_cwd(event: &HookEvent) -> Option<String> {
    [
        event.data.get("cwd").and_then(Value::as_str),
        event.cwd.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|cwd| !cwd.is_empty())
    .map(str::to_owned)
}

/// A SessionStart-shaped copy of the delivery for `session`
/// (`build_synthetic_session_start`). Its machine and project are the verified row's.
fn synthetic_session_start(event: &HookEvent, session: &SessionRow) -> HookEvent {
    let cwd = hook_cwd(event);
    let mut data = Map::from_iter([("source".to_owned(), json!("startup"))]);
    if let Some(cwd) = &cwd {
        data.insert("cwd".to_owned(), json!(cwd));
    }
    if let Some(path) = event
        .data
        .get("transcript_path")
        .filter(|path| !path.is_null())
    {
        data.insert("transcript_path".to_owned(), path.clone());
    }
    if let Some(terminal) = terminal_context(event) {
        data.insert(
            "terminal_context".to_owned(),
            Value::Object(terminal.clone()),
        );
    }
    HookEvent {
        event_type: HookEventType::SessionStart,
        session_id: event.session_id.clone(),
        source: event.source,
        timestamp: event.timestamp,
        data,
        machine_id: Some(session.machine_id.to_string()),
        cwd,
        user_id: event.user_id.clone(),
        project_id: Some(session.project_id.to_string()),
        task_id: event.task_id.clone(),
        workflow_id: event.workflow_id.clone(),
        metadata: Map::from_iter([
            (PLATFORM_SESSION.to_owned(), json!(session.id.to_string())),
            ("_synthetic_session_start".to_owned(), json!(true)),
        ]),
        lifecycle: Default::default(),
    }
}

/// Whether a stored queue holds a valid pending component (`_components`).
fn has_components(queue: Option<&Value>) -> bool {
    queue
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(is_component))
}

fn is_component(item: &Value) -> bool {
    let Some(item) = item.as_object() else {
        return false;
    };
    let text = |key: &str| item.get(key).is_some_and(Value::is_string);
    let message_ids = match item.get("message_ids") {
        None => true,
        Some(Value::Array(ids)) => ids.iter().all(Value::is_string),
        Some(_) => false,
    };
    text("id") && text("text") && message_ids
}

/// Whether a stored in-flight delivery is valid (`_delivery`).
fn is_delivery(delivery: Option<&Value>) -> bool {
    delivery.and_then(Value::as_object).is_some_and(|delivery| {
        delivery
            .get("envelope_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
            && has_components(delivery.get("components"))
    })
}

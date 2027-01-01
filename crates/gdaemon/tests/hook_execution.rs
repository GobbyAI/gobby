//! The adapter execution binding: an admitted Claude or Codex delivery runs through its
//! adapter, its project and session bind the admitted machine, and the rule pass decides.
//! Every case runs on a migrated run database on the isolated test hub.

#[cfg(unix)]
use std::fs::Permissions;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use gobby_agents::attention::AttentionStore;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::admission::{AgentClaims, ProcessStart, VerifiedSocketPeer};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::codex_window_code::WindowLinker;
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::hook_execution::lanes::{
    Interactions, LaneHandles, LaneOverrides, Lanes,
};
use gobby_daemon::front_door::hook_execution::{
    AgyBrainRoot, ClaudeProjectsRoot, CodexObservationsPort, CwdMarkerCheckouts, DroidSessionsRoot,
    GrokSessionsRoot, HookExecution, ReceiptStore, RulePass, UnboundCheckoutBackend, project_error,
    receipt_store, session_codex_observations,
};
use gobby_daemon::front_door::hook_runtime::policy::{SessionActivation, UnboundActivation};
use gobby_daemon::hook_activation_reconcile::hub::{HubActivationInputs, hub_session_activation};
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery,
};
use gobby_ingress::adapters::Adapter;
use gobby_ingress::adapters::capabilities::provider_capabilities;
use gobby_ingress::adapters::claude::ClaudeAdapter;
use gobby_ingress::adapters::codex::{CodexObservations, CommandExecutionResult, PendingShell};
use gobby_ingress::adapters::context_delivery::ADDITIONAL_CONTEXT_LIMIT;
use gobby_ingress::adapters::degradation::{ContextEffect, ContextPiece, carried_context_variable};
use gobby_ingress::adapters::droid::DroidAdapter;
use gobby_ingress::adapters::grok::GrokAdapter;
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::cwd_marker_checkout::{
    CheckoutRegistrationError, CwdMarkerCheckout, CwdMarkerCheckoutPort,
};
use gobby_ingress::envelope::Envelope;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::receipt::{
    AgyTurnBudget, PreparedReceipt, ReceiptPreparation, ReceiptRequest,
};
use gobby_ingress::project::ProjectError;
use gobby_ingress::receipt_store::HubReceiptPreparation;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::StatusWorker;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_terminals::WorkspaceRead;
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, PassProject,
    RuleDriver,
};
use gobby_workflows::engine::pass::Outcome;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEventType, HookLifecycle, HookResponse};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::fixture_database::migrated_database;
use crate::hooks_ingress::{
    Home, PEER, delivery, hook_post, live_post, observe, scripted_door, session_post,
};

#[path = "hook_execution/seam.rs"]
mod seam;
pub(crate) use seam::lane_handles;

#[path = "hook_execution/chain.rs"]
mod chain;

#[path = "hook_execution/seat_order.rs"]
mod seat_order;

#[path = "hook_execution/help_context.rs"]
mod help_context;

#[path = "hook_execution/approval_hold.rs"]
mod approval_hold;

#[path = "hook_execution/discovery.rs"]
mod discovery;

#[path = "hook_execution/turn_begin_replay.rs"]
mod turn_begin_replay;

#[path = "hook_execution/live_seat.rs"]
mod live_seat;

#[path = "hook_execution/native_repair.rs"]
mod native_repair;

#[path = "hook_execution/proven_pane.rs"]
mod proven_pane;

#[path = "hook_execution/run_session_row.rs"]
mod run_session_row;

#[path = "hook_execution/unreadable_input.rs"]
mod unreadable_input;

/// Each lane's own rows.
#[path = "hook_execution/lanes"]
mod lanes {
    mod agent;
    mod compaction;
    mod continuation;
    mod hold_open;
    mod observation;
    mod preparation;
    mod prompt;
    mod session_end;
    pub(super) mod session_start;
    mod session_start_response;
    mod stop;
    mod tool;
    mod tool_attribution;
    mod tool_replay;
    mod turns;
    pub(super) mod webhooks;
    mod worker_handoff;
    mod worktree;
    mod worktree_replay;
    mod write_limit;
}

pub(crate) const HUB: &str = "7a1e2b3c-4d5e-4f60-8172-839405162738";
pub(crate) const NODE: &str = "c3d4e5f6-0718-4293-a4b5-c6d7e8f90a1b";
pub(crate) const OWNER: &str = "0b5c6d7e-8f90-4a1b-8c2d-3e4f5a6b7c8d";
pub(crate) const PROJECT: &str = "5d0c0e4e-1f2a-4b3c-8d4e-5f6a7b8c9d0e";
pub(crate) const NODE_PROJECT: &str = "6e1d1f5f-2a3b-4c4d-9e5f-6a7b8c9d0e1f";
pub(crate) const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const DROID_SESSION: &str = "44444444-5555-4666-8777-888888888888";
pub(crate) const EXTERNAL: &str = "claude-external-1";

/// The identity block a session's first context-building hook carries
/// (event_enrichment.py:108-118, adapters/base.py:56-80), for a hub session in PROJECT.
pub(crate) fn identity(session: &str, external: &str) -> String {
    format!(
        "Gobby Session ID: {session}\nCLI-Specific Session ID (external_id): {external}\n\
         machine_id: {HUB}\nproject_id: {PROJECT}"
    )
}

const DENY_REASON: &str = "blocked by a synthetic rule";
const ENVELOPE: &str = "n-1767225600000-door";
const LIVE: &str = "33333333-4444-4555-8666-777777777777";

/// One migrated run database, a hub home, and a project checkout on the hub's disk.
pub(crate) struct Hub {
    _home: tempfile::TempDir,
    pub(crate) home: PathBuf,
    _project: tempfile::TempDir,
    pub(crate) project_dir: String,
    pub(crate) database: RunDatabase,
    pub(crate) pool: Arc<Pool>,
    /// The transcript service whose permits bound every blocking read.
    pub(crate) transcripts: TranscriptHost,
}

impl Hub {
    pub(crate) fn new(hub_machine: Option<&str>) -> Result<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
        ensure!(
            guard.mode == GuardMode::TestHub,
            "use the isolated test hub"
        );
        let database = migrated_database(&guard)?;
        let mut admin = connect_readwrite_without_grant(database.url())?;
        admin.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) VALUES
                ('{OWNER}', 'hook-execution@gobby.local', 'Hook Execution', 'unused');
             INSERT INTO machines (id, owner_user_id) VALUES ('{HUB}', '{OWNER}'),
                ('{NODE}', '{OWNER}');
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'hook-execution-hub'),
                ('{NODE_PROJECT}', 'hook-execution-node');
             INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES
                ('{NODE}', '{NODE_PROJECT}', '/srv/node-app');"
        ))?;
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-hook-execution-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let home = tempfile::tempdir()?;
        if let Some(machine) = hub_machine {
            std::fs::write(home.path().join("machine_id"), machine)?;
        }
        let project = tempfile::tempdir()?;
        std::fs::create_dir_all(project.path().join(".gobby"))?;
        std::fs::write(
            project.path().join(".gobby/project.json"),
            json!({"id": PROJECT, "name": "hook-execution-hub"}).to_string(),
        )?;
        let home_path = home.path().to_path_buf();
        Ok(Self {
            home: home_path.clone(),
            _home: home,
            project_dir: project.path().to_string_lossy().into_owned(),
            _project: project,
            database,
            transcripts: TranscriptHost::new(Arc::clone(&pool), home_path),
            pool,
        })
    }

    /// Keeps the door and transcript reads on the same pool when a fixture adds a fence.
    pub(crate) fn replace_pool(&mut self, pool: Pool) {
        self.pool = Arc::new(pool);
        self.transcripts = TranscriptHost::new(Arc::clone(&self.pool), self.home.clone());
    }

    pub(crate) fn session(
        &self,
        id: &str,
        external_id: &str,
        machine: &str,
        source: &str,
        project: &str,
    ) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(self.database.url())?;
        admin.batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
             VALUES ('{id}', '{external_id}', '{machine}', '{source}', '{project}');"
        ))?;
        Ok(())
    }

    /// Stores `variables` as the session's whole variable object.
    fn variables(&self, id: &str, variables: &Value) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(self.database.url())?;
        admin.execute(
            "DELETE FROM session_variables WHERE session_id = $1::text::uuid",
            &[&id],
        )?;
        admin.execute(
            "INSERT INTO session_variables (session_id, variables)
             VALUES ($1::text::uuid, $2::text::jsonb)",
            &[&id, &variables.to_string()],
        )?;
        Ok(())
    }

    /// Records `path` as the session's transcript.
    fn transcript(&self, id: &str, path: &Path) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(self.database.url())?;
        admin.batch_execute(&format!(
            "UPDATE sessions SET transcript_path = '{}' WHERE id = '{id}';",
            path.display()
        ))?;
        Ok(())
    }
}

/// A private OS home whose `relative` rollout records high reasoning effort, and that
/// rollout's path. Its directories are owner-only on Unix; other platforms keep the default.
fn codex_home(relative: &str) -> Result<(tempfile::TempDir, PathBuf)> {
    let home = tempfile::tempdir()?;
    let rollout = home.path().join(relative);
    let mut directory = home.path().to_path_buf();
    #[cfg(unix)]
    std::fs::set_permissions(&directory, Permissions::from_mode(0o700))?;
    for part in Path::new(relative)
        .parent()
        .iter()
        .flat_map(|parent| parent.iter())
    {
        directory.push(part);
        std::fs::create_dir(&directory)?;
        #[cfg(unix)]
        std::fs::set_permissions(&directory, Permissions::from_mode(0o700))?;
    }
    std::fs::write(
        &rollout,
        "{\"type\":\"turn_context\",\"payload\":{\"effort\":\"high\"}}\n",
    )?;
    Ok((home, rollout))
}

/// What the rule pass saw of one delivery.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    session_id: Option<Uuid>,
    project: PassProject,
    event_project: Option<String>,
    deadline: Instant,
    tool_response: Option<Value>,
    tool_output: Option<Value>,
    completeness: Option<Value>,
    reference: Option<Value>,
    effort: Option<Value>,
    /// The session type and mode a chat's event names.
    chat: [Option<Value>; 2],
}

type Reply = fn() -> Result<DriverOutcome, DriverError>;

/// A rule pass that records its input and answers a fixed reply.
struct Recorder {
    seen: Mutex<Option<Seen>>,
    /// The turn and wait marks of the event the pass saw last.
    marks: Mutex<Option<HookLifecycle>>,
    reply: Reply,
    release: bool,
}

impl Recorder {
    fn new(reply: Reply) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(None),
            marks: Mutex::new(None),
            reply,
            release: false,
        })
    }

    fn releasing(reply: Reply) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(None),
            marks: Mutex::new(None),
            reply,
            release: true,
        })
    }

    fn seen(&self) -> Option<Seen> {
        self.seen.lock().ok().and_then(|seen| seen.clone())
    }

    fn marks(&self) -> Option<HookLifecycle> {
        self.marks.lock().ok().and_then(|marks| marks.clone())
    }
}

impl RuleDriver for Recorder {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        if self.release {
            input.admission.release();
        }
        if let Ok(mut marks) = self.marks.lock() {
            *marks = Some(input.event.lifecycle.clone());
        }
        if let Ok(mut seen) = self.seen.lock() {
            *seen = Some(Seen {
                session_id: input.session_id,
                project: input.project,
                event_project: input.event.project_id.clone(),
                deadline: input.deadline,
                tool_response: input.event.data.get("tool_response").cloned(),
                tool_output: input.event.data.get("tool_output").cloned(),
                completeness: input.event.data.get("tool_output_completeness").cloned(),
                reference: input.event.data.get("tool_output_reference").cloned(),
                effort: input.event.data.get("effort").cloned(),
                chat: ["session_type", "chat_mode"]
                    .map(|key| input.event.metadata.get(key).cloned()),
            });
        }
        let reply = (self.reply)();
        Box::pin(async move { reply })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

fn decided(response: HookResponse) -> DriverOutcome {
    DriverOutcome {
        response,
        eager_changes: Map::new(),
        staged_effects: StagedEffects::default(),
        outcome: Outcome::MatchedAllow,
        audit_records: Vec::new(),
        observed_claim_task_id: None,
    }
}

fn allow() -> Result<DriverOutcome, DriverError> {
    Ok(decided(HookResponse::default()))
}

fn deny() -> Result<DriverOutcome, DriverError> {
    Ok(decided(HookResponse {
        decision: HookDecision::Deny,
        reason: Some(DENY_REASON.to_owned()),
        ..HookResponse::default()
    }))
}

fn staged() -> StagedEffects {
    StagedEffects {
        pending_message_ids: Some(json!(["m-1"])),
        ..StagedEffects::default()
    }
}

fn staging() -> Result<DriverOutcome, DriverError> {
    Ok(DriverOutcome {
        staged_effects: staged(),
        ..decided(HookResponse::default())
    })
}

fn staging_deny() -> Result<DriverOutcome, DriverError> {
    Ok(DriverOutcome {
        staged_effects: staged(),
        ..deny()?
    })
}

fn rendered_deny() -> Map<String, Value> {
    claude_render(HookResponse {
        decision: HookDecision::Deny,
        reason: Some(DENY_REASON.to_owned()),
        ..HookResponse::default()
    })
}

/// What the receipt store saw of one preparation; effects as their stored JSON.
#[derive(Clone, Debug, PartialEq)]
struct Prepared {
    scope: EpochScope,
    session_id: String,
    envelope_id: String,
    agy_turn_budget: Option<AgyTurnBudget>,
    staged_effects: Value,
    skip_empty_receipt: bool,
}

type Prepare = fn() -> Result<Option<PreparedReceipt>, DispatchError>;

/// A receipt store that records each request and answers a fixed reply.
struct Receipts {
    seen: Mutex<Vec<Prepared>>,
    reply: Prepare,
}

impl Receipts {
    fn new(reply: Prepare) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            reply,
        })
    }

    fn seen(&self) -> Vec<Prepared> {
        self.seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

impl ReceiptPreparation for Receipts {
    fn prepare<'a>(
        &'a self,
        request: ReceiptRequest<'a>,
    ) -> BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>> {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(Prepared {
                scope: request.scope,
                session_id: request.session_id.to_owned(),
                envelope_id: request.envelope_id.to_owned(),
                agy_turn_budget: request.agy_turn_budget,
                staged_effects: serde_json::to_value(request.staged_effects).unwrap_or_default(),
                skip_empty_receipt: request.skip_empty_receipt,
            });
        }
        let reply = (self.reply)();
        Box::pin(async move { reply })
    }
}

fn prepared() -> Result<Option<PreparedReceipt>, DispatchError> {
    Ok(Some(PreparedReceipt {
        receipt_id: "r-door-1".to_owned(),
        original_envelope_id: ENVELOPE.to_owned(),
        delivery_generation: 2,
        force_continue_count: None,
    }))
}

fn no_receipt() -> Result<Option<PreparedReceipt>, DispatchError> {
    Ok(None)
}

fn receipt_store_down() -> Result<Option<PreparedReceipt>, DispatchError> {
    Err(DispatchError::Handler(HandlerError::Handler {
        message: "receipt store down".to_owned(),
    }))
}

/// Counts the releases of the delivery's admission.
struct Released(Arc<AtomicUsize>);

impl AdmissionRelease for Released {
    fn release(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Codex observations that observe nothing.
struct Unobserved;

impl CodexObservations for Unobserved {
    fn observed_reasoning_effort(&self, _data: &Map<String, Value>) -> Option<String> {
        None
    }

    fn pending_shell_call(
        &self,
        _data: &Map<String, Value>,
        _command: &str,
    ) -> Option<PendingShell> {
        None
    }

    fn command_execution_result(
        &self,
        _data: &Map<String, Value>,
    ) -> Option<CommandExecutionResult> {
        None
    }
}

/// Each build's scope, hub machine, and session row as its id and machine.
type Built = Arc<Mutex<Vec<(EpochScope, Uuid, Option<(Uuid, Uuid)>)>>>;

fn codex_port(built: &Built) -> CodexObservationsPort {
    let built = Arc::clone(built);
    CodexObservationsPort(Arc::new(move |scope, hub, row, _limits| {
        if let Ok(mut built) = built.lock() {
            built.push((scope, hub, row.map(|row| (row.id, row.machine_id))));
        }
        Box::new(Unobserved) as Box<dyn CodexObservations>
    }))
}

/// The handles a binding is built over; each case removes the one it tests.
struct Parts<D = Recorder> {
    pool: bool,
    pass: Option<Arc<D>>,
    codex: Option<CodexObservationsPort>,
    projects: Option<ClaudeProjectsRoot>,
    grok_sessions: Option<GrokSessionsRoot>,
    droid_sessions: Option<DroidSessionsRoot>,
    agy_brain: Option<AgyBrainRoot>,
    transcripts: bool,
    config: ConfigEpoch,
    checkouts: Option<Arc<Checkouts>>,
    receipts: Option<Arc<dyn ReceiptPreparation>>,
    /// Lane port replacements; `None` builds every lane's own part.
    lanes: Option<Arc<dyn LaneOverrides>>,
    /// The person's side of a held hook; `None` as in production today.
    interactions: Option<Arc<dyn Interactions>>,
    /// The broker the lanes broadcast hook frames on.
    broker: BroadcastBroker,
    /// The native tools serve fills; empty, as before serve fills it, unless a row fills it.
    tools: NativeToolsSlot,
    /// The worker the lanes send session status notifications to; `None` drops them.
    status: Option<Arc<StatusWorker>>,
    /// Whether the rule pass runs the hub's session activation; unbound otherwise.
    activation: bool,
    /// The workspace reader serve inserts, which pane label announcements publish through.
    workspaces: Option<WorkspaceRead>,
    edit_trigger: Option<Arc<gobby_codeindex::jobs::trigger::EditTrigger>>,
    /// The stop control the lanes read; `None` keeps one with no stop reserved.
    stop: Option<StopControl>,
    /// The attention store the lanes write; `None` keeps one that publishes nowhere.
    attention: Option<Arc<AttentionStore>>,
    /// The completion hand-off serve always installs; `None` accepts every one.
    completion: Option<Arc<dyn CompletionDelivery>>,
    /// The linker of printed codes; `None` as where no gterm host is configured.
    windows: Option<Arc<WindowLinker>>,
}

struct AcceptedCompletions;

impl CompletionDelivery for AcceptedCompletions {
    fn deliver_completion(
        &self,
        _: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        Box::pin(async { Ok(()) })
    }
}

impl<D> Parts<D> {
    fn with(pass: &Arc<D>) -> Self {
        Self {
            pool: true,
            pass: Some(Arc::clone(pass)),
            codex: None,
            projects: None,
            grok_sessions: None,
            droid_sessions: None,
            agy_brain: None,
            transcripts: true,
            config: ConfigEpoch::unpublished(),
            checkouts: Some(Checkouts::new(admitted)),
            receipts: None,
            lanes: None,
            interactions: None,
            broker: BroadcastBroker::default(),
            tools: NativeToolsSlot::default(),
            status: None,
            activation: false,
            workspaces: None,
            edit_trigger: None,
            stop: None,
            attention: None,
            completion: None,
            windows: None,
        }
    }
}

fn with_receipts(pass: &Arc<Recorder>, receipts: &Arc<Receipts>) -> Parts {
    Parts {
        receipts: Some(receipts.clone()),
        ..Parts::with(pass)
    }
}

fn binding<D: RuleDriver + 'static>(hub: &Hub, parts: Parts<D>) -> HookExecution {
    binding_with_summary_model(hub, parts, None)
}

fn binding_with_summary_model<D: RuleDriver + 'static>(
    hub: &Hub,
    parts: Parts<D>,
    model: Option<gobby_sessions::ports::SummaryModelPort>,
) -> HookExecution {
    let mut extensions = ContextExtensions::new();
    extensions.insert::<Arc<dyn CompletionDelivery>>(
        parts
            .completion
            .unwrap_or_else(|| Arc::new(AcceptedCompletions)),
    );
    let summarizes = model.is_some();
    if let Some(model) = model {
        extensions.insert(model);
    }
    if let Some(trigger) = parts.edit_trigger {
        extensions.insert_shared(trigger);
    }
    let (config_publisher, config) = config_channel(parts.config);
    // Serve hands the door its lane handles only over the hub pool and the transcript host.
    let handles = (parts.pool && parts.transcripts)
        .then(|| seam::handles(hub).ok())
        .flatten();
    if let Some(driver) = parts.pass {
        let activation: Arc<dyn SessionActivation> = match (&handles, parts.activation) {
            // The hub's activation over the lanes' one coordinator, as serve builds it.
            (Some(handles), true) => hub_session_activation(HubActivationInputs {
                pool: Arc::clone(&hub.pool),
                hub: handles.hub,
                coordinator: Arc::clone(&handles.coordinator),
                user_home: hub.home.clone(),
                config: config.clone(),
                home: hub.home.clone(),
            }),
            _ => Arc::new(UnboundActivation),
        };
        extensions.insert(RulePass {
            driver,
            tools: Arc::new(parts.tools.clone()),
            activation,
            composer: None,
        });
    }
    if let Some(port) = parts.codex {
        extensions.insert(port);
    }
    if let Some(root) = parts.projects {
        extensions.insert(root);
    }
    if let Some(root) = parts.grok_sessions {
        extensions.insert(root);
    }
    if let Some(root) = parts.droid_sessions {
        extensions.insert(root);
    }
    if let Some(root) = parts.agy_brain {
        extensions.insert(root);
    }
    if parts.transcripts {
        extensions.insert(hub.transcripts.clone());
    }
    if let Some(checkouts) = parts.checkouts {
        extensions.insert(CwdMarkerCheckouts(checkouts));
    }
    if let Some(receipts) = parts.receipts {
        extensions.insert(ReceiptStore(receipts));
    }
    if let Some(workspaces) = parts.workspaces {
        extensions.insert(workspaces);
    }
    if let Some(windows) = parts.windows {
        extensions.insert(windows);
    }
    // Serve builds the lanes' worker from the context's (serve/hook_door.rs), so the door's own
    // session rows announce to the same one.
    if let Some(status) = &parts.status {
        extensions.insert_shared(Arc::clone(status));
    }
    if let Some(handles) = handles {
        let status = parts.status.unwrap_or_else(|| Arc::clone(&handles.status));
        let stop = parts.stop.unwrap_or_else(|| handles.stop.clone());
        let attention = parts
            .attention
            .unwrap_or_else(|| Arc::clone(&handles.attention));
        let handles = LaneHandles {
            comms_mirror_read: None,
            attached_speech: None,
            status,
            stop,
            attention,
            config: config.clone(),
            publisher: Arc::new(BroadcastBrokerPublisher::new(parts.broker.clone())),
            broker: parts.broker,
            hold_open_interactions: parts.interactions,
            tools: Arc::new(parts.tools),
            ..handles
        };
        // A row that replaces a lane hands the door its built lanes.
        if let Some(overrides) = parts.lanes {
            extensions.insert(Lanes::build(handles.clone(), Some(overrides)));
        }
        extensions.insert(handles);
    }
    let context = FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: parts.pool.then(|| Arc::clone(&hub.pool)),
        config,
        home: hub.home.clone(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    if summarizes {
        // Serve starts the Sessions family over the door's context; the first start in a process
        // binds the shared services the lanes summarize through.
        let started = futures_util::FutureExt::now_or_never(RouteFamily::<FrontDoorState>::start(
            &gobby_sessions::SESSIONS,
            &context,
        ));
        assert!(
            matches!(started, Some(Ok(()))),
            "the Sessions family starts"
        );
    }
    HookExecution::new(context)
}

/// One admitted delivery from `scope`, carrying `header` as its session header.
pub(crate) struct Delivery {
    source: &'static str,
    hook_type: &'static str,
    scope: EpochScope,
    /// The hub machine admission compared the envelope with; the fixture hub by default.
    hub: Option<Uuid>,
    header: Option<String>,
    pub(crate) agent: Option<AgentClaims>,
    /// The machine of the API key the front door verified; only such a caller claims its session.
    /// A node delivery always has one, because admission takes any other caller for the hub.
    key_machine: Option<String>,
    /// Whether an agent-run header came with the delivery; admission does not verify it.
    agent_run: bool,
    /// The caller the kernel proved, if any. The daemon's own process by default: its replay
    /// runs whoever owns the session, and proves and mints nothing (session_claimant.py).
    peer: Option<VerifiedSocketPeer>,
    envelope: Option<String>,
    live: Option<String>,
    input: Value,
    deadline: Instant,
    released: Arc<AtomicUsize>,
}

impl Delivery {
    pub(crate) fn claude(hook_type: &'static str, scope: EpochScope, input: Value) -> Self {
        Self {
            source: "claude",
            hook_type,
            scope,
            hub: Uuid::parse_str(HUB).ok(),
            header: None,
            agent: None,
            key_machine: scope_key(scope),
            agent_run: false,
            peer: Some(VerifiedSocketPeer::new(
                std::process::id(),
                ProcessStart::from_unix_micros(0),
                None,
            )),
            envelope: None,
            live: None,
            input,
            deadline: Instant::now() + Duration::from_secs(30),
            released: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Moves this delivery to `scope`. A node's scope is admitted only for that node's own API
    /// key (execute.rs), so the key machine moves with it.
    pub(crate) fn rescope(&mut self, scope: EpochScope) {
        self.scope = scope;
        self.key_machine = scope_key(scope);
    }

    pub(crate) fn header(mut self, header: &str) -> Self {
        self.header = Some(header.to_owned());
        self
    }

    /// This delivery admitted with `deadline` as its budget's end.
    pub(crate) fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = deadline;
        self
    }

    /// This delivery from the CLI `source`.
    pub(crate) fn source(mut self, source: &'static str) -> Self {
        self.source = source;
        self
    }

    /// The envelope id header admission accepted.
    pub(crate) fn envelope(mut self, envelope: &str) -> Self {
        self.envelope = Some(envelope.to_owned());
        self
    }

    /// The hub machine admission read, parsed; `None` when admission found none.
    fn hub(mut self, hub: Option<Uuid>) -> Self {
        self.hub = hub;
        self
    }

    /// This delivery from a caller with the hub's own API key.
    pub(crate) fn hub_key(mut self) -> Self {
        self.key_machine = Some(HUB.to_owned());
        self
    }

    /// This delivery with an agent-run header.
    pub(crate) fn agent_run(mut self) -> Self {
        self.agent_run = true;
        self
    }

    /// This delivery from the caller the kernel proved; `None` when it proved none.
    fn peer(mut self, peer: Option<VerifiedSocketPeer>) -> Self {
        self.peer = peer;
        self
    }

    /// The live decision id header admission validated.
    fn live(mut self, live: &str) -> Self {
        self.live = Some(live.to_owned());
        self
    }

    pub(crate) fn admitted(&self) -> AdmittedDelivery {
        AdmittedDelivery {
            envelope: Envelope {
                hook_type: self.hook_type.to_owned(),
                source: self.source.to_owned(),
                input_data: self.input.clone(),
                critical: false,
                enqueued_at: None,
                response_capability: json!(1),
            },
            admitted_header: self.envelope.clone(),
            live_decision_id: self.live.clone(),
            platform_session_id: self.header.clone(),
            verified_agent: self.agent.clone(),
            key_machine: self.key_machine.clone(),
            agent_run: self.agent_run,
            replayed: false,
            interaction_authority: None,
            peer: self.peer.clone(),
            scope: self.scope,
            hub: self.hub,
            deadline: self.deadline,
            admission: Box::new(Released(Arc::clone(&self.released))),
        }
    }
}

fn hub_tool_call(cwd: &str) -> Value {
    json!({
        "session_id": EXTERNAL,
        "cwd": cwd,
        "machine_id": HUB,
        "hook_event_name": "PreToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": "README.md"},
    })
}

fn node() -> Result<EpochScope> {
    Ok(EpochScope::Remote(Uuid::parse_str(NODE)?))
}

/// The machine of the API key a delivery in `scope` was admitted with.
fn scope_key(scope: EpochScope) -> Option<String> {
    match scope {
        EpochScope::Remote(machine) => Some(machine.to_string()),
        EpochScope::Local => None,
    }
}

pub(crate) fn run(
    binding: &HookExecution,
    delivery: &Delivery,
) -> Result<Result<AdapterOutcome, AdapterExecutionError>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(runtime.block_on(binding.execute(delivery.admitted())))
}

/// Claude's own rendering of `response` for a before-tool hook.
pub(crate) fn claude_render(response: HookResponse) -> Map<String, Value> {
    claude_render_for("pre-tool-use", response)
}

/// Claude's own rendering of `response` for `hook_type`.
fn claude_render_for(hook_type: &str, response: HookResponse) -> Map<String, Value> {
    let local = LocalCheckout::default();
    let mut backend = UnboundCheckoutBackend;
    let mut reads = CheckoutReads::new(EpochScope::Local, "", &local, &mut backend);
    let adapter = ClaudeAdapter::new(hook_type, EpochScope::Local, &mut reads);
    adapter
        .translate_from_hook_response(response)
        .unwrap_or_default()
}

pub(crate) fn uuid(id: &str) -> Result<Uuid> {
    Ok(Uuid::parse_str(id)?)
}

fn unavailable(message: &str) -> Result<AdapterOutcome, AdapterExecutionError> {
    Err(AdapterExecutionError::Unavailable {
        message: message.to_owned(),
    })
}

/// What a node hook that names a conversation gets: the hub cannot prove the CLI behind it
/// (session_claim.py `claim_hook`, recorded as a 403 `claimant_unverified`).
fn unverified<T>() -> Result<T, AdapterExecutionError> {
    Err(AdapterExecutionError::Forbidden {
        code: "claimant_unverified",
    })
}

#[test]
fn a_bound_session_runs_the_pass_and_renders_its_deny() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(deny);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(
        outcome,
        Ok(AdapterOutcome {
            response: claude_render(HookResponse {
                decision: HookDecision::Deny,
                reason: Some(DENY_REASON.to_owned()),
                ..HookResponse::default()
            }),
            evaluated: true,
            credential: None,
            hold: None,
            notice: None,
        })
    );
    assert_eq!(
        pass.seen(),
        Some(Seen {
            session_id: Some(uuid(SESSION)?),
            project: PassProject::Project(uuid(PROJECT)?),
            event_project: Some(PROJECT.to_owned()),
            deadline: delivery.deadline,
            tool_response: None,
            tool_output: None,
            completeness: None,
            reference: None,
            effort: None,
            chat: [None, None],
        })
    );
    Ok(())
}

/// Python reads the saved result back in (claude_code.py:81-98). The door reads none until a
/// contained reader is bound, so the pass sees the notice as it arrived.
#[test]
fn a_saved_result_notice_is_not_read_back_from_disk() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let saved = PathBuf::from(&hub.project_dir)
        .join(EXTERNAL)
        .join("tool-results");
    std::fs::create_dir_all(&saved)?;
    let saved = saved.join("mcp-tracker-list_tasks-1.txt");
    std::fs::write(&saved, "the saved result text")?;
    let notice = format!(
        "Error: result (120,000 characters) exceeds maximum allowed tokens. \
         Output has been saved to {}.",
        saved.display()
    );
    let pass = Recorder::new(allow);
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "PostToolUse",
        "tool_name": "mcp__tracker__list_tasks",
        "tool_input": {"status": "open"},
        "tool_response": notice,
    });
    let delivery = Delivery::claude("post-tool-use", EpochScope::Local, input);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(false));
    let notice = Some(Value::String(notice));
    assert_eq!(
        pass.seen()
            .map(|seen| (seen.tool_response, seen.tool_output)),
        Some((notice.clone(), notice))
    );
    Ok(())
}

/// The claims of a session token minted on `machine`.
fn claims(session: &str, machine: &str) -> AgentClaims {
    AgentClaims {
        kind: "session".to_owned(),
        session_id: session.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: machine.to_owned(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    }
}

/// Reading a saved result back. Claude's notice names a slash path, so these run on Unix.
#[cfg(unix)]
mod saved_results {
    use anyhow::bail;
    use std::os::unix::fs::symlink;

    use gobby_daemon::front_door::hook_execution::claude_projects_root;
    use gobby_ingress::adapters::capabilities::provider_capabilities;
    use tokio::sync::{Semaphore, TryAcquireError};

    use super::*;

    const PROJECTS: &str = ".claude/projects";
    const FOLDER: &str = ".claude/projects/-srv-app";
    const FILE: &str = "tool-results/mcp-tracker-list_tasks-1.txt";
    const TEXT: &str = "the saved result text";

    /// An OS home whose Claude projects directory is owner-only, as Claude makes it.
    fn claude_home() -> Result<(tempfile::TempDir, PathBuf)> {
        let home = tempfile::tempdir()?;
        let path = home.path().canonicalize()?;
        std::fs::create_dir_all(path.join(PROJECTS))?;
        std::fs::set_permissions(path.join(PROJECTS), Permissions::from_mode(0o700))?;
        Ok((home, path))
    }

    /// Writes `bytes` as the saved result of `session` (a path below `home`), at the modes
    /// Claude gives its folders and files.
    fn save(home: &Path, session: &str, bytes: impl AsRef<[u8]>) -> Result<PathBuf> {
        let mut directory = home.to_path_buf();
        for part in Path::new(session).join("tool-results").iter() {
            directory.push(part);
            if !directory.exists() {
                std::fs::create_dir(&directory)?;
                std::fs::set_permissions(&directory, Permissions::from_mode(0o755))?;
            }
        }
        let file = home.join(session).join(FILE);
        std::fs::write(&file, bytes)?;
        std::fs::set_permissions(&file, Permissions::from_mode(0o644))?;
        Ok(file)
    }

    /// A hub that holds the Claude session `EXTERNAL` as `SESSION`.
    fn claude_hub() -> Result<Hub> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        Ok(hub)
    }

    fn own_session() -> String {
        format!("{FOLDER}/{EXTERNAL}")
    }

    fn notice(saved: &Path) -> Value {
        Value::String(format!(
            "Error: result (120,000 characters) exceeds maximum allowed tokens. \
             Output has been saved to {}.",
            saved.display()
        ))
    }

    fn post_tool(scope: EpochScope, cwd: &str, saved: &Path) -> Delivery {
        let machine = if scope == EpochScope::Local {
            HUB
        } else {
            NODE
        };
        let input = json!({
            "session_id": EXTERNAL,
            "cwd": cwd,
            "machine_id": machine,
            "hook_event_name": "PostToolUse",
            "tool_name": "mcp__tracker__list_tasks",
            "tool_input": {"status": "open"},
            "tool_response": notice(saved),
        });
        Delivery {
            agent: Some(claims(SESSION, machine)),
            ..Delivery::claude("post-tool-use", scope, input)
        }
    }

    fn parts(pass: &Arc<Recorder>, home: &Path) -> Parts {
        Parts {
            projects: Some(claude_projects_root(Some(home), None)),
            ..Parts::with(pass)
        }
    }

    /// The tool response the rule pass sees for `delivery`, after checking that the pass's
    /// tool output is the same.
    fn response(hub: &Hub, parts: Parts, delivery: &Delivery) -> Result<Value> {
        let pass = parts.pass.clone().context("a rule pass is bound")?;
        let outcome = run(&binding(hub, parts), delivery)?;
        ensure!(outcome.is_ok(), "{outcome:?}");
        let seen = pass.seen().context("the rule pass ran")?;
        ensure!(seen.tool_output == seen.tool_response, "{seen:?}");
        seen.tool_response.context("a tool response")
    }

    /// `response` for a local delivery naming `saved`, under `home`'s projects directory.
    fn read_back(hub: &Hub, home: &Path, saved: &Path) -> Result<Value> {
        let delivery = post_tool(EpochScope::Local, &hub.project_dir, saved);
        response(hub, parts(&Recorder::new(allow), home), &delivery)
    }

    /// Python opens the file as text, so CRLF and CR line ends arrive as LF.
    #[test]
    fn a_sessions_own_saved_result_replaces_its_notice() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let config = home.join("custom-claude");
        let projects = config.join("projects");
        std::fs::create_dir_all(&projects)?;
        std::fs::set_permissions(projects, Permissions::from_mode(0o700))?;
        let session = format!("custom-claude/projects/-srv-app/{EXTERNAL}");
        for (saved, expected) in [(TEXT, TEXT), ("a\r\nb\rc\n", "a\nb\nc\n")] {
            let path = save(&home, &session, saved)?;
            let delivery = post_tool(EpochScope::Local, &hub.project_dir, &path);
            let mut fixture = parts(&Recorder::new(allow), &home);
            fixture.projects = Some(claude_projects_root(Some(&home), Some(config.as_os_str())));
            assert_eq!(
                response(&hub, fixture, &delivery)?,
                json!(expected),
                "{saved:?}"
            );
        }
        Ok(())
    }

    /// Python's text read fails the hook on bytes that are not UTF-8.
    #[test]
    fn a_saved_result_that_is_not_utf8_fails_the_hook() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), b"text \xff\xfe")?;
        let pass = Recorder::new(allow);
        let delivery = post_tool(EpochScope::Local, &hub.project_dir, &saved);
        let outcome = run(&binding(&hub, parts(&pass, &home)), &delivery)?;
        assert!(
            matches!(outcome, Err(AdapterExecutionError::Failed { .. })),
            "{outcome:?}"
        );
        assert_eq!(pass.seen(), None);
        Ok(())
    }

    /// `read_back` with the configured limit set to `limit`.
    fn read_within(hub: &Hub, home: &Path, saved: &Path, limit: &Value) -> Result<Value> {
        let parts = Parts {
            config: ConfigEpoch {
                revision: 1,
                active_values: Arc::new(Map::from_iter([(
                    "hooks.claude_saved_result_bytes".to_owned(),
                    limit.clone(),
                )])),
            },
            ..parts(&Recorder::new(allow), home)
        };
        let delivery = post_tool(EpochScope::Local, &hub.project_dir, saved);
        response(hub, parts, &delivery)
    }

    #[test]
    fn the_configured_limit_is_inclusive() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), TEXT)?;
        for (limit, expected) in [(TEXT.len(), json!(TEXT)), (TEXT.len() - 1, notice(&saved))] {
            let seen = read_within(&hub, &home, &saved, &json!(limit))?;
            assert_eq!(seen, expected, "{limit}");
        }
        Ok(())
    }

    /// A limit that is not a positive integer means the 16 MiB default, never no limit.
    #[test]
    fn an_unusable_limit_means_the_default() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), TEXT)?;
        let oversized = saved.with_file_name("mcp-oversized-1.txt");
        std::fs::File::create(&oversized)?.set_len(16 * 1024 * 1024 + 1)?;
        for limit in [json!(null), json!(0), json!(-1), json!(1.5), json!("many")] {
            let seen = read_within(&hub, &home, &saved, &limit)?;
            assert_eq!(seen, json!(TEXT), "{limit}");
            let seen = read_within(&hub, &home, &oversized, &limit)?;
            assert!(
                seen == notice(&oversized),
                "{limit} read the oversized file"
            );
        }
        Ok(())
    }

    /// The read holds one of the transcript service's permits, so the delivery waits while
    /// none is free.
    #[test]
    fn a_saved_result_is_read_under_a_transcript_permit() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), TEXT)?;
        let permits = Arc::clone(hub.transcripts.permits());
        let free = permits.available_permits();
        let held = Arc::clone(&permits).try_acquire_many_owned(u32::try_from(free)?)?;
        let pass = Recorder::new(allow);
        let binding = binding(&hub, parts(&pass, &home));
        let delivery = post_tool(EpochScope::Local, &hub.project_dir, &saved);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let outcome = runtime.block_on(async {
            let mut execution = binding.execute(delivery.admitted());
            let early = tokio::time::timeout(Duration::from_secs(1), &mut execution).await;
            ensure!(early.is_err(), "the delivery did not wait: {early:?}");
            drop(held);
            Ok(execution.await)
        })?;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            pass.seen().and_then(|seen| seen.tool_response),
            Some(json!(TEXT))
        );
        assert_eq!(permits.available_permits(), free);
        Ok(())
    }

    /// With no permit free, a delivery that would read the file waits. Stop waits too: its lane
    /// reads the Claude transcript under a permit (lanes/stop/terminal.rs:91), as Python reads
    /// it for the queued-prompt fence (turn_lifecycle.py:636-654). Every other Claude hook, and
    /// an unknown one, finishes although its payload carries the same notice.
    #[test]
    fn only_post_tool_hooks_reach_for_a_saved_result() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), TEXT)?;
        let permits = Arc::clone(hub.transcripts.permits());
        let free = u32::try_from(permits.available_permits())?;
        let _held = Arc::clone(&permits).try_acquire_many_owned(free)?;
        let mut deliveries: Vec<Delivery> = provider_capabilities("claude")
            .context("Claude's capabilities")?
            .hook_aliases
            .iter()
            .flat_map(|(alias, hook)| [*alias, *hook])
            .chain(["unknown-hook"])
            .map(|hook_type| Delivery {
                hook_type,
                ..post_tool(EpochScope::Local, &hub.project_dir, &saved)
            })
            .collect();
        // The Stop deliveries go last, so the expected list keeps its order.
        deliveries.sort_by_key(|delivery| delivery.hook_type.eq_ignore_ascii_case("stop"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut waiting = Vec::new();
        let mut read = Vec::new();
        for delivery in &deliveries {
            let pass = Recorder::new(allow);
            let binding = binding(&hub, parts(&pass, &home));
            if runtime
                .block_on(waits_for_a_permit(&binding, delivery, &permits, &hub.pool))
                .with_context(|| delivery.hook_type)?
            {
                waiting.push(delivery.hook_type);
            }
            if pass.seen().and_then(|seen| seen.tool_response) == Some(json!(TEXT)) {
                read.push(delivery.hook_type);
            }
        }
        let post_tool = [
            "PostToolUse",
            "post-tool-use",
            "PostToolUseFailure",
            "post-tool-use-failure",
        ];
        assert_eq!(waiting, [&post_tool[..], &["Stop", "stop"]].concat());
        assert_eq!(read, post_tool);
        Ok(())
    }

    /// The admission budget `Delivery::claude` gives, counted from each delivery's own start.
    const BUDGET: Duration = Duration::from_secs(30);

    /// Runs `delivery` alone on `binding` while no transcript permit is free, requires it to
    /// succeed, and says whether it was queued for a permit. It is admitted with a fresh budget
    /// and bounded only by it. After each poll the test adds one permit and, before polling
    /// again, tries to take it: tokio hands a released permit to a queued acquire at once
    /// (batch_semaphore.rs add_permits_locked), so finding none is the event that this
    /// execution was queued. A permit still free is taken back and polling goes on. An
    /// execution that finishes first took none, since none was free. Every branch that finishes
    /// leaves no permit free: the one handed over comes back when the execution ends and is
    /// taken back. A queued execution that outlives its budget fails with what was observed
    /// at that moment; a permit it still holds stays with it, and that error ends the test.
    async fn waits_for_a_permit(
        binding: &HookExecution,
        delivery: &Delivery,
        permits: &Semaphore,
        pool: &Pool,
    ) -> Result<bool> {
        ensure!(
            permits.available_permits() == 0,
            "a transcript permit is free"
        );
        let mut admitted = delivery.admitted();
        admitted.deadline = Instant::now() + BUDGET;
        let deadline = tokio::time::Instant::from_std(admitted.deadline);
        let mut execution =
            std::pin::pin!(tokio::time::timeout_at(deadline, binding.execute(admitted)));
        let queued = loop {
            tokio::select! {
                biased;
                outcome = &mut execution => break outcome.map(|outcome| (false, outcome)),
                () = tokio::task::yield_now() => {}
            }
            permits.add_permits(1);
            match permits.try_acquire() {
                Err(TryAcquireError::NoPermits) => {
                    let event = Instant::now();
                    let outcome = execution.await;
                    if outcome.is_err() {
                        let observed = after_the_permit(permits, pool, event);
                        if let Ok(free) = permits.try_acquire() {
                            free.forget();
                        }
                        bail!("the delivery outlived its budget after its permit: {observed}");
                    }
                    break outcome.map(|outcome| (true, outcome));
                }
                Ok(free) => free.forget(),
                Err(closed) => return Err(closed.into()),
            }
        };
        if queued.as_ref().is_ok_and(|(queued, _)| *queued) {
            permits.try_acquire()?.forget();
        }
        let (queued, outcome) = queued.context("the delivery outlived its budget")?;
        ensure!(outcome.is_ok(), "the delivery failed: {:?}", outcome.err());
        ensure!(
            permits.available_permits() == 0,
            "a transcript permit was left free"
        );
        Ok(queued)
    }

    /// What one reading shows when a queued execution's budget runs out, taken while it is
    /// still alive: whether the permit handed over is still out, and the hub pool's counters.
    /// It names no step; only this execution runs, so the counters are its own.
    fn after_the_permit(permits: &Semaphore, pool: &Pool, event: Instant) -> String {
        let status = pool.status();
        format!(
            "{:?} after the permit was handed over; permit still out: {}; pool size {} \
             available {} waiting {}",
            event.elapsed(),
            permits.available_permits() == 0,
            status.size,
            status.available,
            status.waiting,
        )
    }

    /// A saved result is read only for the session a token minted on the hub proves. With no
    /// permit free, a delivery that reaches for the file waits; every one here finishes with
    /// its notice, although the payload names a real hub session.
    #[test]
    fn a_saved_result_needs_a_proven_session_on_the_hub() -> Result<()> {
        const ON_NODE: &str = "22222222-2222-4333-8444-555555555555";
        const CODEX: &str = "33333333-2222-4333-8444-555555555555";
        const OTHER: &str = "44444444-2222-4333-8444-555555555555";
        const UNKNOWN: &str = "55555555-2222-4333-8444-555555555555";
        let hub = claude_hub()?;
        hub.session(ON_NODE, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
        hub.session(CODEX, EXTERNAL, HUB, "codex", PROJECT)?;
        hub.session(OTHER, "claude-external-other", HUB, "claude", PROJECT)?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), TEXT)?;
        let permits = Arc::clone(hub.transcripts.permits());
        let free = u32::try_from(permits.available_permits())?;
        let _held = Arc::clone(&permits).try_acquire_many_owned(free)?;
        let cases: Vec<_> = [
            ("no verified token", None),
            ("a token minted on a node", Some(claims(SESSION, NODE))),
            ("a token that names no machine", Some(claims(SESSION, ""))),
            ("a session without a row", Some(claims(UNKNOWN, HUB))),
            ("a session on a node", Some(claims(ON_NODE, HUB))),
            ("another CLI's session", Some(claims(CODEX, HUB))),
            ("another Claude session", Some(claims(OTHER, HUB))),
        ]
        .into_iter()
        .map(|(case, agent)| {
            let pass = Recorder::new(allow);
            let delivery = Delivery {
                agent,
                ..post_tool(EpochScope::Local, &hub.project_dir, &saved).header(SESSION)
            };
            (case, binding(&hub, parts(&pass, &home)), pass, delivery)
        })
        .collect();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut reached = Vec::new();
        for (case, binding, _, delivery) in &cases {
            if runtime
                .block_on(waits_for_a_permit(binding, delivery, &permits, &hub.pool))
                .with_context(|| *case)?
            {
                reached.push(*case);
            }
        }
        assert_eq!(reached, [""; 0]);
        for (case, _, pass, _) in &cases {
            let seen = pass.seen().context("the rule pass ran")?;
            assert_eq!(seen.tool_response, Some(notice(&saved)), "{case}");
        }
        Ok(())
    }

    #[test]
    fn a_path_that_is_not_the_sessions_own_saved_result_keeps_its_notice() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let own = own_session();
        let outside = format!(".claude/projects-old/-srv-app/{EXTERNAL}");
        save(&home, &own, TEXT)?;
        let folder = home.join(&own).join("tool-results/mcp-folder-1.txt");
        std::fs::create_dir(&folder)?;
        for (case, path) in [
            ("outside the root", save(&home, &outside, TEXT)?),
            (
                "too shallow",
                save(&home, &format!("{PROJECTS}/{EXTERNAL}"), TEXT)?,
            ),
            (
                "too deep",
                save(&home, &format!("{FOLDER}/nested/{EXTERNAL}"), TEXT)?,
            ),
            (
                "another session",
                save(&home, &format!("{FOLDER}/{EXTERNAL}-other"), TEXT)?,
            ),
            (
                "a parent part inside the root",
                home.join(format!("{FOLDER}/../-srv-app/{EXTERNAL}/{FILE}")),
            ),
            (
                "a parent part that leaves the root",
                home.join(format!(
                    "{PROJECTS}/../projects-old/-srv-app/{EXTERNAL}/{FILE}"
                )),
            ),
            ("a directory", folder),
            (
                "a missing file",
                home.join(&own).join("tool-results/mcp-missing-1.txt"),
            ),
        ] {
            assert_eq!(read_back(&hub, &home, &path)?, notice(&path), "{case}");
        }
        Ok(())
    }

    #[test]
    fn a_linked_saved_result_keeps_its_notice() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), TEXT)?;
        let results = home.join(own_session()).join("tool-results");
        let symlinked = results.join("mcp-symlink-1.txt");
        symlink(&saved, &symlinked)?;
        let twice = results.join("mcp-twice-1.txt");
        std::fs::write(&twice, TEXT)?;
        std::fs::hard_link(&twice, results.join("mcp-twice-2.txt"))?;
        let linked = home.join(PROJECTS).join("-srv-linked");
        std::fs::create_dir(&linked)?;
        symlink(home.join(own_session()), linked.join(EXTERNAL))?;
        for (case, path) in [
            ("a symlinked file", symlinked),
            ("a hard-linked file", twice),
            ("a symlinked folder", linked.join(EXTERNAL).join(FILE)),
        ] {
            assert_eq!(read_back(&hub, &home, &path)?, notice(&path), "{case}");
        }
        Ok(())
    }

    #[test]
    fn a_root_open_to_other_users_keeps_the_notice() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), TEXT)?;
        std::fs::set_permissions(home.join(PROJECTS), Permissions::from_mode(0o755))?;
        assert_eq!(read_back(&hub, &home, &saved)?, notice(&saved));
        Ok(())
    }

    /// A door without a transcript service has no hook lanes, so it refuses the pass: serve
    /// builds lane handles only with the transcript host (serve/hook_door.rs:162-166,
    /// hook_execution.rs:645-647), as codex_without_the_transcript_service_is_unavailable shows.
    /// Python's kept notice on a failed read stays covered by
    /// a_root_open_to_other_users_keeps_the_notice.
    #[test]
    fn a_saved_result_without_a_transcript_service_is_unavailable() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), TEXT)?;
        let pass = Recorder::new(allow);
        let parts = Parts {
            transcripts: false,
            ..parts(&pass, &home)
        };
        let delivery = post_tool(EpochScope::Local, &hub.project_dir, &saved);
        let outcome = run(&binding(&hub, parts), &delivery)?;
        assert_eq!(outcome, unavailable("no hook lanes are bound"));
        assert_eq!(pass.seen(), None);
        Ok(())
    }

    /// A node's path names a file on the node; the claim refuses its hook before any pass.
    #[test]
    fn a_node_saved_result_is_refused_before_the_pass() -> Result<()> {
        let hub = claude_hub()?;
        let (_guard, home) = claude_home()?;
        let saved = save(&home, &own_session(), TEXT)?;
        let delivery = post_tool(node()?, "/srv/node-app", &saved);
        let pass = Recorder::new(allow);
        let outcome = run(&binding(&hub, parts(&pass, &home)), &delivery)?;
        assert_eq!(outcome, unverified());
        assert_eq!(pass.seen(), None);
        Ok(())
    }
}

/// Grok cuts a large MCP result short in the hook and names the file that holds all of it
/// (Python's `_spilled_mcp_output`, grok.py:44-60).
#[cfg(unix)]
mod grok_overflow {
    use std::os::unix::fs::symlink;

    use gobby_daemon::front_door::hook_execution::grok_sessions_root;

    use super::*;

    const SESSIONS: &str = ".grok/sessions";
    const FOLDER: &str = "%2Fsrv%2Fapp";
    const OTHER_SESSION: &str = "grok-external-other";
    const CALL: &str = "call_7";

    /// Creates `path` and each missing folder above it at `mode`.
    fn folder(path: &Path, mode: u32) -> Result<()> {
        if path.exists() {
            return Ok(());
        }
        folder(path.parent().context("a parent folder")?, mode)?;
        std::fs::create_dir(path)?;
        std::fs::set_permissions(path, Permissions::from_mode(mode))?;
        Ok(())
    }

    /// An OS home whose Grok sessions folder is owner-only, as Grok makes it.
    fn grok_home() -> Result<(tempfile::TempDir, PathBuf)> {
        let home = tempfile::tempdir()?;
        let path = home.path().canonicalize()?;
        folder(&path.join(SESSIONS), 0o700)?;
        Ok((home, path))
    }

    /// Writes a whole result as `<session>/<leaf>/<call>.json` at Grok's modes: the session is
    /// owner-only, and the folder in it is open to other users.
    fn spill(session: &Path, leaf: &str, call: &str) -> Result<String> {
        folder(session, 0o700)?;
        folder(&session.join(leaf), 0o755)?;
        let file = session.join(leaf).join(format!("{call}.json"));
        std::fs::write(&file, r#"{"complete":true}"#)?;
        std::fs::set_permissions(&file, Permissions::from_mode(0o644))?;
        Ok(file.display().to_string())
    }

    fn own_session(home: &Path) -> PathBuf {
        home.join(SESSIONS).join(FOLDER).join(EXTERNAL)
    }

    fn notice(path: &str) -> String {
        format!(
            "partial\n\n[MCP output truncated: 10 of 20 bytes shown. \
             Full output written to: {path}. The full output is valid JSON]"
        )
    }

    /// A post-tool delivery in Grok's own spelling of its keys.
    fn post_tool(scope: EpochScope, cwd: &str, path: &str) -> Delivery {
        let machine = if scope == EpochScope::Local {
            HUB
        } else {
            NODE
        };
        let input = json!({
            "sessionId": EXTERNAL,
            "cwd": cwd,
            "machine_id": machine,
            "hookEventName": "post_tool_use",
            "toolName": "mcp__tracker__list_tasks",
            "toolUseId": CALL,
            "toolInput": {"status": "open"},
            "toolResult": {"type": "MCP", "output": {"OkayOutput": notice(path)}},
        });
        Delivery {
            source: "grok",
            agent: Some(claims(SESSION, machine)),
            ..Delivery::claude("post_tool_use", scope, input)
        }
    }

    /// The tool output the rule pass sees, its completeness and its reference.
    type Output = (Option<Value>, Option<Value>, Option<Value>);

    fn whole() -> Output {
        (
            Some(json!({"complete": true})),
            Some(json!("complete")),
            None,
        )
    }

    fn truncated(path: &str) -> Output {
        (
            Some(json!(notice(path))),
            Some(json!("incomplete")),
            Some(json!(path)),
        )
    }

    fn parts(pass: &Arc<Recorder>, home: &Path) -> Parts {
        Parts {
            grok_sessions: Some(grok_sessions_root(Some(home))),
            ..Parts::with(pass)
        }
    }

    fn seen(pass: &Recorder) -> Result<Output> {
        let seen = pass.seen().context("the rule pass ran")?;
        Ok((seen.tool_output, seen.completeness, seen.reference))
    }

    fn output(hub: &Hub, parts: Parts, delivery: &Delivery) -> Result<Output> {
        let pass = parts.pass.clone().context("a rule pass is bound")?;
        let outcome = run(&binding(hub, parts), delivery)?;
        ensure!(outcome.is_ok(), "{outcome:?}");
        seen(&pass)
    }

    /// A hub that holds the Grok session `EXTERNAL` as `SESSION`.
    fn grok_hub() -> Result<Hub> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "grok", PROJECT)?;
        Ok(hub)
    }

    /// A managed run names the file through its own Grok home, whose sessions folder links to
    /// the real one (grok_sandbox_home.py).
    #[test]
    fn a_sessions_own_overflow_replaces_its_truncated_output() -> Result<()> {
        let hub = grok_hub()?;
        let (_guard, home) = grok_home()?;
        let direct = spill(&own_session(&home), "mcp", CALL)?;
        let managed = format!(
            "/srv/gobby/run/sandbox/run-1/cache/grok-home/sessions/{FOLDER}/{EXTERNAL}/mcp/{CALL}.json"
        );
        let mut wrong = Vec::new();
        for (case, path) in [("its own path", direct), ("a managed run's path", managed)] {
            let delivery = post_tool(EpochScope::Local, &hub.project_dir, &path);
            let seen = output(&hub, parts(&Recorder::new(allow), &home), &delivery)?;
            if seen != whole() {
                wrong.push((case, seen));
            }
        }
        assert!(wrong.is_empty(), "(case, observed): {wrong:#?}");
        Ok(())
    }

    /// The read holds one of the transcript service's permits, so the delivery waits while
    /// none is free.
    #[test]
    fn an_overflow_is_read_under_a_transcript_permit() -> Result<()> {
        let hub = grok_hub()?;
        let (_guard, home) = grok_home()?;
        let path = spill(&own_session(&home), "mcp", CALL)?;
        let permits = Arc::clone(hub.transcripts.permits());
        let free = permits.available_permits();
        let held = Arc::clone(&permits).try_acquire_many_owned(u32::try_from(free)?)?;
        let pass = Recorder::new(allow);
        let binding = binding(&hub, parts(&pass, &home));
        let delivery = post_tool(EpochScope::Local, &hub.project_dir, &path);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let outcome = runtime.block_on(async {
            let mut execution = binding.execute(delivery.admitted());
            let early = tokio::time::timeout(Duration::from_secs(1), &mut execution).await;
            ensure!(early.is_err(), "the delivery did not wait: {early:?}");
            drop(held);
            Ok(execution.await)
        })?;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(seen(&pass)?, whole());
        assert_eq!(permits.available_permits(), free);
        Ok(())
    }

    #[test]
    fn an_overflow_needs_a_proven_session_on_the_hub() -> Result<()> {
        const ON_NODE: &str = "22222222-2222-4333-8444-555555555555";
        const CODEX: &str = "33333333-2222-4333-8444-555555555555";
        const OTHER: &str = "44444444-2222-4333-8444-555555555555";
        const UNKNOWN: &str = "55555555-2222-4333-8444-555555555555";
        let hub = grok_hub()?;
        hub.session(ON_NODE, EXTERNAL, NODE, "grok", NODE_PROJECT)?;
        hub.session(CODEX, EXTERNAL, HUB, "codex", PROJECT)?;
        hub.session(OTHER, OTHER_SESSION, HUB, "grok", PROJECT)?;
        let (_guard, home) = grok_home()?;
        let path = spill(&own_session(&home), "mcp", CALL)?;
        let local = |agent| Delivery {
            agent,
            ..post_tool(EpochScope::Local, &hub.project_dir, &path).header(SESSION)
        };
        let mut wrong = Vec::new();
        for (case, delivery) in [
            ("no verified token", local(None)),
            (
                "a token minted on a node",
                local(Some(claims(SESSION, NODE))),
            ),
            (
                "a token that names no machine",
                local(Some(claims(SESSION, ""))),
            ),
            ("a session without a row", local(Some(claims(UNKNOWN, HUB)))),
            ("a session on a node", local(Some(claims(ON_NODE, HUB)))),
            ("another CLI's session", local(Some(claims(CODEX, HUB)))),
            ("another Grok session", local(Some(claims(OTHER, HUB)))),
        ] {
            let seen = output(&hub, parts(&Recorder::new(allow), &home), &delivery)?;
            if seen != truncated(&path) {
                wrong.push((case, seen));
            }
        }
        assert!(wrong.is_empty(), "(case, observed): {wrong:#?}");

        let pass = Recorder::new(allow);
        let on_node = post_tool(node()?, "/srv/node-app", &path);
        let outcome = run(&binding(&hub, parts(&pass, &home)), &on_node)?;
        assert_eq!(outcome, unverified(), "a node delivery");
        assert_eq!(pass.seen(), None, "a node delivery");
        Ok(())
    }

    /// Every path here but the missing one leads to a real file, so only the refusal keeps the
    /// truncated output.
    #[test]
    fn a_path_that_is_not_this_calls_overflow_keeps_the_truncated_output() -> Result<()> {
        let hub = grok_hub()?;
        let (_guard, home) = grok_home()?;
        let sessions = home.join(SESSIONS);
        let root = sessions.display();
        let own = own_session(&home);
        let path = spill(&own, "mcp", CALL)?;
        let tail = format!("{EXTERNAL}/mcp/{CALL}.json");
        spill(&sessions.join(EXTERNAL), "mcp", CALL)?;
        spill(&home.join(".grok").join(EXTERNAL), "mcp", CALL)?;
        symlink(sessions.join(FOLDER), sessions.join("linked"))?;
        let twice = sessions.join("twice").join(EXTERNAL);
        let hard_linked = spill(&twice, "mcp", CALL)?;
        std::fs::hard_link(&hard_linked, twice.join("mcp/call_9.json"))?;
        let bound = || parts(&Recorder::new(allow), &home);
        let mut wrong = Vec::new();
        for (case, path) in [
            (
                "another session",
                spill(&sessions.join(FOLDER).join(OTHER_SESSION), "mcp", CALL)?,
            ),
            ("another call", spill(&own, "mcp", "call_8")?),
            ("a folder that is not mcp", spill(&own, "other", CALL)?),
            ("an empty project part", format!("{root}//{tail}")),
            ("a dot as the project", format!("{root}/./{tail}")),
            ("a parent part as the project", format!("{root}/../{tail}")),
            ("a linked project folder", format!("{root}/linked/{tail}")),
            ("a hard-linked file", hard_linked),
            ("a missing file", format!("{root}/%2Fsrv%2Fgone/{tail}")),
        ] {
            let delivery = post_tool(EpochScope::Local, &hub.project_dir, &path);
            let seen = output(&hub, bound(), &delivery)?;
            if seen != truncated(&path) {
                wrong.push((case, seen));
            }
        }

        let delivery = post_tool(EpochScope::Local, &hub.project_dir, &path);
        let seen = output(&hub, Parts::with(&Recorder::new(allow)), &delivery)?;
        if seen != truncated(&path) {
            wrong.push(("no root is bound", seen));
        }
        std::fs::set_permissions(&sessions, Permissions::from_mode(0o755))?;
        let seen = output(&hub, bound(), &delivery)?;
        if seen != truncated(&path) {
            wrong.push(("a root open to other users", seen));
        }
        assert!(wrong.is_empty(), "(case, observed): {wrong:#?}");
        Ok(())
    }

    /// A door without a transcript service has no hook lanes, so it refuses the pass: serve
    /// builds lane handles only with the transcript host (serve/hook_door.rs:162-166,
    /// hook_execution.rs:645-647), as codex_without_the_transcript_service_is_unavailable shows.
    #[test]
    fn an_overflow_without_a_transcript_service_is_unavailable() -> Result<()> {
        let hub = grok_hub()?;
        let (_guard, home) = grok_home()?;
        let path = spill(&own_session(&home), "mcp", CALL)?;
        let pass = Recorder::new(allow);
        let parts = Parts {
            transcripts: false,
            ..parts(&pass, &home)
        };
        let delivery = post_tool(EpochScope::Local, &hub.project_dir, &path);
        let outcome = run(&binding(&hub, parts), &delivery)?;
        assert_eq!(outcome, unavailable("no hook lanes are bound"));
        assert_eq!(pass.seen(), None);
        Ok(())
    }
}

#[test]
fn a_non_decision_hook_with_a_session_is_not_evaluated() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "hello",
    });
    let delivery = Delivery::claude("user-prompt-submit", EpochScope::Local, input).header(SESSION);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(false));
    Ok(())
}

/// Another machine's row for this external id is neither bound nor adopted: register refuses it
/// and the pass runs for no session, with the foreign row untouched and no row added (a recorded
/// difference: Python's lookup binds it, storage/sessions/_discovery.py:31-72).
#[test]
fn a_foreign_machine_session_row_is_not_the_pass_session() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", PROJECT)?;
    let before = session_text(&hub, SESSION)?;
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(false));
    assert_eq!(pass.seen().map(|seen| seen.session_id), Some(None));
    assert_eq!(session_text(&hub, SESSION)?, before);
    assert_eq!(session_counts(&hub, PROJECT)?.1, 1);
    Ok(())
}

/// The foreign-owner check reads the admitted machine's row first (gsessions hook_rows.rs
/// find_by_external_id_any_project, ORDER BY machine_id = admitted DESC): with the hub's own
/// row for this external id in another project, a newer foreign row in the payload's project
/// does not turn register's refusal into an unbound pass. The refusal stands as the
/// fail-closed deny, no pass runs, and neither row changes. Under an updated_at-only lookup
/// the newer foreign row would win and the pass would run unbound and allow.
#[test]
fn the_hub_machines_row_outranks_a_newer_foreign_row_and_the_refusal_stands() -> Result<()> {
    const HUB_ROW: &str = "33333333-4444-4555-8666-777777777777";
    const SEAM: &str = "Workflow evaluation failed; blocking tool call for safety: SeamUnavailable";
    let hub = Hub::new(Some(HUB))?;
    hub.session(HUB_ROW, EXTERNAL, HUB, "claude", NODE_PROJECT)?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", PROJECT)?;
    let before = (session_text(&hub, HUB_ROW)?, session_text(&hub, SESSION)?);
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    let answer = outcome.as_ref().map(|outcome| {
        let output = &outcome.response["hookSpecificOutput"];
        (
            outcome.evaluated,
            output["permissionDecision"].as_str(),
            output["permissionDecisionReason"].as_str(),
        )
    });
    assert_eq!(
        answer,
        Ok((false, Some("deny"), Some(SEAM))),
        "register's refusal stands as the fail-closed deny: {outcome:?}"
    );
    assert!(
        pass.seen().is_none(),
        "no pass runs on a refused registration"
    );
    assert_eq!(
        (session_text(&hub, HUB_ROW)?, session_text(&hub, SESSION)?),
        before
    );
    assert_eq!(session_counts(&hub, PROJECT)?, (1, 2));
    Ok(())
}

#[test]
fn a_session_row_for_another_external_id_is_not_the_pass_session() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, "claude-external-other", HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(false));
    assert_eq!(pass.seen().map(|seen| seen.session_id), Some(None));
    Ok(())
}

#[test]
fn a_session_row_from_another_source_is_not_the_pass_session() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(false));
    assert_eq!(pass.seen().map(|seen| seen.session_id), Some(None));
    Ok(())
}

/// A local pre-tool-use with no header and no row registers its session on the miss, and the
/// door adopts it, so the session's deferred start runs before the live pass. This pass denies
/// every event, the start included: the start's deny ends the delivery and still renders. Python
/// returns that deny (hook_manager.py:501-507) before its sole `delivery.evaluated = True`
/// (:759-760), so the tool decision gets no verdict.
#[test]
fn a_deny_without_a_bound_session_still_renders() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(deny);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(
        outcome,
        Ok(AdapterOutcome {
            response: claude_render(HookResponse {
                decision: HookDecision::Deny,
                reason: Some(DENY_REASON.to_owned()),
                ..HookResponse::default()
            }),
            // As lanes/session_start.rs a_denying_deferred_start_is_final_without_a_verdict.
            evaluated: false,
            credential: None,
            hold: None,
            notice: None,
        })
    );
    Ok(())
}

#[test]
fn an_unparseable_session_header_runs_without_a_session() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header("not-a-session-uuid");
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(false));
    assert_eq!(pass.seen().map(|seen| seen.session_id), Some(None));
    Ok(())
}

/// ghook falls back to the CLI's own session id for the header (dispatch.rs:494-506).
/// That id names no internal session row, so the pass runs with no session.
#[test]
fn a_header_carrying_the_cli_session_id_runs_without_a_session() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let cli_id = "9f8e7d6c-5b4a-4392-8a1b-0c9d8e7f6a5b";
    hub.session(SESSION, cli_id, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let mut input = hub_tool_call(&hub.project_dir);
    input["session_id"] = json!(cli_id);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, input).header(cli_id);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(false));
    assert_eq!(pass.seen().map(|seen| seen.session_id), Some(None));
    Ok(())
}

#[test]
fn a_claude_node_tool_with_no_session_row_is_refused_before_the_pass() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/pipeline/cases/edge.json"
    ))?;
    let case = corpus["cases"]
        .as_array()
        .context("recorded edge cases")?
        .iter()
        .find(|case| case["id"] == "claude-node-session-missing-row")
        .context("recorded Claude node missing-row case")?;
    let mut input = case["payload"].clone();
    let external_id = case["payload"]["session_id"]
        .as_str()
        .context("recorded Claude external session ID")?;
    input["cwd"] = json!("/srv/node-app");
    input["machine_id"] = json!(NODE);
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude("pre-tool-use", node()?, input);

    let receipts = Receipts::new(|| Ok(None));
    let mut parts = Parts::with(&pass);
    parts.receipts = Some(receipts.clone());
    let outcome = run(&binding(&hub, parts), &delivery)?;

    assert_eq!(
        outcome,
        unverified(),
        "the claim answers before the session lookup can miss"
    );
    assert!(pass.seen().is_none(), "the rule pass must not run");
    assert!(
        receipts.seen().is_empty(),
        "refusal must not prepare a receipt"
    );
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT EXISTS (SELECT 1 FROM sessions WHERE source = 'claude' AND external_id = $1),
                EXISTS (SELECT 1 FROM session_startup_marks
                        WHERE source = 'claude' AND external_id = $1)",
        &[&external_id],
    )?;
    assert_eq!(
        (row.get::<_, bool>(0), row.get::<_, bool>(1)),
        (false, false),
        "the refused node delivery must leave neither a session nor a startup mark"
    );
    Ok(())
}

#[test]
fn a_claude_node_tool_with_an_existing_session_is_refused_before_the_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let mut input = hub_tool_call("/srv/node-app");
    input["machine_id"] = json!(NODE);
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude("pre-tool-use", node()?, input);
    let binding = binding(&hub, Parts::with(&pass));

    assert_eq!(run(&binding, &delivery)?, unverified(), "no header");
    assert_eq!(
        run(&binding, &delivery.header(SESSION))?,
        unverified(),
        "the session header proves no CLI"
    );
    assert_eq!(pass.seen(), None);
    Ok(())
}

#[test]
fn a_node_delivery_never_binds_a_hub_owned_session() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": "/srv/node-app/src",
        "machine_id": NODE,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "hello",
    });
    let delivery = Delivery::claude("user-prompt-submit", node()?, input).header(SESSION);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(outcome, unverified());
    assert_eq!(pass.seen(), None);
    Ok(())
}

/// Python's `find_active_by_external_id` (storage/sessions/_discovery.py:74-103) passes over
/// an ended session, however recent.
#[test]
fn a_live_session_names_the_project_over_a_newer_ended_one() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let ended = "22222222-3333-4444-8555-666666666666";
    hub.session(SESSION, EXTERNAL, HUB, "claude", NODE_PROJECT)?;
    hub.session(ended, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.batch_execute(&format!(
        "UPDATE sessions SET status = 'active', updated_at = now() - interval '1 hour'
             WHERE id = '{SESSION}';
         UPDATE sessions SET status = 'closed', updated_at = now() WHERE id = '{ended}';"
    ))?;
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(
        pass.seen().map(|seen| seen.project),
        Some(PassProject::Project(uuid(NODE_PROJECT)?))
    );
    Ok(())
}

/// Declared pin: the driver-not-called assert passes in red; the outcome assert fails first.
#[test]
fn a_skipped_project_allows_without_the_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(deny);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, hub_tool_call("/"));
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(
        outcome,
        Ok(AdapterOutcome {
            response: claude_render(HookResponse::default()),
            evaluated: false,
            credential: None,
            hold: None,
            notice: None,
        })
    );
    assert_eq!(pass.seen(), None);
    Ok(())
}

#[test]
fn a_hub_contract_probe_runs_the_pass_for_the_global_project() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call("/tmp/gobby-contract-probe-3b/work"),
    );
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    // A pre-tool-use miss registers its session (session_lookup.py:69-83, :669-680), so the
    // tool decision is evaluated (hook_manager.py:759-760).
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(true));
    assert_eq!(
        pass.seen().map(|seen| seen.project),
        Some(PassProject::Project(uuid(GLOBAL_PROJECT_ID)?))
    );
    Ok(())
}

#[test]
fn a_hub_cwd_without_project_metadata_is_an_invalid_request() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let bare = tempfile::tempdir()?;
    let cwd = bare.path().to_string_lossy().into_owned();
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, hub_tool_call(&cwd));
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(
        outcome,
        Err(AdapterExecutionError::InvalidRequest {
            message: format!(
                "No .gobby/project.json found in {cwd}. Run 'gobby init' in your project \
                 directory first."
            ),
        })
    );
    Ok(())
}

/// The hook names no conversation, so there is nothing to claim and the checkout decides.
#[test]
fn a_node_cwd_without_a_checkout_row_is_an_invalid_request() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let input = json!({
        "cwd": "/srv/elsewhere",
        "machine_id": NODE,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "hello",
    });
    let delivery = Delivery::claude("user-prompt-submit", node()?, input);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(
        outcome,
        Err(AdapterExecutionError::InvalidRequest {
            message: format!("checkout_read_unavailable: no_checkout_row (machine {NODE})"),
        })
    );
    Ok(())
}

/// hooks.py:730 answers a project the hook cannot resolve as a refused request.
#[test]
fn unresolvable_projects_are_invalid_requests() {
    let node = Uuid::from_u128(7);
    assert_eq!(
        [
            project_error(&ProjectError::NoCheckoutRow { machine: node }),
            project_error(&ProjectError::NoProjectJson("/work".to_owned())),
        ],
        [
            AdapterExecutionError::InvalidRequest {
                message: format!("checkout_read_unavailable: no_checkout_row (machine {node})"),
            },
            AdapterExecutionError::InvalidRequest {
                message: "No .gobby/project.json found in /work. Run 'gobby init' in your \
                          project directory first."
                    .to_owned(),
            },
        ]
    );
}

/// hooks.py:863 answers any other failure, an unavailable project read included, as a
/// failed hook.
#[test]
fn an_unavailable_project_read_fails() {
    assert_eq!(
        project_error(&ProjectError::ReadUnavailable("pool closed".to_owned())),
        AdapterExecutionError::Failed {
            message: "project read unavailable: pool closed".to_owned(),
        }
    );
}

#[test]
fn an_unparseable_project_id_fails() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let odd = tempfile::tempdir()?;
    std::fs::create_dir_all(odd.path().join(".gobby"))?;
    std::fs::write(
        odd.path().join(".gobby/project.json"),
        json!({"id": "not-a-project-uuid"}).to_string(),
    )?;
    let cwd = odd.path().to_string_lossy().into_owned();
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, hub_tool_call(&cwd));
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(
        outcome,
        Err(AdapterExecutionError::Failed {
            message: "invalid hook project id: not-a-project-uuid".to_owned(),
        })
    );
    Ok(())
}

/// How one failed rule pass is answered.
enum Failing {
    Retries,
    Continues,
    ContinuesWithStateLoadAudit,
    /// Blocks for this reason, with one audit row under this rule id and tool name.
    Blocks(&'static str, &'static str, &'static str),
}

/// Every audit row written since the last call: session, step, kind, rule, result, tool,
/// condition and reason.
fn taken_audit_rows(hub: &Hub) -> Result<Vec<[Option<String>; 8]>> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let rows = admin.query(
        "DELETE FROM workflow_audit_log RETURNING session_id::text, step, event_type, rule_id,
             result, tool_name, condition, reason",
        &[],
    )?;
    Ok(rows
        .iter()
        .map(|row| std::array::from_fn(|column| row.get(column)))
        .collect())
}

/// Rule-pass failures follow Python's policy except that a Stop state-load failure continues
/// with an allow audit row, and a database limit before the delivery's own deadline blocks a tool
/// decision. Blocked decisions are audited under the bound session.
#[test]
fn a_rule_pass_error_answers_as_python_does() -> Result<()> {
    const SAFETY: &str = "hook-before-tool-safety";
    const DATABASE: &str = "The database did not answer in time. Try again.";
    const DEFINITIONS: &str =
        "Workflow evaluation failed; blocking tool call for safety: DefinitionsUnavailable";
    const INPUT: &str =
        "Workflow evaluation failed; blocking tool call for safety: InputUnavailable";
    const SEAM: &str = "Workflow evaluation failed; blocking tool call for safety: SeamUnavailable";
    let deadline: Reply = || Err(DriverError::DeadlineExceeded);
    let definitions: Reply = || Err(DriverError::DefinitionsUnavailable);
    let input: Reply = || Err(DriverError::InputUnavailable);
    let seam: Reply = || Err(DriverError::SeamUnavailable);
    let stop_load: Reply = || Err(DriverError::StopLoadFailure);
    let read = json!({"tool_name": "Read", "tool_input": {"file_path": "README.md"}});
    let proxied = json!({
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {"server_name": "synthetic", "tool_name": "probe", "arguments": {}},
    });
    let prompt = json!({"prompt": "hello"});
    let none = json!({});
    let tool = ("pre-tool-use", "PreToolUse", &read);
    let proxy = ("pre-tool-use", "PreToolUse", &proxied);
    let permission = ("permission-request", "PermissionRequest", &read);
    let submit = ("user-prompt-submit", "UserPromptSubmit", &prompt);
    let stop = ("stop", "Stop", &none);
    let stop_failure = ("stop-failure", "StopFailure", &none);

    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut expected = Vec::new();
    let mut observed = Vec::new();
    for (name, (hook_type, event_name, fields), reply, bound, failing) in [
        (
            "tool database limit",
            tool,
            deadline,
            true,
            Failing::Blocks(DATABASE, SAFETY, "Read"),
        ),
        (
            "tool definitions",
            tool,
            definitions,
            true,
            Failing::Blocks(DEFINITIONS, SAFETY, "Read"),
        ),
        (
            "tool input",
            tool,
            input,
            true,
            Failing::Blocks(INPUT, SAFETY, "Read"),
        ),
        (
            "tool seam",
            tool,
            seam,
            true,
            Failing::Blocks(SEAM, SAFETY, "Read"),
        ),
        (
            "proxied tool seam",
            proxy,
            seam,
            true,
            Failing::Blocks(SEAM, SAFETY, "synthetic:probe"),
        ),
        (
            "unbound tool seam",
            tool,
            seam,
            false,
            Failing::Blocks(SEAM, SAFETY, "Read"),
        ),
        (
            "permission database limit",
            permission,
            deadline,
            true,
            Failing::Blocks(DATABASE, SAFETY, "Read"),
        ),
        (
            "permission seam",
            permission,
            seam,
            true,
            Failing::Blocks(SEAM, SAFETY, "Read"),
        ),
        ("prompt deadline", submit, deadline, true, Failing::Retries),
        ("prompt seam", submit, seam, true, Failing::Continues),
        ("stop deadline", stop, deadline, true, Failing::Continues),
        ("stop seam", stop, seam, true, Failing::Continues),
        (
            "stop load",
            stop,
            stop_load,
            true,
            Failing::ContinuesWithStateLoadAudit,
        ),
        (
            "stop failure deadline",
            stop_failure,
            deadline,
            true,
            Failing::Continues,
        ),
        (
            "stop failure seam",
            stop_failure,
            seam,
            true,
            Failing::Continues,
        ),
    ] {
        let mut body = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": event_name,
        });
        if let (Some(body), Some(fields)) = (body.as_object_mut(), fields.as_object()) {
            body.extend(fields.clone());
        }
        let mut delivery = Delivery::claude(hook_type, EpochScope::Local, body);
        if bound {
            delivery = delivery.header(SESSION);
        }
        let outcome = run(
            &binding(&hub, Parts::with(&Recorder::new(reply))),
            &delivery,
        )?;
        observed.push((name, outcome, taken_audit_rows(&hub)?));

        // Every body names EXTERNAL, so a call without a header still reaches the seeded row
        // by its external id (session_lookup.py:602): it is evaluated (hook_manager.py:759-760)
        // and its block is audited under that session.
        let resolved = true;
        let answered = |response| {
            Ok(AdapterOutcome {
                response: claude_render_for(hook_type, response),
                evaluated: resolved && matches!(hook_type, "pre-tool-use" | "permission-request"),
                credential: None,
                hold: None,
                notice: None,
            })
        };
        expected.push(match failing {
            Failing::Retries => (
                name,
                Err(AdapterExecutionError::EvaluationTimedOut {
                    message: "DeadlineExceeded".to_owned(),
                }),
                Vec::new(),
            ),
            // A failed pass on a prompt continues and enrichment still runs, so the session's
            // first prompt carries its identity block (event_enrichment.py:108-118).
            Failing::Continues if event_name == "UserPromptSubmit" => (
                name,
                answered(HookResponse {
                    context: Some(identity(SESSION, EXTERNAL)),
                    ..HookResponse::default()
                }),
                Vec::new(),
            ),
            Failing::Continues => (name, answered(HookResponse::default()), Vec::new()),
            Failing::ContinuesWithStateLoadAudit => (
                name,
                answered(HookResponse::default()),
                vec![
                    [
                        SESSION,
                        "-",
                        "rule_eval",
                        "variable-load-failure",
                        "allow",
                        "-",
                        "-",
                        "Could not load session state. Continuing the turn end.",
                    ]
                    .map(|column| Some(column.to_owned())),
                ],
            ),
            Failing::Blocks(reason, rule, tool_name) => (
                name,
                answered(HookResponse {
                    decision: HookDecision::Block,
                    reason: Some(reason.to_owned()),
                    ..HookResponse::default()
                }),
                resolved
                    .then(|| {
                        [
                            SESSION,
                            "-",
                            "rule_eval",
                            rule,
                            "block",
                            tool_name,
                            "-",
                            reason,
                        ]
                        .map(|column| Some(column.to_owned()))
                    })
                    .into_iter()
                    .collect(),
            ),
        });
    }
    let wrong: Vec<_> = observed
        .iter()
        .zip(&expected)
        .filter(|(observed, expected)| observed != expected)
        .collect();
    assert!(wrong.is_empty(), "(observed, expected): {wrong:#?}");
    Ok(())
}

/// Context that needs two pages.
fn two_pages() -> String {
    "synthetic context line\n".repeat(600)
}

/// `outcome` with `context` in its response.
fn carrying(
    outcome: Result<DriverOutcome, DriverError>,
    context: String,
) -> Result<DriverOutcome, DriverError> {
    let mut outcome = outcome?;
    outcome.response.context = Some(context);
    Ok(outcome)
}

/// A denial whose context fits no single page still reaches the CLI with its reason. Without
/// a carried queue that context is not shown, and the pass's staged effects go with it: a
/// receipt must not mark unseen messages delivered. Python keeps such a denial only for a
/// session whose queue it can read (degradation.py:168-221) and otherwise lets the tool run
/// (degradation.py:197-200, hooks.py:863-882). An allow goes out without its context too, and
/// its effects stay unstaged in the same way. A bound Droid
/// delivery with a receipt store carries its queue: page 1 renders with the denial and the
/// remainder is staged with the pass's effects, though this store prepares no receipt.
#[test]
fn a_denial_stands_when_its_context_cannot_be_carried() -> Result<()> {
    const CODEX_SESSION: &str = "22222222-3333-4444-8555-666666666666";
    let denial: Reply = || carrying(staging_deny(), two_pages());
    let unbroken: Reply = || carrying(staging_deny(), "x".repeat(10_000));
    let refused_permission: Reply = || {
        let mut outcome = carrying(staging(), two_pages())?;
        outcome.response.permission_decision = Some(PermissionDecision::Deny);
        Ok(outcome)
    };
    let allowed: Reply = || carrying(staging(), two_pages());
    let (droid_tool, droid_tool_effects) = paged("droid", "PreToolUse", denial, Vec::new())?;
    let (droid_prompt, droid_prompt_effects) =
        paged("droid", "UserPromptSubmit", denial, Vec::new())?;

    let claude_prompt = claude_render_for(
        "user-prompt-submit",
        HookResponse {
            decision: HookDecision::Deny,
            reason: Some(DENY_REASON.to_owned()),
            ..HookResponse::default()
        },
    );
    let claude_permission = claude_render(HookResponse {
        permission_decision: Some(PermissionDecision::Deny),
        ..HookResponse::default()
    });
    let codex_tool = json!({
        "decision": "block",
        "reason": DENY_REASON,
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": DENY_REASON,
        },
    });
    let codex_permission = json!({
        "continue": true,
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": {"behavior": "deny", "message": DENY_REASON},
        },
    });

    let claude_tool = ("claude", "pre-tool-use", "PreToolUse");
    let claude_submit = ("claude", "user-prompt-submit", "UserPromptSubmit");
    let codex_pre = ("codex", "PreToolUse", "PreToolUse");
    let codex_ask = ("codex", "PermissionRequest", "PermissionRequest");
    let droid_pre = ("droid", "PreToolUse", "PreToolUse");
    let droid_submit = ("droid", "UserPromptSubmit", "UserPromptSubmit");
    let claude = Some(SESSION);
    let codex = Some(CODEX_SESSION);
    let droid = Some(DROID_SESSION);

    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(CODEX_SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    hub.session(DROID_SESSION, EXTERNAL, HUB, "droid", PROJECT)?;
    let home = Home::new(Some(HUB));
    let peer: SocketAddr = PEER.parse()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut wrong = Vec::new();
    for (name, (source, hook_type, event_name), session, reply, want) in [
        (
            "claude tool",
            claude_tool,
            claude,
            denial,
            json!(rendered_deny()),
        ),
        (
            "claude tool unbound",
            claude_tool,
            None,
            denial,
            json!(rendered_deny()),
        ),
        (
            "claude tool unbroken context",
            claude_tool,
            claude,
            unbroken,
            json!(rendered_deny()),
        ),
        (
            "claude tool permission decision",
            claude_tool,
            claude,
            refused_permission,
            json!(claude_permission),
        ),
        (
            "claude prompt",
            claude_submit,
            claude,
            denial,
            json!(claude_prompt),
        ),
        ("codex tool", codex_pre, codex, denial, codex_tool.clone()),
        ("codex tool unbound", codex_pre, None, denial, codex_tool),
        (
            "codex permission",
            codex_ask,
            codex,
            denial,
            codex_permission,
        ),
        ("droid tool", droid_pre, droid, denial, json!(droid_tool)),
        (
            "droid tool unbound",
            droid_pre,
            None,
            denial,
            // The body's external id finds the droid row (session_lookup.py:602), so the
            // unbound call pages like the bound one.
            json!(droid_tool),
        ),
        (
            "droid prompt",
            droid_submit,
            droid,
            denial,
            json!(droid_prompt),
        ),
        (
            "claude tool allow",
            claude_tool,
            claude,
            allowed,
            json!(claude_render(HookResponse::default())),
        ),
    ] {
        let receipts = Receipts::new(no_receipt);
        let pass = Recorder::new(reply);
        let has_queue_carrier = source == "droid";
        let execution = binding(
            &hub,
            Parts {
                codex: Some(codex_port(&Built::default())),
                ..if has_queue_carrier {
                    with_receipts(&pass, &receipts)
                } else {
                    Parts::with(&pass)
                }
            },
        );
        let door = scripted_door(&home.path, Arc::new(execution), json!({}));
        let mut input = hub_tool_call(&hub.project_dir);
        input["hook_event_name"] = json!(event_name);
        input["prompt"] = json!("hello");
        let body = delivery(source, hook_type, input);
        let envelope_id = format!("n-1767225600000-{}", name.replace(' ', "-"));
        let request = match session {
            Some(session) => session_post(&envelope_id, &body, session),
            None => hook_post(&envelope_id, &body, None),
        };
        let answer =
            runtime.block_on(async { observe(door.handle(request, peer, false).await).await });

        let effects = match name {
            "droid tool" | "droid tool unbound" => droid_tool_effects.clone(),
            "droid prompt" => droid_prompt_effects.clone(),
            _ => json!(StagedEffects::default()),
        };
        // Droid can still bind by the body's external id when the header is absent.
        let asks = has_queue_carrier
            .then(|| {
                asked(
                    DROID_SESSION,
                    &envelope_id,
                    effects,
                    event_name != "UserPromptSubmit",
                )
            })
            .into_iter()
            .collect::<Vec<_>>();
        let observed = (answer, receipts.seen());
        let expected = (json!({"status": 200, "body": want}), asks);
        if observed != expected {
            wrong.push((name, observed, expected));
        }
    }
    assert!(wrong.is_empty(), "(row, observed, expected): {wrong:#?}");
    Ok(())
}

/// Routes no help, so the oracle's Droid adapter keeps every prompt.
struct NoHelp;

impl HelpRouting for NoHelp {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

/// The queued row every seeded queue holds, as the adapter reads it.
fn queued() -> Vec<ContextPiece> {
    vec![ContextPiece {
        part: "queued".to_owned(),
        body: "carried synthetic line".to_owned(),
        number: 0,
        total: 0,
    }]
}

/// The stored form of [`queued`].
fn queued_rows() -> Value {
    json!([["queued", "carried synthetic line"]])
}

/// The variable that holds the carried queue of `source`'s `hook_type`, named for the
/// adapter's own context channel.
fn queue_variable(source: &str, hook_type: &str) -> Result<String> {
    let channel = if source == "grok" {
        provider_capabilities(source)
            .context("a known provider")?
            .context_channel_for(hook_type)
            .as_str()
    } else {
        DroidAdapter::context_channel(hook_type).context("a context channel")?
    };
    let variable = carried_context_variable(channel).context("a carried queue")?;
    Ok(variable.into_owned())
}

/// The adapter's own paging of `reply`'s answer over the carried `pending` queue: the rendered
/// response, and the pass's staged effects with the queue's remainder staged under the hook's
/// queue variable (a drained queue as null).
fn paged(
    source: &str,
    hook_type: &str,
    reply: Reply,
    pending: Vec<ContextPiece>,
) -> Result<(Map<String, Value>, Value)> {
    paged_as(source, hook_type, reply, pending, None)
}

/// [`paged`] for the first context-building hook of `first`, a hub session in PROJECT named by
/// EXTERNAL: the adapter also renders its identity block (event_enrichment.py:108-118).
fn paged_as(
    source: &str,
    hook_type: &str,
    reply: Reply,
    pending: Vec<ContextPiece>,
    first: Option<&str>,
) -> Result<(Map<String, Value>, Value)> {
    let variable = queue_variable(source, hook_type)?;
    let mut outcome = reply().ok().context("the pass decides")?;
    if let Some(session) = first {
        outcome.response.metadata.extend([
            ("session_id".to_owned(), json!(session)),
            ("external_id".to_owned(), json!(EXTERNAL)),
            ("machine_id".to_owned(), json!(HUB)),
            ("project_id".to_owned(), json!(PROJECT)),
            ("_first_hook_for_session".to_owned(), json!(true)),
        ]);
    }
    let mut remainder = None;
    let mut effect = |effect: ContextEffect| {
        if let ContextEffect::Stage(rows) = effect {
            remainder = Some(if rows.is_empty() {
                Value::Null
            } else {
                json!(rows)
            });
        }
        Ok::<(), String>(())
    };
    let rendered = if source == "grok" {
        GrokAdapter::new(EpochScope::Local).render_with_context(
            hook_type,
            &outcome.response,
            Some(pending),
            ADDITIONAL_CONTEXT_LIMIT,
            &mut effect,
        )?
    } else {
        DroidAdapter::new(EpochScope::Local, &NoHelp).render_with_context(
            hook_type,
            &outcome.response,
            Some(pending),
            ADDITIONAL_CONTEXT_LIMIT,
            &mut effect,
        )?
    };
    let staged = match remainder {
        Some(rows) => outcome.staged_effects.merge(&StagedEffects {
            session_variables: Some(json!({ variable: rows })),
            ..StagedEffects::default()
        }),
        None => outcome.staged_effects,
    };
    Ok((rendered, json!(staged)))
}

/// The `prepared` receipt as a rendered response carries it.
fn prepared_receipt() -> Value {
    json!({
        "receipt_id": "r-door-1",
        "original_envelope_id": ENVELOPE,
        "delivery_generation": 2,
    })
}

/// A bound delivery from the hub, under the `ENVELOPE` admission.
fn bound(source: &'static str, hook_type: &'static str, session: &str, cwd: &str) -> Delivery {
    let mut input = hub_tool_call(cwd);
    input["hook_event_name"] = json!(hook_type);
    input["prompt"] = json!("hello");
    Delivery::claude(hook_type, EpochScope::Local, input)
        .source(source)
        .header(session)
        .envelope(ENVELOPE)
}

#[test]
fn bound_native_context_channels_stage_their_remainder_with_the_receipt() -> Result<()> {
    const CODEX_SESSION: &str = "22222222-3333-4444-8555-666666666666";
    const AGY_SESSION: &str = "55555555-6666-4777-8888-999999999999";
    const OTHER_CLAUDE: &str = "55555555-6666-4777-8888-999999999998";
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(CODEX_SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    hub.session(AGY_SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
    hub.session(OTHER_CLAUDE, "other-claude", HUB, "claude", PROJECT)?;
    hub.variables(
        OTHER_CLAUDE,
        &json!({"_carried_context": [["fixture", "other session queue"]]}),
    )?;
    let mut failures = Vec::new();
    for (source, hook, session, channel) in [
        ("claude", "pre-tool-use", SESSION, "additionalContext"),
        ("codex", "PreToolUse", CODEX_SESSION, "systemMessage"),
        (
            "codex",
            "UserPromptSubmit",
            CODEX_SESSION,
            "additionalContext",
        ),
        ("agy", "PostInvocation", AGY_SESSION, "injectSteps"),
    ] {
        let variable = carried_context_variable(channel).context("a carried queue")?;
        let other_channel = match (source, channel) {
            ("codex", "systemMessage") => Some("_carried_context"),
            ("codex", "additionalContext") => Some("_carried_context_systemMessage"),
            _ => None,
        };
        let vars = other_channel.map_or_else(
            || json!({}),
            |key| json!({ key: [["fixture", "other channel queue"]] }),
        );
        hub.variables(session, &vars)?;
        let pass = Recorder::new(|| carrying(staging(), two_pages()));
        let receipts = Receipts::new(prepared);
        let execution = binding(
            &hub,
            Parts {
                codex: Some(codex_port(&Built::default())),
                ..with_receipts(&pass, &receipts)
            },
        );
        let delivery = if source == "agy" {
            Delivery::claude(
                hook,
                EpochScope::Local,
                json!({
                    "conversationId": EXTERNAL,
                    "workspacePaths": [hub.project_dir],
                    "machine_id": HUB,
                }),
            )
            .source(source)
            .header(session)
            .envelope(ENVELOPE)
        } else {
            bound(source, hook, session, &hub.project_dir)
        };
        let outcome = run(&execution, &delivery)?;
        let asks = receipts.seen();
        let staged = asks
            .first()
            .and_then(|ask| ask.staged_effects["session_variables"].get(variable.as_ref()));
        let rendered = outcome.ok().map(|outcome| json!(outcome.response));
        let delivered = rendered.as_ref().and_then(|response| match channel {
            "additionalContext" => response["hookSpecificOutput"][channel].as_str(),
            "injectSteps" => response[channel][0]["ephemeralMessage"].as_str(),
            _ => response[channel].as_str(),
        });
        let queued = staged.and_then(Value::as_array);
        let line_count = |text: &str| {
            text.lines()
                .filter(|line| *line == "synthetic context line")
                .count()
        };
        let delivered_lines = delivered.map_or(0, line_count);
        let queued_lines = queued
            .into_iter()
            .flatten()
            .map(|row| row.get(1).and_then(Value::as_str).map_or(0, line_count))
            .sum::<usize>();
        let receipted = rendered.as_ref().is_some_and(|response| {
            response.get("_gobby_delivery_receipt") == Some(&prepared_receipt())
        });
        // Codex prepends its first-prompt identity block. That block can fill the first
        // delivery, leaving the fresh context behind the continuation notice.
        let first_page = delivered_lines > 0
            || (source == "codex"
                && hook == "UserPromptSubmit"
                && delivered.is_some_and(|text| text.contains(session)));
        if !receipted
            || !first_page
            || queued_lines == 0
            || delivered_lines + queued_lines != two_pages().lines().count()
            || delivered.is_some_and(|text| {
                text.contains("other session queue") || text.contains("other channel queue")
            })
            || other_channel.is_some_and(|key| {
                asks.first()
                    .is_some_and(|ask| ask.staged_effects["session_variables"].get(key).is_some())
            })
            || asks.len() != 1
            || asks.first().is_none_or(|ask| ask.session_id != session)
        {
            failures.push((
                source,
                hook,
                receipted,
                delivered_lines,
                queued_lines,
                asks.len(),
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "context and receipt remainder (source, hook, receipted, delivered, queued, preparations): {failures:?}"
    );
    Ok(())
}

/// Python's context paging corpus drains older text before fresh text, in order, with each
/// rendered page below the limit. The native hub makes the queue visible at acknowledgment.
#[test]
fn acknowledging_a_context_page_drains_the_queue_once() -> Result<()> {
    use gobby_core::write_fence::WriteFence;
    use gobby_daemon::hook_receipt_ack::{HubReceiptAck, ReceiptAck, ReceiptAckOutcome};

    const FENCE: &str = "carried-context-fixture";
    const VARIABLE: &str = "_carried_context";
    const QUEUED: &str = "ordered line queued";
    fn fresh() -> String {
        (0..240)
            .map(|index| format!("ordered line {index:03} {}", "x".repeat(72)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.variables(SESSION, &json!({ VARIABLE: [["older", QUEUED]] }))?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 2, 'synthetic')",
        &[&FENCE],
    )?;
    let fenced_pool = |epoch| -> Result<Arc<Pool>> {
        Ok(Arc::new(
            Pool::build(
                hub.database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-carried-context-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?
            .with_fence(WriteFence::new(FENCE, epoch)),
        ))
    };
    let ack = HubReceiptAck::new(fenced_pool(2)?);
    let superseded = HubReceiptAck::new(fenced_pool(1)?);
    let revoked = fenced_pool(2)?;
    revoked.revoke_fence();
    let revoked = HubReceiptAck::new(revoked);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let hub_id = uuid(HUB)?;
    let mut queue = || -> Result<Value> {
        let row = admin.query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?;
        let vars: Value = row.try_get(0)?;
        Ok(vars[VARIABLE].clone())
    };

    let mut lines = Vec::new();
    let mut first_receipt = None;
    for page in 0..8 {
        let reply: Reply = if page == 0 {
            || carrying(allow(), fresh())
        } else {
            allow
        };
        let pass = Recorder::new(reply);
        let execution = binding(
            &hub,
            Parts {
                receipts: Some(receipt_store(Arc::clone(&hub.pool)).0),
                ..Parts::with(&pass)
            },
        );
        let envelope = format!("n-1767225600000-context-page-{page}");
        let delivery =
            bound("claude", "pre-tool-use", SESSION, &hub.project_dir).envelope(&envelope);
        let before = queue()?;
        let response = run(&execution, &delivery)?
            .map_err(|error| anyhow::anyhow!("page {page} did not render: {error:?}"))?
            .response;
        let text = response["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .context("a rendered context page")?;
        ensure!(text.len() <= ADDITIONAL_CONTEXT_LIMIT, "page {page} fits");
        lines.extend(
            text.lines()
                .filter(|line| line.starts_with("ordered line "))
                .map(str::to_owned),
        );
        assert_eq!(queue()?, before, "preparation leaves the queue untouched");

        let receipt = &response["_gobby_delivery_receipt"];
        let id = uuid(
            receipt["receipt_id"]
                .as_str()
                .context("a prepared receipt")?,
        )?;
        let generation = i32::try_from(
            receipt["delivery_generation"]
                .as_i64()
                .context("receipt generation")?,
        )?;
        if page == 0 {
            let refusal = runtime.block_on(ack.acknowledge(hub_id, id, generation + 1, &envelope));
            ensure!(
                matches!(refusal, ReceiptAckOutcome::Unknown),
                "an unissued receipt generation cannot commit: {refusal:?}"
            );
            assert_eq!(queue()?, before, "refused acknowledgment loses nothing");
            for (label, stale) in [("superseded", &superseded), ("revoked", &revoked)] {
                let refusal =
                    runtime.block_on(stale.acknowledge(hub_id, id, generation, &envelope));
                ensure!(
                    matches!(refusal, ReceiptAckOutcome::Failed),
                    "{label} authority cannot commit: {refusal:?}"
                );
                assert_eq!(queue()?, before, "{label} authority writes nothing");
            }
        }
        let outcome = runtime.block_on(ack.acknowledge(hub_id, id, generation, &envelope));
        ensure!(
            matches!(outcome, ReceiptAckOutcome::Committed { .. }),
            "page {page} commits: {outcome:?}"
        );
        if page == 0 {
            first_receipt = Some((id, generation, envelope));
            let remainder = queue()?;
            ensure!(remainder.is_array(), "page one leaves a remainder");
            let receipts = Receipts::new(prepared);
            let pass = Recorder::new(allow);
            let replay = binding(&hub, with_receipts(&pass, &receipts));
            let mut admitted = delivery.admitted();
            admitted.replayed = true;
            let _ = runtime.block_on(replay.execute(admitted));
            ensure!(
                receipts.seen().iter().all(|ask| {
                    ask.staged_effects["session_variables"]
                        .get(VARIABLE)
                        .is_none()
                }),
                "replay does not stage a change to the queue"
            );
            assert_eq!(queue()?, remainder, "replay leaves the remainder intact");
        }
        if queue()?.is_null() {
            break;
        }
    }

    assert_eq!(lines.join("\n"), format!("{QUEUED}\n{}", fresh()));
    assert_eq!(queue()?, Value::Null, "the queue drains");
    let (id, generation, envelope) = first_receipt.context("the first receipt")?;
    let outcome = runtime.block_on(ack.acknowledge(hub_id, id, generation, &envelope));
    ensure!(
        matches!(outcome, ReceiptAckOutcome::Committed { .. }),
        "first receipt acknowledgment is idempotent"
    );
    assert_eq!(
        queue()?,
        Value::Null,
        "duplicate acknowledgment cannot restore the first remainder"
    );
    Ok(())
}

/// degradation.py:168-221: a bound Grok or Droid delivery whose remainder a receipt can carry
/// pages its context through the session's carried queue, named for the hook's channel. The
/// queue ships first and page 1 renders; the remainder is staged with the pass's effects on
/// the one receipt, and a drained queue stages null. A refused Grok tool call carries no
/// context, so its queue stays untouched. Only the bound session's own queue is read: another
/// session's, in another project, never ships.
#[test]
fn grok_and_droid_page_context_through_the_session_queue() -> Result<()> {
    const OTHER_DROID: &str = "55555555-6666-4777-8888-999999999999";
    let denial: Reply = || carrying(staging_deny(), two_pages());
    let allowed: Reply = || carrying(staging(), two_pages());
    let fits: Reply = || carrying(staging(), "short synthetic context".to_owned());

    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "grok", PROJECT)?;
    hub.session(DROID_SESSION, EXTERNAL, HUB, "droid", PROJECT)?;
    hub.session(
        OTHER_DROID,
        "droid-external-other",
        HUB,
        "droid",
        NODE_PROJECT,
    )?;
    let grok_tool = ("grok", "pre_tool_use", SESSION, true);
    let droid_tool = ("droid", "PreToolUse", DROID_SESSION, true);
    let droid_prompt = ("droid", "UserPromptSubmit", DROID_SESSION, false);
    let (grok, droid, other) = (Some(SESSION), Some(DROID_SESSION), Some(OTHER_DROID));

    let mut wrong = Vec::new();
    // `holder` is the session whose stored queue holds the queued row.
    for (name, (source, hook_type, session, tool), holder, reply) in [
        ("grok tool allow", grok_tool, None, allowed),
        ("grok tool allow queued", grok_tool, grok, allowed),
        ("grok tool deny queued", grok_tool, grok, denial),
        ("droid tool deny", droid_tool, None, denial),
        ("droid tool deny queued", droid_tool, droid, denial),
        ("droid tool deny other's queue", droid_tool, other, denial),
        ("droid prompt allow", droid_prompt, None, allowed),
        ("droid prompt deny queued", droid_prompt, droid, denial),
        ("droid prompt drained", droid_prompt, droid, fits),
    ] {
        let variable = queue_variable(source, hook_type)?;
        hub.variables(session, &json!({}))?;
        if let Some(holder) = holder {
            hub.variables(holder, &json!({ variable: queued_rows() }))?;
        }
        let pending = if holder == Some(session) {
            queued()
        } else {
            Vec::new()
        };
        let pass = Recorder::new(reply);
        let receipts = Receipts::new(prepared);
        let delivery = bound(source, hook_type, session, &hub.project_dir);
        let outcome = run(&binding(&hub, with_receipts(&pass, &receipts)), &delivery)?;

        // An allowed Droid prompt is the session's first context-building hook, so its answer
        // also renders the identity block (event_enrichment.py:108-118); a denied one carries
        // no context. An allowed Grok tool call's fresh context is one turn-context component
        // over the 8,192-byte cap (grok_pending_context.py:50; paging.rs:14), as every two-page
        // context is, so it is dropped at queue time (grok_pending_context.py:424-430;
        // paging.rs:106-107): only the queued row, if any, ships.
        let first = (!tool && !name.contains("deny")).then_some(session);
        let shipped: Reply = if source == "grok" && !name.contains("deny") {
            staging
        } else {
            reply
        };
        let (mut response, staged) = paged_as(source, hook_type, shipped, pending, first)?;
        response.insert("_gobby_delivery_receipt".to_owned(), prepared_receipt());
        let observed = (outcome, receipts.seen());
        let expected = (
            Ok(AdapterOutcome {
                response,
                evaluated: tool,
                credential: None,
                hold: None,
                notice: None,
            }),
            vec![asked(session, ENVELOPE, staged, tool)],
        );
        if observed != expected {
            wrong.push((name, observed, expected));
        }
    }
    assert!(wrong.is_empty(), "(row, observed, expected): {wrong:#?}");
    Ok(())
}

/// A delivery with no carrier for its remainder reads no queue (lead ruling on #26870): with
/// no receipt store here, the queued row stays queued and the fresh context renders alone. An
/// unbound delivery is pinned in `a_denial_stands_when_its_context_cannot_be_carried`. A queue
/// that cannot be read keeps the denial without its context and stages nothing
/// (degradation.py:197-200).
#[test]
fn a_queue_without_a_carrier_or_a_read_ships_nothing_queued() -> Result<()> {
    let denial: Reply = || carrying(staging_deny(), two_pages());
    let fits: Reply = || carrying(staging(), "short synthetic context".to_owned());
    let hub = Hub::new(Some(HUB))?;
    hub.session(DROID_SESSION, EXTERNAL, HUB, "droid", PROJECT)?;
    let variable = queue_variable("droid", "UserPromptSubmit")?;
    hub.variables(DROID_SESSION, &json!({ variable: queued_rows() }))?;
    let delivery = bound("droid", "UserPromptSubmit", DROID_SESSION, &hub.project_dir);

    let uncarried = run(&binding(&hub, Parts::with(&Recorder::new(fits))), &delivery)?;
    let (alone, _) = paged("droid", "UserPromptSubmit", fits, Vec::new())?;
    // The session's first prompt also carries its identity block (event_enrichment.py:108-118).
    let mut alone = json!(alone);
    alone["hookSpecificOutput"]["additionalContext"] = json!(format!(
        "short synthetic context\n\n{}",
        identity(DROID_SESSION, EXTERNAL)
    ));

    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.batch_execute("ALTER TABLE session_variables RENAME TO session_variables_unreadable;")?;
    let receipts = Receipts::new(prepared);
    let unread = run(
        &binding(&hub, with_receipts(&Recorder::new(denial), &receipts)),
        &delivery,
    )?;
    let mut bare = json!({"continue": true, "decision": "block", "reason": DENY_REASON});
    bare["_gobby_delivery_receipt"] = prepared_receipt();

    assert_eq!(
        (
            uncarried.map(|outcome| json!(outcome.response)),
            unread.map(|outcome| json!(outcome.response)),
            receipts.seen(),
        ),
        (
            Ok(alone),
            Ok(bare),
            vec![asked(
                DROID_SESSION,
                ENVELOPE,
                json!(StagedEffects::default()),
                false,
            )],
        ),
    );
    Ok(())
}

/// Claude's rendering of `response` with the `prepared` receipt attached
/// (receipt_redelivery.py:149-153).
fn with_receipt(response: HookResponse) -> Map<String, Value> {
    let mut rendered = claude_render(response);
    rendered.insert("_gobby_delivery_receipt".to_owned(), prepared_receipt());
    rendered
}

/// One preparation the door asks of the receipt store from the hub.
fn asked(session_id: &str, envelope_id: &str, staged: Value, skip_empty: bool) -> Prepared {
    Prepared {
        scope: EpochScope::Local,
        session_id: session_id.to_owned(),
        envelope_id: envelope_id.to_owned(),
        agy_turn_budget: None,
        staged_effects: staged,
        skip_empty_receipt: skip_empty,
    }
}

/// hooks.py:281-300 and receipt_redelivery.py:102-154: a bound decision's staged effects go to
/// the receipt store under the admitted envelope, and the prepared receipt rides the rendered
/// response.
#[test]
fn a_bound_decision_with_staged_effects_carries_its_receipt() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(staging);
    let receipts = Receipts::new(prepared);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .envelope(ENVELOPE);
    let outcome = run(&binding(&hub, with_receipts(&pass, &receipts)), &delivery)?;
    assert_eq!(
        (outcome, receipts.seen()),
        (
            Ok(AdapterOutcome {
                response: with_receipt(HookResponse::default()),
                evaluated: true,
                credential: None,
                hold: None,
                notice: None,
            }),
            vec![asked(
                SESSION,
                ENVELOPE,
                serde_json::to_value(staged())?,
                true,
            )],
        )
    );
    Ok(())
}

#[test]
fn receipt_contains_only_step_notices_emitted_by_the_adapter() -> Result<()> {
    const EMITTED: Uuid = Uuid::from_u128(40);
    const OMITTED: Uuid = Uuid::from_u128(41);
    const NOTICE: &str = "Fixture step transition";

    fn notice(decision: HookDecision) -> DriverOutcome {
        let mut response = HookResponse {
            decision,
            ..Default::default()
        };
        response.add_context(
            [(format!("step_transition:{EMITTED}"), NOTICE.into())],
            true,
        );
        let mut outcome = decided(response);
        outcome.staged_effects = StagedEffects {
            session_id: Some(json!(SESSION)),
            step_transition_notice_ids: vec![EMITTED, OMITTED],
            ..Default::default()
        };
        outcome
    }

    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "grok", PROJECT)?;
    let mut input = hub_tool_call(&hub.project_dir);
    input["hook_event_name"] = json!("pre_tool_use");
    let delivery = Delivery::claude("pre_tool_use", EpochScope::Local, input)
        .source("grok")
        .header(SESSION)
        .envelope(ENVELOPE);
    let allow: Reply = || Ok(notice(HookDecision::Allow));
    let deny: Reply = || Ok(notice(HookDecision::Deny));
    for (reply, expected_context, expected_ids) in [
        (allow, Some(NOTICE), json!([EMITTED])),
        (deny, None, Value::Null),
    ] {
        let pass = Recorder::new(reply);
        let receipts = Receipts::new(prepared);
        let outcome = run(&binding(&hub, with_receipts(&pass, &receipts)), &delivery)?
            .expect("render a native decision");
        assert_eq!(
            outcome
                .response
                .get("hookSpecificOutput")
                .and_then(|output| output.get("additionalContext"))
                .and_then(Value::as_str),
            expected_context,
        );
        let seen = receipts.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].staged_effects["step_transition_notice_ids"],
            expected_ids
        );
    }
    Ok(())
}

const CLAUDE_CASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/adapters/cases/claude.json"
));
const CODEX_CASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/adapters/cases/codex.json"
));
const DROID_CASES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/adapters/cases/droid.json"
));

/// The case Python recorded as `id` in the adapter corpus `cases`.
fn recorded_adapter_case(cases: &str, id: &str) -> Result<Value> {
    let corpus: Value = serde_json::from_str(cases)?;
    corpus["cases"]
        .as_array()
        .and_then(|cases| cases.iter().find(|case| case["id"] == id))
        .cloned()
        .with_context(|| format!("no recorded case {id}"))
}

/// An allowing pass whose response is the one recorded as `id`.
fn recorded_pass(cases: &str, id: &str) -> Result<DriverOutcome> {
    let mut recorded = recorded_adapter_case(cases, id)?["response"]
        .as_object()
        .cloned()
        .context("a recorded response")?;
    let mut text = |field: &str| -> Result<Option<String>> {
        let value = recorded.remove(field).context(field.to_owned())?;
        Ok(Some(serde_json::from_value(value)?))
    };
    let decision = text("decision")?;
    ensure!(decision.as_deref() == Some("allow"), "{id}: {decision:?}");
    let mut response = HookResponse {
        decision: HookDecision::Allow,
        context: text("context")?,
        system_message: text("system_message")?,
        reason: text("reason")?,
        ..HookResponse::default()
    };
    let metadata = recorded.remove("metadata").context("metadata")?;
    response.metadata = serde_json::from_value(metadata)?;
    ensure!(recorded.is_empty(), "{id} also records {recorded:?}");
    Ok(decided(response))
}

/// The door renders a prompt's context exactly as Python recorded it for each CLI.
#[test]
fn a_prompt_context_is_rendered_as_python_recorded_it() -> Result<()> {
    const CODEX_SESSION: &str = "22222222-3333-4444-8555-666666666666";
    const CLAUDE_CASE: &str = "claude-out-user-prompt-submit";
    const CODEX_CASE: &str = "codex-out-UserPromptSubmit";
    const DROID_CASE: &str = "droid-out-UserPromptSubmit";
    let claude: Reply =
        || recorded_pass(CLAUDE_CASES, CLAUDE_CASE).map_err(|_| DriverError::InputUnavailable);
    let codex: Reply =
        || recorded_pass(CODEX_CASES, CODEX_CASE).map_err(|_| DriverError::InputUnavailable);
    let droid: Reply =
        || recorded_pass(DROID_CASES, DROID_CASE).map_err(|_| DriverError::InputUnavailable);

    let hub = Hub::new(Some(HUB))?;
    let mut wrong = Vec::new();
    for (source, hook_type, session, cases, id, reply) in [
        (
            "claude",
            "user-prompt-submit",
            SESSION,
            CLAUDE_CASES,
            CLAUDE_CASE,
            claude,
        ),
        (
            "codex",
            "UserPromptSubmit",
            CODEX_SESSION,
            CODEX_CASES,
            CODEX_CASE,
            codex,
        ),
        (
            "droid",
            "UserPromptSubmit",
            DROID_SESSION,
            DROID_CASES,
            DROID_CASE,
            droid,
        ),
    ] {
        recorded_pass(cases, id)?;
        let mut want = recorded_adapter_case(cases, id)?["expect"]["output"].take();
        // The recording is Python's adapter output for a handler response; fed here as the rule
        // pass's answer, the full pipeline applies. An allowed rule's system message is dropped
        // (rule_evaluator.py:31-41), so it leaves the output, including where Codex had merged it
        // ahead of the context. The session's first prompt carries its identity block
        // (event_enrichment.py:108-118): after the context for Claude and Droid (adapters/
        // base.py:56-80), and before it for Codex (codex_impl/hooks_adapter.py:704-720).
        if let Some(output) = want.as_object_mut() {
            output.remove("systemMessage");
        }
        let recorded = want["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .and_then(|text| text.rsplit("\n\n").next())
            .context("recorded context")?
            .to_owned();
        let shown = identity(session, EXTERNAL);
        want["hookSpecificOutput"]["additionalContext"] = json!(match source {
            "codex" => format!("{shown}\n\n{recorded}"),
            _ => format!("{recorded}\n\n{shown}"),
        });
        hub.session(session, EXTERNAL, HUB, source, PROJECT)?;
        let delivery = Delivery::claude(
            hook_type,
            EpochScope::Local,
            json!({
                "session_id": EXTERNAL,
                "cwd": hub.project_dir,
                "machine_id": HUB,
                "hook_event_name": "UserPromptSubmit",
                "prompt": "hello",
            }),
        )
        .source(source)
        .header(session);
        let parts = Parts {
            codex: Some(codex_port(&Built::default())),
            ..Parts::with(&Recorder::new(reply))
        };
        let observed = run(&binding(&hub, parts), &delivery)?
            .map(|outcome| (json!(outcome.response), outcome.evaluated));
        let expected = Ok((want, false));
        if observed != expected {
            wrong.push((id, observed, expected));
        }
    }
    assert!(wrong.is_empty(), "(case, observed, expected): {wrong:#?}");
    Ok(())
}

/// hooks.py:263 and :281: a delivery with neither an envelope id nor a live decision id has no
/// delivery id, so the store is never asked and the decision renders without a receipt.
#[test]
fn a_delivery_without_an_envelope_id_prepares_no_receipt() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(staging);
    let receipts = Receipts::new(prepared);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    let outcome = run(&binding(&hub, with_receipts(&pass, &receipts)), &delivery)?;
    assert_eq!(
        (outcome, receipts.seen()),
        (
            Ok(AdapterOutcome {
                response: claude_render(HookResponse::default()),
                evaluated: true,
                credential: None,
                hold: None,
                notice: None,
            }),
            Vec::new(),
        )
    );
    Ok(())
}

/// receipt_redelivery.py:138-144: a store failure leaves the deny standing, rendered without a
/// receipt.
#[test]
fn a_receipt_store_error_still_renders_the_decision() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(staging_deny);
    let receipts = Receipts::new(receipt_store_down);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .envelope(ENVELOPE);
    let outcome = run(&binding(&hub, with_receipts(&pass, &receipts)), &delivery)?;
    assert_eq!(
        (outcome, receipts.seen().len()),
        (
            Ok(AdapterOutcome {
                response: rendered_deny(),
                evaluated: true,
                credential: None,
                hold: None,
                notice: None,
            }),
            1,
        )
    );
    Ok(())
}

/// receipt_redelivery.py:113-114: with no receipt store bound, a deny with staged effects
/// renders as the deny without a receipt. Renamed from
/// `staged_receipt_effects_fail_until_the_receipt_store_binds`, which expected a failure.
#[test]
fn staged_receipt_effects_render_without_a_receipt_while_no_store_is_bound() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(staging_deny);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .envelope(ENVELOPE);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(
        outcome,
        Ok(AdapterOutcome {
            response: rendered_deny(),
            evaluated: true,
            credential: None,
            hold: None,
            notice: None,
        })
    );
    Ok(())
}

/// The header and a payload hint name a session row this delivery does not own. The store
/// picks receipts by session id alone, so it is never asked, and the deny still renders. A
/// departure from receipt_redelivery.py:35-60, which takes either id. Renamed from
/// `an_unbound_session_takes_the_receipt_session_from_the_header`.
#[test]
fn an_unbound_session_prepares_no_receipt() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, "claude-external-other", HUB, "claude", PROJECT)?;
    let pass = Recorder::new(staging_deny);
    let receipts = Receipts::new(prepared);
    let mut input = hub_tool_call(&hub.project_dir);
    input["conversation_id"] = json!(SESSION);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, input)
        .header(SESSION)
        .envelope(ENVELOPE);
    let outcome = run(&binding(&hub, with_receipts(&pass, &receipts)), &delivery)?;
    assert_eq!(
        (outcome, receipts.seen()),
        (
            Ok(AdapterOutcome {
                response: rendered_deny(),
                evaluated: false,
                credential: None,
                hold: None,
                notice: None,
            }),
            Vec::new(),
        )
    );
    Ok(())
}

/// hooks.py:263 and :281-288: the validated live decision id, as `live-<id>`, is the receipt's
/// envelope id ahead of the envelope header.
#[test]
fn a_live_decision_asks_for_its_receipt_under_the_live_id() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(staging);
    let receipts = Receipts::new(prepared);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .envelope(ENVELOPE)
    .live(LIVE);
    let outcome = run(&binding(&hub, with_receipts(&pass, &receipts)), &delivery)?;
    assert_eq!(
        (outcome, receipts.seen()),
        (
            Ok(AdapterOutcome {
                response: with_receipt(HookResponse::default()),
                evaluated: true,
                credential: None,
                hold: None,
                notice: None,
            }),
            vec![asked(
                SESSION,
                &format!("live-{LIVE}"),
                serde_json::to_value(staged())?,
                true,
            )],
        )
    );
    Ok(())
}

/// The whole path of one live decision: an HTTP request with a live id and no envelope id
/// passes the front door's authentication and admission, and the hub's own store keeps its
/// receipt under `live-<id>`.
#[test]
fn a_live_only_request_stores_its_receipt_under_the_live_id() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let execution = binding(
        &hub,
        Parts {
            receipts: Some(Arc::new(HubReceiptPreparation::new(
                Arc::clone(&hub.pool),
                Arc::new(chrono::Utc::now),
            ))),
            ..Parts::with(&Recorder::new(staging))
        },
    );
    let home = Home::new(Some(HUB));
    let door = scripted_door(&home.path, Arc::new(execution), json!({}));
    let body = delivery("claude", "pre-tool-use", hub_tool_call(&hub.project_dir));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let peer: SocketAddr = PEER.parse()?;
    let answer = runtime.block_on(async {
        observe(
            door.handle(live_post(LIVE, &body, SESSION), peer, false)
                .await,
        )
        .await
    });

    let envelope_id = format!("live-{LIVE}");
    let receipt_id = &answer["body"]["_gobby_delivery_receipt"]["receipt_id"];
    let mut rendered = claude_render(HookResponse::default());
    rendered.insert(
        "_gobby_delivery_receipt".to_owned(),
        json!({
            "receipt_id": receipt_id,
            "original_envelope_id": envelope_id,
            "delivery_generation": 1,
        }),
    );
    assert_eq!(answer, json!({"status": 200, "body": rendered}));

    let stored = connect_readwrite_without_grant(hub.database.url())?
        .query(
            "SELECT to_jsonb(receipt)::text FROM (
                 SELECT receipt_id, original_envelope_id, current_envelope_id, session_id,
                        delivery_generation, state, staged_payload
                 FROM hook_receipt_effects
             ) receipt",
            &[],
        )?
        .iter()
        .map(|row| -> Result<Value> { Ok(serde_json::from_str(row.try_get(0)?)?) })
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(
        stored,
        vec![json!({
            "receipt_id": receipt_id,
            "original_envelope_id": envelope_id,
            "current_envelope_id": envelope_id,
            "session_id": SESSION,
            "delivery_generation": 1,
            "state": "prepared",
            "staged_payload": staged(),
        })]
    );
    Ok(())
}

/// The production receipt store is the hub's own: a bound session's delivery under an
/// envelope id leaves one prepared receipt in `hook_receipt_effects`, carrying its staged
/// effects.
#[test]
fn the_production_receipt_store_keeps_a_bound_delivery_receipt() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let execution = binding(
        &hub,
        Parts {
            receipts: Some(receipt_store(Arc::clone(&hub.pool)).0),
            ..Parts::with(&Recorder::new(staging))
        },
    );
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .envelope(ENVELOPE);
    let outcome = run(&execution, &delivery)?;

    let stored = connect_readwrite_without_grant(hub.database.url())?
        .query(
            "SELECT to_jsonb(receipt)::text FROM (
                 SELECT original_envelope_id, current_envelope_id, session_id,
                        delivery_generation, state, staged_payload
                 FROM hook_receipt_effects
             ) receipt",
            &[],
        )?
        .iter()
        .map(|row| -> Result<Value> { Ok(serde_json::from_str(row.try_get(0)?)?) })
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(
        (outcome.map(|outcome| outcome.evaluated), stored),
        (
            Ok(true),
            vec![json!({
                "original_envelope_id": ENVELOPE,
                "current_envelope_id": ENVELOPE,
                "session_id": SESSION,
                "delivery_generation": 1,
                "state": "prepared",
                "staged_payload": staged(),
            })],
        )
    );
    Ok(())
}

/// hooks.py:261: the envelope header is stripped before it becomes the receipt's envelope id.
#[test]
fn a_padded_envelope_header_asks_under_the_stripped_id() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(staging);
    let receipts = Receipts::new(prepared);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .envelope(&format!(" {ENVELOPE} "));
    let outcome = run(&binding(&hub, with_receipts(&pass, &receipts)), &delivery)?;
    assert_eq!(
        (outcome, receipts.seen()),
        (
            Ok(AdapterOutcome {
                response: with_receipt(HookResponse::default()),
                evaluated: true,
                credential: None,
                hold: None,
                notice: None,
            }),
            vec![asked(
                SESSION,
                ENVELOPE,
                serde_json::to_value(staged())?,
                true,
            )],
        )
    );
    Ok(())
}

/// hooks.py:299 and :394: a tool decision asks the store to skip an empty receipt; any other
/// hook asks for one even with nothing staged.
#[test]
fn an_empty_decision_asks_to_skip_and_an_empty_non_decision_does_not() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let receipts = Receipts::new(no_receipt);
    let execution = binding(&hub, with_receipts(&pass, &receipts));
    let prompt = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "hello",
    });
    let prompt_envelope = "n-1767225600000-door-prompt";
    let non_decision = run(
        &execution,
        &Delivery::claude("user-prompt-submit", EpochScope::Local, prompt)
            .header(SESSION)
            .envelope(prompt_envelope),
    )?;
    let decision = run(
        &execution,
        &Delivery::claude(
            "pre-tool-use",
            EpochScope::Local,
            hub_tool_call(&hub.project_dir),
        )
        .header(SESSION)
        .envelope(ENVELOPE),
    )?;
    assert_eq!(
        (non_decision.is_ok(), decision.is_ok(), receipts.seen()),
        (
            true,
            true,
            vec![
                asked(SESSION, prompt_envelope, json!({}), false),
                asked(SESSION, ENVELOPE, json!({}), true),
            ],
        )
    );
    Ok(())
}

#[test]
fn the_pass_holds_the_deliverys_admission() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::releasing(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    // Registered on the miss (session_lookup.py:69-83, :669-680; hook_manager.py:759-760).
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(true));
    // The door's driver hands the pass a held admission (rule_driver.rs:163, :189-191), so the
    // pass releases nothing; the worker frees the session seat when its handler ends (gingress
    // execute.rs:728-758).
    assert_eq!(delivery.released.load(Ordering::SeqCst), 0);
    Ok(())
}

/// A node tool call that needs a checkout read fails closed while the node transport is
/// unbound (S4-HOOKS). It names no conversation, so there is nothing to claim.
#[test]
fn a_node_tool_call_fails_closed_on_the_unbound_checkout() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let input = json!({
        "cwd": "/srv/node-app",
        "machine_id": NODE,
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": "bash ./deploy.sh"},
    });
    let delivery = Delivery::claude("pre-tool-use", node()?, input);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    let response = claude_render(HookResponse {
        decision: HookDecision::Deny,
        reason: Some(
            "Gobby could not read the checkout of this shell command, so the call was blocked. \
             Trying again may help."
                .to_owned(),
        ),
        ..HookResponse::default()
    });
    let text = json!(response).to_string();
    assert!(gobby_ingress::encodes_denial(&response), "{text}");
    assert!(!text.contains(NODE), "the answer names the machine: {text}");
    assert!(
        !text.contains("CheckoutReadUnavailable"),
        "the answer carries the error: {text}"
    );
    assert_eq!(
        outcome,
        Ok(AdapterOutcome {
            response,
            evaluated: false,
            credential: None,
            hold: None,
            notice: None,
        })
    );
    assert_eq!(pass.seen(), None, "the rule pass ran");
    Ok(())
}

/// Grok and Droid deliveries run the path Claude's do: the pass sees the checked session and
/// the project, and its answer renders in the CLI's own shape. A node's is refused first.
#[test]
fn grok_and_droid_run_the_pass_and_render_its_answer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "grok", PROJECT)?;
    hub.session(DROID_SESSION, EXTERNAL, HUB, "droid", PROJECT)?;
    let proceeds = json!({"continue": true});
    let grok_deny = json!({"continue": true, "decision": "deny", "reason": DENY_REASON});
    let droid_deny = droid_tool_deny();
    let block = json!({"continue": true, "decision": "block", "reason": DENY_REASON});
    let (grok, droid) = (Some(SESSION), Some(DROID_SESSION));
    let grok_tool = ("grok", "pre_tool_use");
    let droid_tool = ("droid", "PreToolUse");
    let (local, remote) = (EpochScope::Local, node()?);
    let (allow, deny): (Reply, Reply) = (allow, deny);

    let mut wrong = Vec::new();
    for (name, (source, hook_type), scope, session, reply, want) in [
        ("grok allow", grok_tool, local, grok, allow, &proceeds),
        ("grok deny", grok_tool, local, grok, deny, &grok_deny),
        (
            "grok deny unbound",
            grok_tool,
            local,
            None,
            deny,
            &grok_deny,
        ),
        ("grok stop", ("grok", "stop"), local, grok, deny, &block),
        ("grok node", grok_tool, remote, None, deny, &grok_deny),
        ("droid allow", droid_tool, local, droid, allow, &proceeds),
        ("droid deny", droid_tool, local, droid, deny, &droid_deny),
        (
            "droid deny unbound",
            droid_tool,
            local,
            None,
            deny,
            &droid_deny,
        ),
        ("droid stop", ("droid", "Stop"), local, droid, deny, &block),
        ("droid node", droid_tool, remote, None, deny, &droid_deny),
    ] {
        let (cwd, machine) = if scope == EpochScope::Local {
            (hub.project_dir.as_str(), HUB)
        } else {
            ("/srv/node-app", NODE)
        };
        let mut input = hub_tool_call(cwd);
        input["hook_event_name"] = json!(hook_type);
        input["machine_id"] = json!(machine);
        let mut delivery = Delivery::claude(hook_type, scope, input);
        delivery.source = source;
        delivery.header = session.map(str::to_owned);
        let pass = Recorder::new(reply);
        let answer = run(&binding(&hub, Parts::with(&pass)), &delivery)?
            .map(|outcome| (json!(outcome.response), outcome.evaluated));
        let observed = (
            answer,
            pass.seen().map(|seen| (seen.session_id, seen.project)),
        );
        let decides = !hook_type.eq_ignore_ascii_case("stop");
        // A local call without a header reaches its source's row by the body's external id
        // (session_lookup.py:602).
        let session = session.or(match source {
            "grok" => grok,
            _ => droid,
        });
        let expected = if scope == EpochScope::Local {
            (
                Ok((want.clone(), decides && session.is_some())),
                Some((
                    session.map(uuid).transpose()?,
                    PassProject::Project(uuid(PROJECT)?),
                )),
            )
        } else {
            (unverified(), None)
        };
        if observed != expected {
            wrong.push((name, observed, expected));
        }
    }
    assert!(wrong.is_empty(), "(row, observed, expected): {wrong:#?}");
    Ok(())
}

/// Droid's answer to a denied tool call.
fn droid_tool_deny() -> Value {
    json!({
        "continue": true,
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": DENY_REASON,
        },
    })
}

/// One warning reports the count of delivery keys without logging any keys or values.
#[test]
fn a_droid_session_start_without_a_session_id_warns_with_key_count_only() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let binding = binding(&hub, Parts::with(&Recorder::new(allow)));
    let mut unnamed = Delivery::claude(
        "SessionStart",
        EpochScope::Local,
        json!({"source": "synthetic-value", "machine_id": HUB, "cwd": hub.project_dir}),
    );
    unnamed.source = "droid";
    let mut named = Delivery::claude("SessionStart", EpochScope::Local, unnamed.input.clone());
    named.source = "droid";
    named.input["session_id"] = json!(EXTERNAL);

    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let outcomes = tracing::subscriber::with_default(subscriber, || {
        [run(&binding, &unnamed), run(&binding, &named)]
    });
    for outcome in outcomes {
        let outcome = outcome?;
        assert!(outcome.is_ok(), "{outcome:?}");
    }
    let warned: Vec<String> = logs
        .lines()
        .into_iter()
        .filter(|line| line.contains("Droid SessionStart missing session id"))
        .collect();
    let [line] = warned.as_slice() else {
        anyhow::bail!("expected one warning: {warned:?}");
    };
    assert!(line.contains("WARN"), "{line}");
    assert!(
        line.ends_with("Droid SessionStart missing session id input_key_count=3"),
        "{line}"
    );
    for value in [
        "cwd",
        "machine_id",
        "source",
        "synthetic-value",
        HUB,
        hub.project_dir.as_str(),
    ] {
        assert!(!line.contains(value), "{line}");
    }
    Ok(())
}

/// AGY deliveries. Every PreInvocation runs a synthesized start pass and then its own, and
/// answers both in one response (src/gobby/adapters/agy.py:127-204).
mod agy {
    use super::*;

    mod redelivery {
        include!("hook_execution/agy_redelivery.rs");
    }

    /// What one rule pass saw. `released` counts the admission's releases when it began.
    #[derive(Debug, PartialEq)]
    struct Pass {
        event: HookEventType,
        synthetic: bool,
        session_id: Option<Uuid>,
        project: PassProject,
        released: usize,
    }

    /// A rule pass that answers a session start with `start` and any other event with
    /// `original`, and frees its admission when it ends, as the native driver does.
    struct Passes {
        seen: Mutex<Vec<Pass>>,
        start: Reply,
        original: Reply,
        released: Arc<AtomicUsize>,
    }

    impl RuleDriver for Passes {
        fn evaluate<'a>(
            &'a self,
            input: DriverInput<'a>,
        ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
            let event = input.event.event_type;
            if let Ok(mut seen) = self.seen.lock() {
                seen.push(Pass {
                    event,
                    synthetic: input
                        .event
                        .metadata
                        .contains_key("_synthetic_session_start"),
                    session_id: input.session_id,
                    project: input.project,
                    released: self.released.load(Ordering::SeqCst),
                });
            }
            input.admission.release();
            let reply = if event == HookEventType::SessionStart {
                (self.start)()
            } else {
                (self.original)()
            };
            Box::pin(async move { reply })
        }

        fn outcome_snapshot(&self) -> OutcomeSnapshot {
            OutcomeSnapshot::new()
        }
    }

    /// The rendered response and whether it is a verdict.
    type Answer = Result<(Value, bool), AdapterExecutionError>;

    /// One delivery's answer, its passes, and its admission's releases at the end.
    type Run = (Answer, Vec<Pass>, usize);

    /// Runs `delivery` with `start` and `original` as its passes' answers.
    fn run_passes(
        hub: &Hub,
        delivery: &Delivery,
        (start, original): (Reply, Reply),
        receipts: Option<Arc<dyn ReceiptPreparation>>,
    ) -> Result<Run> {
        let passes = Arc::new(Passes {
            seen: Mutex::default(),
            start,
            original,
            released: Arc::clone(&delivery.released),
        });
        let parts = Parts {
            receipts,
            ..Parts::with(&passes)
        };
        let answer = run(&binding(hub, parts), delivery)?
            .map(|outcome| (json!(outcome.response), outcome.evaluated));
        let seen = passes
            .seen
            .lock()
            .map(|mut seen| std::mem::take(&mut *seen))
            .unwrap_or_default();
        Ok((answer, seen, delivery.released.load(Ordering::SeqCst)))
    }

    /// A hub that holds the AGY session `EXTERNAL` as `SESSION`.
    fn agy_hub() -> Result<Hub> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
        Ok(hub)
    }

    /// A hub delivery of the bound session in AGY's own payload keys, with `fields` added.
    fn agy(hub: &Hub, hook_type: &'static str, fields: Value) -> Delivery {
        let mut input = json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
        });
        if let (Some(input), Value::Object(fields)) = (input.as_object_mut(), fields) {
            input.extend(fields);
        }
        let mut delivery = Delivery::claude(hook_type, EpochScope::Local, input)
            .header(SESSION)
            .envelope(ENVELOPE);
        delivery.source = "agy";
        delivery
    }

    fn read_call() -> Value {
        json!({"toolCall": {"name": "view_file", "args": {"file_path": "README.md"}}})
    }

    /// A pass of the bound session that begins while the admission is still held.
    fn bound_pass(event: HookEventType, synthetic: bool) -> Result<Pass> {
        Ok(Pass {
            event,
            synthetic,
            session_id: Some(uuid(SESSION)?),
            project: PassProject::Project(uuid(PROJECT)?),
            released: 0,
        })
    }

    /// `response` with the receipt `counted` prepares.
    fn receipted(mut response: Value) -> Value {
        response["_gobby_delivery_receipt"] = json!({
            "receipt_id": "r-door-1",
            "original_envelope_id": ENVELOPE,
            "delivery_generation": 2,
        });
        response
    }

    fn counted(count: u32) -> Result<Option<PreparedReceipt>, DispatchError> {
        Ok(prepared()?.map(|receipt| PreparedReceipt {
            force_continue_count: Some(count),
            ..receipt
        }))
    }

    /// AGY's answer to a denied PostInvocation.
    fn forced() -> Value {
        json!({
            "terminationBehavior": "force_continue",
            "injectSteps": [{"ephemeralMessage": DENY_REASON}],
        })
    }

    /// The same answer without its marker: the turn ends, and the reason is still shown.
    fn unforced() -> Value {
        json!({"injectSteps": [{"ephemeralMessage": DENY_REASON}]})
    }

    /// The failure of an answer whose context needs two pages.
    fn uncarried() -> Answer {
        Err(AdapterExecutionError::Failed {
            message: "additionalContext queue unavailable; parts not carried \
                      labels=['response.context (page 1/2)', 'response.context (page 2/2)']"
                .to_owned(),
        })
    }

    fn turn_context() -> Result<DriverOutcome, DriverError> {
        carrying(allow(), "Turn context.".to_owned())
    }

    /// Every hook but PreInvocation runs one pass and renders AGY's own shape. A node's is
    /// refused before any pass.
    #[test]
    fn a_hook_with_one_dispatch_runs_one_pass_and_renders_its_answer() -> Result<()> {
        use HookEventType::{AfterAgent, AfterTool, BeforeTool, SessionStart, Stop};

        let hub = agy_hub()?;
        let (local, remote) = (EpochScope::Local, node()?);
        let bound = Some(SESSION);
        let nothing = json!({});
        let denied = json!({"decision": "deny", "reason": DENY_REASON});
        let refused = json!({"decision": "continue", "reason": DENY_REASON});
        let shown = json!({"injectSteps": [{"ephemeralMessage": "Turn context."}]});
        // A start's own answer also carries its session banner (agy.py:189-200, :243-244).
        let started = json!({"injectSteps": [
            {"ephemeralMessage": "Turn context."},
            {"userMessage": format!("\nGobby Session ID: {SESSION}")},
        ]});
        let (allow, deny, context): (Reply, Reply, Reply) = (allow, deny, turn_context);

        let mut wrong = Vec::new();
        for (name, hook_type, event, scope, session, reply, want) in [
            (
                "tool allow",
                "PreToolUse",
                BeforeTool,
                local,
                bound,
                allow,
                &nothing,
            ),
            (
                "tool deny",
                "PreToolUse",
                BeforeTool,
                local,
                bound,
                deny,
                &denied,
            ),
            (
                "tool deny unbound",
                "PreToolUse",
                BeforeTool,
                local,
                None,
                deny,
                &denied,
            ),
            (
                "tool deny node",
                "PreToolUse",
                BeforeTool,
                remote,
                None,
                deny,
                &denied,
            ),
            (
                "tool result",
                "PostToolUse",
                AfterTool,
                local,
                bound,
                deny,
                &nothing,
            ),
            ("stop allow", "Stop", Stop, local, bound, allow, &nothing),
            (
                "stop without a receipt",
                "Stop",
                Stop,
                local,
                bound,
                deny,
                &refused,
            ),
            (
                "turn end",
                "PostInvocation",
                AfterAgent,
                local,
                bound,
                context,
                &shown,
            ),
            (
                "session start",
                "SessionStart",
                SessionStart,
                local,
                bound,
                context,
                &started,
            ),
        ] {
            let mut delivery = agy(&hub, hook_type, read_call());
            delivery.rescope(scope);
            delivery.header = session.map(str::to_owned);
            if scope != local {
                delivery.input["workspacePaths"] = json!(["/srv/node-app"]);
                delivery.input["machine_id"] = json!(NODE);
            }
            let observed = run_passes(&hub, &delivery, (reply, reply), None)?;
            // A local hook without a header reaches SESSION by its conversation id
            // (session_lookup.py:602).
            let session = session.or(bound);
            // The door releases nothing on any path, a refusal included: the delivery's owner
            // frees the admission when the handler ends (rule_driver.rs:189-191, gingress
            // execute.rs:641).
            let expected: Run = if scope == local {
                (
                    Ok((want.clone(), event == BeforeTool && session.is_some())),
                    vec![Pass {
                        event,
                        synthetic: false,
                        session_id: session.map(uuid).transpose()?,
                        project: PassProject::Project(uuid(PROJECT)?),
                        released: 0,
                    }],
                    0,
                )
            } else {
                (unverified(), Vec::new(), 0)
            };
            if observed != expected {
                wrong.push((name, observed, expected));
            }
        }
        assert!(wrong.is_empty(), "(row, observed, expected): {wrong:#?}");
        Ok(())
    }

    /// A denied PostInvocation forces another turn only with a counted receipt of at most ten
    /// (receipt_redelivery.py:102-154). Python also keeps the marker on a receipt without a
    /// count; nothing would cap that one, so it is stripped here.
    #[test]
    fn force_continue_needs_a_counted_receipt_within_its_budget() -> Result<()> {
        let hub = agy_hub()?;
        let bound = Some(SESSION);
        let rows: [(_, Option<Prepare>, _, _); 8] = [
            ("first", Some(|| counted(1)), bound, receipted(forced())),
            ("tenth", Some(|| counted(10)), bound, receipted(forced())),
            (
                "eleventh",
                Some(|| counted(11)),
                bound,
                receipted(unforced()),
            ),
            ("uncounted", Some(prepared), bound, receipted(unforced())),
            ("no receipt", Some(no_receipt), bound, unforced()),
            ("store error", Some(receipt_store_down), bound, unforced()),
            ("no store", None, bound, unforced()),
            // No header: the conversation id still reaches SESSION (session_lookup.py:602), so the
            // counted receipt forces as the first row does.
            ("no header", Some(|| counted(1)), None, receipted(forced())),
        ];
        let mut wrong = Vec::new();
        for (name, prepare, session, want) in rows {
            let mut delivery = agy(&hub, "PostInvocation", json!({}));
            delivery.header = session.map(str::to_owned);
            let receipts = prepare.map(Receipts::new);
            let store = receipts
                .clone()
                .map(|store| store as Arc<dyn ReceiptPreparation>);
            let (answer, _, _) = run_passes(&hub, &delivery, (allow, deny), store)?;
            let asks = receipts.map(|receipts| {
                receipts
                    .seen()
                    .into_iter()
                    .map(|mut ask| {
                        let charges = ask.agy_turn_budget.take() == Some(AgyTurnBudget::Continue);
                        (ask, charges)
                    })
                    .collect::<Vec<_>>()
            });
            let expected_asks = prepare.map(|_| {
                session
                    .or(bound)
                    .map(|session| (asked(session, ENVELOPE, json!({}), false), true))
                    .into_iter()
                    .collect::<Vec<_>>()
            });
            let observed = (answer, asks);
            let expected = (Ok((want, false)), expected_asks);
            if observed != expected {
                wrong.push((name, observed, expected));
            }
        }
        assert!(wrong.is_empty(), "(row, observed, expected): {wrong:#?}");
        Ok(())
    }

    /// A refused Stop stands while its count is unknown, as in Python (agy_contract.py:73-80).
    /// A spent turn, a delivery whose charge was already recorded and a replay end the loop.
    #[test]
    fn a_refused_stop_stands_while_its_count_is_unknown() -> Result<()> {
        let hub = agy_hub()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let refused = || json!({"decision": "continue", "reason": DENY_REASON});
        let ended = || json!({});
        let (local, remote) = (EpochScope::Local, node()?);
        let rows: [(_, _, Option<Prepare>, bool, _); 9] = [
            (
                "tenth",
                local,
                Some(|| counted(10)),
                false,
                receipted(refused()),
            ),
            (
                "eleventh",
                local,
                Some(|| counted(11)),
                false,
                receipted(ended()),
            ),
            (
                "already recorded",
                local,
                Some(prepared),
                false,
                receipted(ended()),
            ),
            ("no receipt", local, Some(no_receipt), false, refused()),
            (
                "store error",
                local,
                Some(receipt_store_down),
                false,
                refused(),
            ),
            ("no store", local, None, false, refused()),
            ("remote", remote, None, false, refused()),
            ("replay", local, None, true, ended()),
            ("remote replay", remote, None, true, ended()),
        ];
        let mut wrong = Vec::new();
        for (name, scope, prepare, replay, want) in rows {
            let mut delivery = agy(&hub, "Stop", json!({}));
            if scope != local {
                // A node's hook that names a conversation is refused before its pass.
                delivery.rescope(scope);
                delivery.header = None;
                delivery.input = json!({
                    "workspacePaths": ["/srv/node-app"],
                    "machine_id": NODE,
                });
            }
            let parts = Parts {
                receipts: prepare
                    .map(Receipts::new)
                    .map(|store| store as Arc<dyn ReceiptPreparation>),
                ..Parts::with(&Recorder::new(deny))
            };
            let execution = binding(&hub, parts);
            let outcome = if replay {
                runtime.block_on(execution.replay(delivery.admitted()))
            } else {
                run(&execution, &delivery)?
            };
            let observed = outcome.map(|outcome| json!(outcome.response));
            if observed != Ok(want.clone()) {
                wrong.push((name, observed, want));
            }
        }
        assert!(wrong.is_empty(), "(row, observed, expected): {wrong:#?}");
        Ok(())
    }

    /// While the count is unknown, AGY's own number of the Stop ends the loop. AGY 1.1.24
    /// numbers a turn's Stops from 0 (tests/fixtures/provider_contracts/agy). Each row has
    /// its own binding, as after a restart. A known count decides alone.
    #[test]
    fn a_refused_stop_with_an_unknown_count_ends_at_its_execution_number() -> Result<()> {
        const PASSED: &str = "a refused AGY Stop passed at its execution number";
        const UNREADABLE: &str = "a refused AGY Stop has no readable execution number";
        let hub = agy_hub()?;
        let refused = || json!({"decision": "continue", "reason": DENY_REASON});
        let ended = || json!({});
        let number = |number: i64| json!({"executionNum": number});
        let (local, remote) = (EpochScope::Local, node()?);
        let unknown: Option<Prepare> = Some(no_receipt);
        let down: Option<Prepare> = Some(receipt_store_down);
        let rows: [(_, _, Option<Prepare>, _, _, Option<&str>); 15] = [
            ("0", local, unknown, number(0), refused(), None),
            ("9", local, unknown, number(9), refused(), None),
            ("10", local, unknown, number(10), ended(), Some(PASSED)),
            ("11", local, unknown, number(11), ended(), Some(PASSED)),
            (
                "store error",
                local,
                down,
                number(10),
                ended(),
                Some(PASSED),
            ),
            ("no store", local, None, number(10), ended(), Some(PASSED)),
            ("remote 9", remote, None, number(9), refused(), None),
            ("remote 10", remote, None, number(10), ended(), Some(PASSED)),
            (
                "missing",
                local,
                unknown,
                json!({}),
                refused(),
                Some(UNREADABLE),
            ),
            (
                "text",
                local,
                unknown,
                json!({"executionNum": "10"}),
                refused(),
                Some(UNREADABLE),
            ),
            (
                "fraction",
                local,
                unknown,
                json!({"executionNum": 10.5}),
                refused(),
                Some(UNREADABLE),
            ),
            (
                "negative",
                local,
                unknown,
                number(-1),
                refused(),
                Some(UNREADABLE),
            ),
            (
                "known below the limit",
                local,
                Some(|| counted(3)),
                number(10),
                receipted(refused()),
                None,
            ),
            (
                "known at the limit",
                local,
                Some(|| counted(10)),
                number(11),
                receipted(refused()),
                None,
            ),
            (
                "known above the limit",
                local,
                Some(|| counted(11)),
                number(0),
                receipted(ended()),
                None,
            ),
        ];
        let mut wrong = Vec::new();
        for (name, scope, prepare, fields, want, logged) in rows {
            let mut delivery = agy(&hub, "Stop", fields.clone());
            if scope != local {
                // A node's hook that names a conversation is refused before its pass.
                delivery.rescope(scope);
                delivery.header = None;
                delivery.input = json!({
                    "workspacePaths": ["/srv/node-app"],
                    "machine_id": NODE,
                    "executionNum": fields["executionNum"],
                });
            }
            let parts = Parts {
                receipts: prepare
                    .map(Receipts::new)
                    .map(|store| store as Arc<dyn ReceiptPreparation>),
                ..Parts::with(&Recorder::new(deny))
            };
            let logs = Logs::default();
            let writer = logs.clone();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            let outcome = tracing::subscriber::with_default(subscriber, || {
                run(&binding(&hub, parts), &delivery)
            })?;
            let observed = outcome.map(|outcome| json!(outcome.response));
            let lines: Vec<String> = logs
                .lines()
                .into_iter()
                .filter(|line| line.contains("a refused AGY Stop"))
                .collect();
            let number = format!("execution_num={}", fields["executionNum"]);
            let log_stands = match (logged, lines.as_slice()) {
                (None, []) => true,
                (Some(message), [line]) => {
                    line.contains("WARN")
                        && line.contains(message)
                        && line.contains(DENY_REASON)
                        && (scope != local || line.contains(SESSION))
                        && (message != PASSED || line.contains(&number))
                }
                _ => false,
            };
            if observed != Ok(want.clone()) || !log_stands {
                wrong.push((name, observed, want, lines));
            }
        }
        assert!(
            wrong.is_empty(),
            "(row, observed, expected, log lines): {wrong:#?}"
        );
        Ok(())
    }

    /// The hub's own store counts one user turn's continuations across deliveries.
    #[test]
    fn the_hub_store_ends_the_user_turn_after_ten_continuations() -> Result<()> {
        let hub = agy_hub()?;
        // Keep this fresh-receipt budget check within the redelivery grace.
        let now = chrono::Utc::now();
        let store: Arc<dyn ReceiptPreparation> = Arc::new(HubReceiptPreparation::new(
            Arc::clone(&hub.pool),
            Arc::new(move || now),
        ));
        let mut forced = Vec::new();
        for (call, execution) in (1..=11).map(|call| (call, 7)).chain([(12, 8), (14, 8)]) {
            if call == 14 {
                let start = agy(&hub, "PreInvocation", json!({"invocationNum": 0}))
                    .envelope("n-1767225600000-agy-13");
                let (answer, _, _) = run_passes(&hub, &start, (allow, allow), Some(store.clone()))?;
                ensure!(answer.is_ok(), "new turn start: {answer:?}");
            }
            let delivery = agy(&hub, "PostInvocation", json!({"executionNum": execution}))
                .envelope(&format!("n-1767225600000-agy-{call}"));
            let (answer, _, _) = run_passes(&hub, &delivery, (allow, deny), Some(store.clone()))?;
            let (response, _) = answer.map_err(|error| anyhow::anyhow!("{error:?}"))?;
            assert_eq!(response["injectSteps"], unforced()["injectSteps"]);
            forced.push(response["terminationBehavior"] == json!("force_continue"));
        }
        let expected = [
            true, true, true, true, true, true, true, true, true, true, false, false, true,
        ];
        assert_eq!(forced, expected);
        Ok(())
    }

    /// A forced continuation spends budget regardless of execution number.
    #[test]
    fn only_a_forced_continuation_asks_to_spend_the_turn_budget() -> Result<()> {
        let hub = agy_hub()?;
        let (allow, deny): (Reply, Reply) = (allow, deny);
        let turn_end = "PostInvocation";
        let mut wrong = Vec::new();
        for (name, hook_type, fields, reply, want) in [
            ("integer", turn_end, json!({"executionNum": 7}), deny, true),
            ("text", turn_end, json!({"executionNum": "7"}), deny, true),
            (
                "padded",
                turn_end,
                json!({"executionNum": " 7 "}),
                deny,
                true,
            ),
            (
                "negative",
                turn_end,
                json!({"executionNum": "-3"}),
                deny,
                true,
            ),
            (
                "canonical key first",
                turn_end,
                json!({"execution_num": 4, "executionNum": 7}),
                deny,
                true,
            ),
            (
                "boolean",
                turn_end,
                json!({"executionNum": true}),
                deny,
                true,
            ),
            ("float", turn_end, json!({"executionNum": 7.0}), deny, true),
            (
                "word",
                turn_end,
                json!({"executionNum": "seven"}),
                deny,
                true,
            ),
            ("absent", turn_end, json!({}), deny, true),
            (
                "allowed",
                turn_end,
                json!({"executionNum": 7}),
                allow,
                false,
            ),
            ("stop deny", "Stop", json!({}), deny, true),
            ("stop allow", "Stop", json!({}), allow, false),
        ] {
            let receipts = Receipts::new(no_receipt);
            let delivery = agy(&hub, hook_type, fields);
            let (answer, _, _) =
                run_passes(&hub, &delivery, (reply, reply), Some(receipts.clone()))?;
            ensure!(answer.is_ok(), "{name}: {answer:?}");
            let observed: Vec<_> = receipts
                .seen()
                .into_iter()
                .map(|ask| ask.agy_turn_budget == Some(AgyTurnBudget::Continue))
                .collect();
            if observed != [want] {
                wrong.push((name, observed, want));
            }
        }
        assert!(wrong.is_empty(), "(row, observed, expected): {wrong:#?}");
        Ok(())
    }

    /// A denied PostInvocation stands without the context it cannot carry, and that pass's
    /// staged effects go with the context. Every other answer keeps the error, so the
    /// fallback never turns into an allow.
    #[test]
    fn only_a_denied_post_invocation_stands_without_its_context() -> Result<()> {
        let hub = agy_hub()?;
        let allowed: Reply = || carrying(staging(), two_pages());
        let denied: Reply = || carrying(staging_deny(), two_pages());
        let unbroken: Reply = || carrying(staging_deny(), "x".repeat(10_000));
        let mut wrong = Vec::new();
        for (name, hook_type, reply, want) in [
            (
                "denied turn end",
                "PostInvocation",
                unbroken,
                Ok((receipted(forced()), false)),
            ),
            ("allowed turn end", "PostInvocation", allowed, uncarried()),
            ("denied turn start", "PreInvocation", denied, uncarried()),
        ] {
            let receipts = Receipts::new(|| counted(1));
            let delivery = agy(&hub, hook_type, json!({"executionNum": 7}));
            let (answer, _, _) = run_passes(
                &hub,
                &delivery,
                (allow, reply),
                want.is_ok()
                    .then(|| -> Arc<dyn ReceiptPreparation> { receipts.clone() }),
            )?;
            let asks = want
                .is_ok()
                .then(|| Prepared {
                    agy_turn_budget: Some(AgyTurnBudget::Continue),
                    ..asked(SESSION, ENVELOPE, json!({}), false)
                })
                .into_iter()
                .collect::<Vec<_>>();
            let observed = (answer, receipts.seen());
            let expected = (want, asks);
            if observed != expected {
                wrong.push((name, observed, expected));
            }
        }
        assert!(wrong.is_empty(), "(row, observed, expected): {wrong:#?}");
        Ok(())
    }

    /// Both passes run on the delivery's one admission and neither frees it: the delivery's
    /// owner frees it when the handler ends (rule_driver.rs:189-191, gingress execute.rs:641),
    /// so the door counts no release. One receipt carries both passes' effects and the start's
    /// cleared help deferral (agy.py:178-187). Python clears it at once, receipt or none.
    #[test]
    fn a_pre_invocation_runs_a_start_pass_and_then_its_own() -> Result<()> {
        let hub = agy_hub()?;
        let start: Reply = || carrying(staging(), "Start context.".to_owned());
        let original: Reply = || {
            let mut outcome = turn_context()?;
            outcome.staged_effects.pending_message_ids = Some(json!(["m-2"]));
            Ok(outcome)
        };
        for (fields, event, budget) in [
            (json!({}), HookEventType::BeforeAgent, None),
            (
                json!({"invocationNum": 0}),
                HookEventType::BeforeAgent,
                Some(AgyTurnBudget::Start),
            ),
            (
                json!({"invocationNum": 3}),
                HookEventType::BeforeModel,
                None,
            ),
        ] {
            let receipts = Receipts::new(prepared);
            let delivery = agy(&hub, "PreInvocation", fields);
            let observed = run_passes(&hub, &delivery, (start, original), Some(receipts.clone()))?;
            // The start's session banner rides the answer (agy.py:189-200, :243-244).
            let merged = json!({
                "injectSteps": [
                    {"ephemeralMessage": "Start context.\n\nTurn context."},
                    {"userMessage": format!("\nGobby Session ID: {SESSION}")},
                ],
            });
            let passes = vec![
                bound_pass(HookEventType::SessionStart, true)?,
                bound_pass(event, false)?,
            ];
            let effects = json!({
                "pending_message_ids": ["m-1", "m-2"],
                "session_variables": {"_help_deferred_activation": false},
            });
            assert_eq!(
                (observed, receipts.seen()),
                (
                    (Ok((receipted(merged), false)), passes, 0),
                    vec![Prepared {
                        agy_turn_budget: budget,
                        ..asked(SESSION, ENVELOPE, effects, false)
                    }],
                )
            );
        }
        Ok(())
    }

    /// agy.py:178-182: only an allowed start that shows context clears the help deferral.
    #[test]
    fn a_start_without_shown_context_leaves_the_help_deferral() -> Result<()> {
        let hub = agy_hub()?;
        let silent: Reply = allow;
        let denied: Reply = || carrying(deny(), "Start context.".to_owned());
        for (name, start) in [("no context", silent), ("denied", denied)] {
            let receipts = Receipts::new(no_receipt);
            let delivery = agy(&hub, "PreInvocation", json!({}));
            let (answer, _, _) =
                run_passes(&hub, &delivery, (start, allow), Some(receipts.clone()))?;
            ensure!(answer.is_ok(), "{name}: {answer:?}");
            assert_eq!(
                receipts.seen(),
                vec![asked(SESSION, ENVELOPE, json!({}), false)],
                "{name}"
            );
        }
        Ok(())
    }

    /// With no header the start handler looks up or registers the session before the start
    /// rules run (hook_manager.py:570-582), so both passes run with it and, as for a bound
    /// start, one receipt carries the turn and the start's cleared help deferral (agy.py:178-187).
    #[test]
    fn an_unbound_pre_invocation_registers_its_session_before_both_passes() -> Result<()> {
        let hub = agy_hub()?;
        let receipts = Receipts::new(prepared);
        let mut delivery = agy(&hub, "PreInvocation", json!({}));
        delivery.header = None;
        let observed = run_passes(
            &hub,
            &delivery,
            (turn_context, allow),
            Some(receipts.clone()),
        )?;
        let passes = vec![
            bound_pass(HookEventType::SessionStart, true)?,
            bound_pass(HookEventType::BeforeAgent, false)?,
        ];
        // The start's session banner rides the answer (agy.py:189-200, :243-244).
        let shown = json!({"injectSteps": [
            {"ephemeralMessage": "Turn context."},
            {"userMessage": format!("\nGobby Session ID: {SESSION}")},
        ]});
        let effects = json!({"session_variables": {"_help_deferred_activation": false}});
        assert_eq!(
            (observed, receipts.seen()),
            (
                (Ok((receipted(shown), false)), passes, 0),
                vec![asked(SESSION, ENVELOPE, effects, false)],
            )
        );
        Ok(())
    }

    /// A start pass past its deadline ends the run: the original never starts, and the
    /// admission stays held for the worker's end to free. Any other start failure continues
    /// (rule_evaluator.py:185-203), so the original pass runs.
    #[test]
    fn a_failed_start_pass_stops_the_original_only_on_its_deadline() -> Result<()> {
        let hub = agy_hub()?;
        let late: Reply = || Err(DriverError::DeadlineExceeded);
        let broken: Reply = || Err(DriverError::SeamUnavailable);

        let delivery = agy(&hub, "PreInvocation", json!({}));
        assert_eq!(
            run_passes(&hub, &delivery, (late, turn_context), None)?,
            (
                Err(AdapterExecutionError::EvaluationTimedOut {
                    message: "DeadlineExceeded".to_owned(),
                }),
                vec![bound_pass(HookEventType::SessionStart, true)?],
                0,
            )
        );

        let delivery = agy(&hub, "PreInvocation", json!({}));
        // A failed start pass keeps the start's answer, banner included (rule_evaluator.py:184-202,
        // agy.py:189-200).
        let shown = json!({"injectSteps": [
            {"ephemeralMessage": "Turn context."},
            {"userMessage": format!("\nGobby Session ID: {SESSION}")},
        ]});
        assert_eq!(
            run_passes(&hub, &delivery, (broken, turn_context), None)?,
            (
                Ok((shown, false)),
                vec![
                    bound_pass(HookEventType::SessionStart, true)?,
                    bound_pass(HookEventType::BeforeAgent, false)?,
                ],
                // The door frees nothing; the delivery's owner does when the handler ends
                // (rule_driver.rs:189-191, gingress execute.rs:641).
                0,
            )
        );
        Ok(())
    }

    /// The second admitted AGY session on the hub, with its own conversation.
    const SECOND: &str = "22222222-3333-4444-8555-666666666666";
    const SECOND_EXTERNAL: &str = "agy-second-conversation";

    /// The hub's own receipt store, reading the wall clock as `at` on every delivery, so
    /// no receipt it prepares falls out of the redelivery grace unless a test moves `at`.
    fn hub_store(hub: &Hub, at: chrono::DateTime<chrono::Utc>) -> Arc<dyn ReceiptPreparation> {
        Arc::new(HubReceiptPreparation::new(
            Arc::clone(&hub.pool),
            Arc::new(move || at),
        ))
    }

    /// A denied PostInvocation of `execution` on `envelope`, answered through `store`.
    fn turn_end(
        hub: &Hub,
        delivery: Delivery,
        envelope: &str,
        store: &Arc<dyn ReceiptPreparation>,
    ) -> Result<Value> {
        let delivery = delivery.envelope(envelope);
        let (answer, _, _) = run_passes(hub, &delivery, (allow, deny), Some(Arc::clone(store)))?;
        let (response, _) = answer.map_err(|error| anyhow::anyhow!("{error:?}"))?;
        Ok(response)
    }

    fn forces(response: &Value) -> bool {
        response["terminationBehavior"] == json!("force_continue")
    }

    /// `(session, execution, count)` for every budget, in key order.
    fn budgets(hub: &Hub) -> Result<Vec<(String, i32, i32)>> {
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        let rows = admin.query(
            "SELECT session_id::text, execution_num, count FROM hook_force_continue_budgets
             ORDER BY session_id, execution_num",
            &[],
        )?;
        Ok(rows
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
    }

    /// `(receipt, original envelope, current envelope, session, generation)`.
    type ReceiptRow = (String, String, String, String, i32);

    /// Every receipt row in creation order.
    fn receipt_rows(hub: &Hub) -> Result<Vec<ReceiptRow>> {
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        let rows = admin.query(
            "SELECT receipt_id::text, original_envelope_id, current_envelope_id,
                    session_id::text, delivery_generation
             FROM hook_receipt_effects ORDER BY created_at, receipt_id",
            &[],
        )?;
        Ok(rows
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
            .collect())
    }

    /// The receipt the door attached: its id, original envelope and generation.
    fn attached(response: &Value) -> (Value, Value, Value) {
        let receipt = &response["_gobby_delivery_receipt"];
        (
            receipt["receipt_id"].clone(),
            receipt["original_envelope_id"].clone(),
            receipt["delivery_generation"].clone(),
        )
    }

    /// Row 9050 (a), hook_receipts.py:96-118: a redelivered envelope finds its receipt and
    /// reads its execution's count without spending it, also at the budget's edge and when a
    /// lost delivery carries onto a newer envelope (receipt_redelivery.py:117-122).
    #[test]
    fn a_redelivered_envelope_keeps_its_receipt_and_spends_nothing() -> Result<()> {
        let hub = agy_hub()?;
        let at = chrono::Utc::now();
        let store = hub_store(&hub, at);
        let seven = || agy(&hub, "PostInvocation", json!({"executionNum": 7}));

        let first = turn_end(&hub, seven(), "n-1767225600000-agy-1", &store)?;
        let again = turn_end(&hub, seven(), "n-1767225600000-agy-1", &store)?;
        assert!(forces(&first) && !forces(&again), "{first} / {again}");
        assert_eq!(attached(&again), attached(&first));
        assert_eq!(budgets(&hub)?, [(SESSION.to_owned(), 0, 1)]);
        assert_eq!(receipt_rows(&hub)?.len(), 1);

        for turn in 2..=10 {
            let response = turn_end(
                &hub,
                seven(),
                &format!("n-1767225600000-agy-{turn}"),
                &store,
            )?;
            assert!(forces(&response), "fresh slot {turn}: {response}");
        }
        let tenth = turn_end(&hub, seven(), "n-1767225600000-agy-10", &store)?;
        assert!(
            !forces(&tenth),
            "a redelivered tenth does not continue: {tenth}"
        );
        assert_eq!(budgets(&hub)?, [(SESSION.to_owned(), 0, 10)]);

        let eleventh = turn_end(&hub, seven(), "n-1767225600000-agy-11", &store)?;
        let again = turn_end(&hub, seven(), "n-1767225600000-agy-11", &store)?;
        assert!(
            !forces(&eleventh) && !forces(&again),
            "{eleventh} / {again}"
        );
        assert_eq!(attached(&again), attached(&eleventh));
        assert_eq!(budgets(&hub)?, [(SESSION.to_owned(), 0, 10)]);
        assert_eq!(receipt_rows(&hub)?.len(), 11);

        // A delivery lost past the grace moves onto the next envelope as its next generation.
        let hub = agy_hub()?;
        let seven = || agy(&hub, "PostInvocation", json!({"executionNum": 7}));
        let lost = turn_end(
            &hub,
            seven(),
            "n-1767225600000-agy-lost",
            &hub_store(&hub, at),
        )?;
        let later = hub_store(&hub, at + chrono::TimeDelta::seconds(16));
        let carried = turn_end(&hub, seven(), "n-1767225600000-agy-next", &later)?;
        assert!(forces(&lost) && forces(&carried), "{lost} / {carried}");
        let (receipt, original, _) = attached(&lost);
        assert_eq!(attached(&carried), (receipt.clone(), original, json!(2)));
        assert_eq!(budgets(&hub)?, [(SESSION.to_owned(), 0, 2)]);
        let rows = receipt_rows(&hub)?;
        let marker = rows
            .iter()
            .find(|row| row.2.is_empty())
            .context("carried charge marker")?;
        assert_eq!(
            rows,
            [
                (
                    receipt.as_str().unwrap_or_default().to_owned(),
                    "n-1767225600000-agy-lost".to_owned(),
                    "n-1767225600000-agy-next".to_owned(),
                    SESSION.to_owned(),
                    2,
                ),
                (
                    marker.0.clone(),
                    "n-1767225600000-agy-next".to_owned(),
                    String::new(),
                    SESSION.to_owned(),
                    1,
                )
            ]
        );
        Ok(())
    }

    /// Row 9050 (b), hook_receipts.py:93-143: the budget counts inside the receipt's own
    /// transaction, so a receipt that fails after the count leaves no count behind, and the
    /// door answers as with a failed store (receipt_redelivery.py:138-144).
    #[test]
    fn a_failed_receipt_spends_no_budget() -> Result<()> {
        let hub = agy_hub()?;
        let store = hub_store(&hub, chrono::Utc::now());
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        // Only this test's own run database carries the trigger.
        admin.batch_execute(
            "CREATE FUNCTION synthetic_receipt_failure() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN RAISE EXCEPTION 'synthetic receipt failure'; END $$;
             CREATE TRIGGER synthetic_receipt_failure BEFORE INSERT ON hook_receipt_effects
                 FOR EACH ROW EXECUTE FUNCTION synthetic_receipt_failure();",
        )?;
        let seven = || agy(&hub, "PostInvocation", json!({"executionNum": 7}));

        let failed = turn_end(&hub, seven(), "n-1767225600000-agy-1", &store)?;
        assert_eq!(failed, unforced());
        assert_eq!(budgets(&hub)?, []);
        assert_eq!(receipt_rows(&hub)?, []);

        admin.batch_execute("DROP TRIGGER synthetic_receipt_failure ON hook_receipt_effects;")?;
        let delivered = turn_end(&hub, seven(), "n-1767225600000-agy-1", &store)?;
        assert!(forces(&delivered), "{delivered}");
        assert_eq!(budgets(&hub)?, [(SESSION.to_owned(), 0, 1)]);
        Ok(())
    }

    /// Row 9050 (c), hook_receipts.py:334-349: each admitted session counts each execution on
    /// its own, whatever session the payload names. The same envelope under another admitted
    /// session gets that session's own receipt: native never shares a receipt across sessions,
    /// where Python's lookup (hook_receipts.py:96-101) reads the envelope alone (intended).
    #[test]
    fn budgets_belong_to_the_admitted_session_across_executions() -> Result<()> {
        let hub = agy_hub()?;
        hub.session(SECOND, SECOND_EXTERNAL, HUB, "agy", PROJECT)?;
        let store = hub_store(&hub, chrono::Utc::now());
        let first =
            |execution: i64| agy(&hub, "PostInvocation", json!({"executionNum": execution}));
        let second = |execution: i64| {
            let mut delivery =
                agy(&hub, "PostInvocation", json!({"executionNum": execution})).header(SECOND);
            delivery.input["conversationId"] = json!(SECOND_EXTERNAL);
            delivery
        };

        let mut forced = Vec::new();
        for (delivery, envelope) in [
            (first(7), "n-1767225600000-agy-1"),
            (first(7), "n-1767225600000-agy-2"),
            (second(7), "n-1767225600000-agy-3"),
            (first(8), "n-1767225600000-agy-4"),
            (second(7), "n-1767225600000-agy-2"),
        ] {
            forced.push(forces(&turn_end(&hub, delivery, envelope, &store)?));
        }
        // A receipt session hint Python reads (receipt_redelivery.py:52) that names no CLI session.
        let mut hinted = first(7);
        hinted.input["conversation_id"] = json!(SECOND);
        let hinted = turn_end(&hub, hinted, "n-1767225600000-agy-5", &store)?;
        forced.push(forces(&hinted));

        assert_eq!(forced, [true; 6]);
        assert_eq!(
            budgets(&hub)?,
            [(SESSION.to_owned(), 0, 4), (SECOND.to_owned(), 0, 2)]
        );
        // One fixed clock gives both rows the same created_at: order them by session.
        let mut shared: Vec<_> = receipt_rows(&hub)?
            .into_iter()
            .filter(|row| row.2 == "n-1767225600000-agy-2")
            .map(|(receipt, original, _, session, generation)| {
                (receipt.is_empty(), original, session, generation)
            })
            .collect();
        shared.sort_by(|left, right| left.2.cmp(&right.2));
        let envelope = "n-1767225600000-agy-2".to_owned();
        assert_eq!(
            shared,
            [
                (false, envelope.clone(), SESSION.to_owned(), 1),
                (false, envelope, SECOND.to_owned(), 1),
            ]
        );
        let ids: std::collections::HashSet<_> =
            receipt_rows(&hub)?.into_iter().map(|row| row.0).collect();
        assert_eq!(ids.len(), 6, "every delivery has its own receipt");
        Ok(())
    }

    /// Row 9050 (d): no admitted session, no forced continuation, or no readable execution
    /// number spends no budget (hooks.py:282-284, receipt_redelivery.py:113-114). Without an
    /// admitted session nothing is prepared at all, where Python would key a payload session
    /// hint (receipt_redelivery.py:35-60; recorded in record.md as unbound receipt authority).
    #[test]
    fn unadmitted_or_missing_inputs_allocate_no_budget() -> Result<()> {
        let hub = agy_hub()?;
        hub.session(SECOND, SECOND_EXTERNAL, HUB, "agy", PROJECT)?;
        let store = hub_store(&hub, chrono::Utc::now());
        let seven = json!({"executionNum": 7});
        let unknown = "99999999-8888-4777-8666-555555555555";
        /// Name, session header, payload fields, answer, and the receipts and budgets it adds.
        type Row<'a> = (&'a str, Option<&'a str>, Value, Reply, (usize, i64));
        let rows: [Row<'_>; 8] = [
            // Without a header the conversation id still reaches SESSION (session_lookup.py:602),
            // so it is admitted and spends one slot from that session's turn.
            ("no header", None, json!({"executionNum": 8}), deny, (1, 1)),
            (
                "unknown session",
                Some(unknown),
                seven.clone(),
                deny,
                (0, 0),
            ),
            (
                "another conversation's session",
                Some(SECOND),
                seven.clone(),
                deny,
                (0, 0),
            ),
            (
                "a label for a session",
                Some(EXTERNAL),
                seven.clone(),
                deny,
                (0, 0),
            ),
            ("allowed", Some(SESSION), seven.clone(), allow, (1, 0)),
            (
                "no execution number",
                Some(SESSION),
                json!({}),
                deny,
                (1, 1),
            ),
            (
                "a word",
                Some(SESSION),
                json!({"executionNum": "seven"}),
                deny,
                (1, 1),
            ),
            ("control", Some(SESSION), seven, deny, (1, 1)),
        ];
        let observations = || -> Result<(usize, i64)> {
            Ok((
                receipt_rows(&hub)?.len(),
                budgets(&hub)?.into_iter().map(|row| i64::from(row.2)).sum(),
            ))
        };
        let mut wrong = Vec::new();
        for (turn, (name, header, fields, reply, added)) in rows.into_iter().enumerate() {
            let mut delivery = agy(&hub, "PostInvocation", fields)
                .envelope(&format!("n-1767225600000-agy-{turn}"));
            delivery.header = header.map(str::to_owned);
            let before = observations()?;
            let (answer, _, _) =
                run_passes(&hub, &delivery, (allow, reply), Some(Arc::clone(&store)))?;
            let after = observations()?;
            let observed = (
                answer.as_ref().map(|(response, _)| forces(response)).ok(),
                (after.0 - before.0, after.1 - before.1),
            );
            let forced = matches!(
                name,
                "control" | "no header" | "no execution number" | "a word"
            );
            if observed != (Some(forced), added) {
                wrong.push((name, observed, (Some(forced), added)));
            }
        }
        assert!(wrong.is_empty(), "(row, observed, expected): {wrong:#?}");
        assert_eq!(budgets(&hub)?, [(SESSION.to_owned(), 0, 4)]);
        Ok(())
    }
}

#[test]
fn other_clis_are_unavailable() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let mut delivery = Delivery::claude("pre-tool-use", EpochScope::Local, hub_tool_call("/"));
    delivery.source = "git";
    assert_eq!(
        run(&binding(&hub, Parts::with(&pass)), &delivery)?,
        unavailable("no adapter execution for git")
    );
    Ok(())
}

#[test]
fn a_missing_rule_pass_is_unavailable() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let parts = Parts::<Recorder> {
        broker: BroadcastBroker::default(),
        pool: true,
        pass: None,
        codex: None,
        projects: None,
        grok_sessions: None,
        droid_sessions: None,
        agy_brain: None,
        transcripts: true,
        config: ConfigEpoch::unpublished(),
        checkouts: Some(Checkouts::new(admitted)),
        receipts: None,
        lanes: None,
        interactions: None,
        tools: NativeToolsSlot::default(),
        status: None,
        activation: false,
        workspaces: None,
        edit_trigger: None,
        stop: None,
        attention: None,
        completion: None,
        windows: None,
    };
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let outcome = run(&binding(&hub, parts), &delivery)?;
    assert_eq!(outcome, unavailable("no rule pass is bound"));
    Ok(())
}

#[test]
fn a_missing_hub_pool_is_unavailable() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let parts = Parts {
        pool: false,
        ..Parts::with(&pass)
    };
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let outcome = run(&binding(&hub, parts), &delivery)?;
    assert_eq!(outcome, unavailable("no hub database pool is bound"));
    Ok(())
}

/// Proposed: a hub with no readable machine id cannot bind a hub-origin delivery.
#[test]
fn a_hub_without_a_machine_id_is_unavailable() -> Result<()> {
    let hub = Hub::new(None)?;
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .hub(None);
    refused_before_any_work(&hub, delivery, "hub machine id unavailable")
}

// --- One hub identity per delivery (HOOK-3 S6) -----------------------------------------
//
// Execution binds the hub machine admission compared the envelope with, and refuses an
// origin that cannot be told apart from the hub before any read, rule pass, checkout
// registration or receipt (Python's `_envelope_machine_mismatch`, hooks.py:161-171).

/// Runs `delivery` over a binding that records every rule pass, checkout registration and
/// receipt, then again as a Codex hook whose observation build follows its session read,
/// and asserts each answers `message` as unavailable having done none of them.
fn refused_before_any_work(hub: &Hub, mut delivery: Delivery, message: &str) -> Result<()> {
    let pass = Recorder::new(allow);
    let checkouts = Checkouts::new(admitted);
    let receipts = Receipts::new(prepared);
    let parts = Parts {
        checkouts: Some(Arc::clone(&checkouts)),
        receipts: Some(receipts.clone()),
        ..Parts::with(&pass)
    };
    let outcome = run(&binding(hub, parts), &delivery)?;
    assert_eq!(outcome, unavailable(message));
    assert_eq!(pass.seen(), None, "a refused delivery runs no rule pass");
    assert_eq!(
        checkouts.seen(),
        Vec::new(),
        "a refused delivery registers no checkout"
    );
    assert_eq!(
        receipts.seen(),
        Vec::new(),
        "a refused delivery prepares no receipt"
    );

    let built: Built = Arc::default();
    let parts = Parts {
        codex: Some(codex_port(&built)),
        ..Parts::with(&pass)
    };
    delivery.source = "codex";
    delivery.hook_type = "PreToolUse";
    let outcome = run(&binding(hub, parts), &delivery)?;
    assert_eq!(outcome, unavailable(message));
    assert_eq!(
        built.lock().ok().map(|built| built.clone()),
        Some(Vec::new()),
        "a refused delivery reads no session and builds no observations"
    );
    assert_eq!(pass.seen(), None, "a refused delivery runs no rule pass");
    Ok(())
}

/// Registers `machine` as a machine with a checkout of the node project at
/// `/srv/node-app`, and the session a delivery from it binds.
fn seat(hub: &Hub, machine: &str) -> Result<()> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.batch_execute(&format!(
        "INSERT INTO machines (id, owner_user_id) VALUES ('{machine}', '{OWNER}')
            ON CONFLICT DO NOTHING;
         INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES
            ('{machine}', '{NODE_PROJECT}', '/srv/node-app') ON CONFLICT DO NOTHING;"
    ))?;
    hub.session(SESSION, EXTERNAL, machine, "claude", NODE_PROJECT)
}

/// A tool call from `scope` at `cwd` whose payload names `machine`, with a session header
/// and an envelope id so a delivery that ran would bind its session and prepare a receipt.
fn origin_call(scope: EpochScope, cwd: &str, machine: &str) -> Delivery {
    let mut input = hub_tool_call(cwd);
    input["machine_id"] = json!(machine);
    Delivery::claude("pre-tool-use", scope, input)
        .header(SESSION)
        .envelope(ENVELOPE)
}

#[test]
fn a_hub_whose_machine_id_is_nil_is_unavailable() -> Result<()> {
    let nil = Uuid::nil().to_string();
    let hub = Hub::new(Some(nil.as_str()))?;
    seat(&hub, &nil)?;
    let delivery = origin_call(EpochScope::Local, &hub.project_dir, &nil).hub(Some(Uuid::nil()));
    refused_before_any_work(&hub, delivery, "hub machine id unavailable")
}

#[test]
fn a_hub_whose_machine_id_is_not_a_uuid_is_unavailable() -> Result<()> {
    let hub = Hub::new(Some("not-a-uuid"))?;
    let delivery = origin_call(EpochScope::Local, &hub.project_dir, HUB).hub(None);
    refused_before_any_work(&hub, delivery, "hub machine id unavailable")
}

#[test]
fn a_remote_delivery_without_a_hub_machine_id_is_unavailable() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    seat(&hub, NODE)?;
    let delivery = origin_call(node()?, "/srv/node-app", NODE).hub(None);
    refused_before_any_work(&hub, delivery, "hub machine id unavailable")
}

#[test]
fn a_remote_delivery_from_the_nil_machine_is_unavailable() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let nil = Uuid::nil();
    seat(&hub, &nil.to_string())?;
    let delivery = origin_call(EpochScope::Remote(nil), "/srv/node-app", &nil.to_string());
    refused_before_any_work(&hub, delivery, "admitted machine unavailable")
}

#[test]
fn a_remote_delivery_naming_the_hub_itself_is_unavailable() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    seat(&hub, HUB)?;
    let delivery = origin_call(EpochScope::Remote(uuid(HUB)?), "/srv/node-app", HUB);
    refused_before_any_work(&hub, delivery, "admitted machine unavailable")
}

/// The home's machine id file changes after admission: execution still binds the hub
/// admission compared the envelope with, so the outcome and the bound session are those
/// of `a_bound_session_runs_the_pass_and_renders_its_deny`.
#[test]
fn execution_binds_the_hub_admission_read_when_the_file_changes() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    std::fs::write(hub.home.join("machine_id"), NODE)?;
    let pass = Recorder::new(deny);
    let checkouts = Checkouts::new(admitted);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    let outcome = run(&binding(&hub, with_checkouts(&pass, &checkouts)), &delivery)?;
    assert_eq!(
        outcome,
        Ok(AdapterOutcome {
            response: rendered_deny(),
            evaluated: true,
            credential: None,
            hold: None,
            notice: None,
        })
    );
    assert_eq!(
        pass.seen().map(|seen| (seen.session_id, seen.project)),
        Some((Some(uuid(SESSION)?), PassProject::Project(uuid(PROJECT)?)))
    );
    assert_eq!(
        checkouts.seen(),
        Vec::new(),
        "a bound session resolves its project before the cwd marker, so nothing registers"
    );
    Ok(())
}

/// The number of session rows in `project`, and in all.
fn session_counts(hub: &Hub, project: &str) -> Result<(i64, i64)> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT count(*) FILTER (WHERE project_id::text = $1), count(*) FROM sessions",
        &[&project],
    )?;
    Ok((row.get(0), row.get(1)))
}

/// Every stored column of session `id`, as one text value, to prove a row untouched.
fn session_text(hub: &Hub, id: &str) -> Result<String> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT row_to_json(s)::text FROM sessions s WHERE id = $1::text::uuid",
        &[&id],
    )?;
    Ok(row.get(0))
}

/// The header's row, proven on its id and the admitted machine, carries its own project past the
/// payload's explicit one (session_lookup.py:284-317, :152-154). The pass and the event run in
/// that project, and no session is registered in the payload's. The proof reads the admitted
/// machine alone (`PassBinding::admitted_machine`), never the payload's `machine_id`.
#[test]
fn a_header_row_carries_its_project_past_the_payloads() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let mut delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    delivery.input["project_id"] = json!(NODE_PROJECT);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(
        pass.seen()
            .map(|seen| (seen.session_id, seen.project, seen.event_project)),
        Some((
            Some(uuid(SESSION)?),
            PassProject::Project(uuid(PROJECT)?),
            Some(PROJECT.to_owned()),
        ))
    );
    assert_eq!(session_counts(&hub, NODE_PROJECT)?, (0, 1));
    Ok(())
}

/// A header row on another machine than the admitted one proves nothing: the payload's project
/// stands, the row is not bound, and the row itself is left as it was.
#[test]
fn a_header_row_of_another_machine_moves_no_project() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let before = session_text(&hub, SESSION)?;
    let pass = Recorder::new(allow);
    let mut delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    delivery.input["project_id"] = json!(PROJECT);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    let seen = pass.seen().context("the pass ran")?;
    assert_eq!(seen.project, PassProject::Project(uuid(PROJECT)?));
    // Register refuses the foreign owner, so the pass runs for no session (R2/R5).
    assert_eq!(seen.session_id, None);
    assert_eq!(session_text(&hub, SESSION)?, before);
    assert_eq!(session_counts(&hub, NODE_PROJECT)?, (1, 1));
    Ok(())
}

/// A node's explicit project is dropped and its header row names the project, as before: the
/// header-row project is a hub rule only (project_context.py:137-151).
#[test]
fn a_nodes_explicit_project_is_still_dropped() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let pass = Recorder::new(allow);
    let mut delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call("/srv/node-app"),
    )
    .header(SESSION)
    .agent_run();
    delivery.rescope(node()?);
    delivery.input["machine_id"] = json!(NODE);
    delivery.input["project_id"] = json!(PROJECT);
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(
        pass.seen().map(|seen| seen.project),
        Some(PassProject::Project(uuid(NODE_PROJECT)?))
    );
    Ok(())
}

#[test]
fn codex_without_observations_is_unavailable() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let mut delivery = Delivery::claude(
        "PreToolUse",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    delivery.source = "codex";
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(outcome, unavailable("no Codex observations are bound"));
    Ok(())
}

#[test]
fn an_untranslated_codex_hook_answers_empty_after_building_its_observations() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(deny);
    let built: Built = Arc::default();
    let parts = Parts {
        codex: Some(codex_port(&built)),
        ..Parts::with(&pass)
    };
    let mut delivery = Delivery::claude(
        "NotACodexHook",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    delivery.source = "codex";
    let outcome = run(&binding(&hub, parts), &delivery)?;
    assert_eq!(
        outcome,
        Ok(AdapterOutcome {
            response: Map::new(),
            evaluated: false,
            credential: None,
            hold: None,
            notice: None,
        })
    );
    assert_eq!(
        built.lock().ok().map(|built| built.clone()),
        Some(vec![(EpochScope::Local, uuid(HUB)?, None)])
    );
    Ok(())
}

/// Translation and rendering each build the observations, and both get the row the pass uses.
/// A node's hook is refused before either.
#[test]
fn codex_observations_are_built_from_the_checked_session_row() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let node_session = "22222222-3333-4444-8555-666666666666";
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    hub.session(node_session, EXTERNAL, NODE, "codex", NODE_PROJECT)?;
    let observed = |delivery: Delivery| -> Result<_> {
        let pass = Recorder::new(allow);
        let built: Built = Arc::default();
        let parts = Parts {
            codex: Some(codex_port(&built)),
            ..Parts::with(&pass)
        };
        let outcome = run(&binding(&hub, parts), &delivery.source("codex"))?;
        let built = built.lock().ok().map(|built| built.clone());
        Ok((outcome, pass.seen().map(|seen| seen.session_id), built))
    };

    let input = hub_tool_call(&hub.project_dir);
    let local = Delivery::claude("PreToolUse", EpochScope::Local, input).header(SESSION);
    let (outcome, session, built) = observed(local)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(session, Some(Some(uuid(SESSION)?)));
    let row = Some((uuid(SESSION)?, uuid(HUB)?));
    let build = (EpochScope::Local, uuid(HUB)?, row);
    assert_eq!(built, Some(vec![build, build]));

    let input = json!({
        "session_id": EXTERNAL,
        "cwd": "/srv/node-app/src",
        "machine_id": NODE,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "hello",
    });
    let on_node = Delivery::claude("UserPromptSubmit", node()?, input).header(node_session);
    let (outcome, session, built) = observed(on_node)?;
    assert_eq!(outcome, unverified(), "a node's hook");
    assert_eq!(session, None, "a node's hook runs no pass");
    assert_eq!(built, Some(Vec::new()), "a node's hook builds nothing");
    Ok(())
}

/// Declared pin: this passes in red, where the door passes no row at all.
#[test]
fn codex_observations_get_no_row_that_fails_the_session_check() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let foreign = "22222222-3333-4444-8555-666666666661";
    let other_external = "22222222-3333-4444-8555-666666666662";
    let other_source = "22222222-3333-4444-8555-666666666663";
    let absent = "22222222-3333-4444-8555-666666666664";
    hub.session(foreign, EXTERNAL, NODE, "codex", PROJECT)?;
    hub.session(
        other_external,
        "codex-external-other",
        HUB,
        "codex",
        PROJECT,
    )?;
    hub.session(other_source, EXTERNAL, HUB, "claude", PROJECT)?;
    for header in [
        None,
        Some(foreign),
        Some(other_external),
        Some(other_source),
        Some(absent),
    ] {
        let pass = Recorder::new(allow);
        let built: Built = Arc::default();
        let parts = Parts {
            codex: Some(codex_port(&built)),
            ..Parts::with(&pass)
        };
        let mut delivery = Delivery::claude(
            "PreToolUse",
            EpochScope::Local,
            hub_tool_call(&hub.project_dir),
        );
        delivery.source = "codex";
        delivery.header = header.map(str::to_owned);
        let outcome = run(&binding(&hub, parts), &delivery)?;
        assert!(outcome.is_ok(), "{header:?}: {outcome:?}");
        let build = (EpochScope::Local, uuid(HUB)?, None);
        assert_eq!(
            built.lock().ok().map(|built| built.clone()),
            Some(vec![build, build]),
            "{header:?}"
        );
    }
    Ok(())
}

/// The effort the pass sees for a checked Codex session whose transcript is `rollout`, under
/// the production observations of `home`.
fn observed_effort(
    hub: &Hub,
    home: &Path,
    rollout: &Path,
    config: ConfigEpoch,
) -> Result<Option<Value>> {
    hub.transcript(SESSION, rollout)?;
    let pass = Recorder::new(allow);
    let parts = Parts {
        codex: Some(session_codex_observations(Some(home))),
        config,
        ..Parts::with(&pass)
    };
    let mut delivery = Delivery::claude(
        "PreToolUse",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION);
    delivery.source = "codex";
    let outcome = run(&binding(hub, parts), &delivery)?;
    ensure!(outcome.is_ok(), "{outcome:?}");
    let seen = pass.seen().context("the rule pass ran")?;
    Ok(seen.effort)
}

/// Only a rollout under the OS home's Codex sessions directory is read. Both cases hold the
/// same file, so its location alone decides.
#[test]
fn a_codex_rollout_is_observed_only_under_the_codex_sessions_directory() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    for (relative, effort) in [
        (".codex/sessions/2026/rollout.jsonl", Some(json!("high"))),
        (".codex/elsewhere/rollout.jsonl", None),
    ] {
        let (home, rollout) = codex_home(relative)?;
        let seen = observed_effort(&hub, home.path(), &rollout, ConfigEpoch::unpublished())?;
        assert_eq!(seen, effort, "{relative}");
    }
    Ok(())
}

/// Eight bytes hold no whole record, so the configured limit hides what the default reads.
#[test]
fn codex_observations_read_within_the_active_configurations_limits() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let (home, rollout) = codex_home(".codex/sessions/rollout.jsonl")?;
    for (tail_bytes, effort) in [(4096, Some(json!("high"))), (8, None)] {
        let config = ConfigEpoch {
            revision: 1,
            active_values: Arc::new(Map::from_iter([(
                "codex_hook_observations.tail_bytes".to_owned(),
                json!(tail_bytes),
            )])),
        };
        let seen = observed_effort(&hub, home.path(), &rollout, config)?;
        assert_eq!(seen, effort, "{tail_bytes}");
    }
    Ok(())
}

/// The observations read files, so translation and rendering both run off the async worker
/// and hold one of the transcript service's permits.
#[test]
fn codex_steps_run_on_a_blocking_thread_under_a_transcript_permit() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let permits = Arc::clone(hub.transcripts.permits());
    let free = permits.available_permits();
    let steps: Arc<Mutex<Vec<(ThreadId, usize)>>> = Arc::default();
    let pass = Recorder::new(allow);
    let parts = Parts {
        codex: Some(CodexObservationsPort(Arc::new({
            let (steps, permits) = (Arc::clone(&steps), Arc::clone(&permits));
            move |_scope, _hub, _row, _limits| {
                if let Ok(mut steps) = steps.lock() {
                    steps.push((std::thread::current().id(), permits.available_permits()));
                }
                Box::new(Unobserved) as Box<dyn CodexObservations>
            }
        }))),
        ..Parts::with(&pass)
    };
    let mut delivery = Delivery::claude(
        "PreToolUse",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    delivery.source = "codex";
    let outcome = run(&binding(&hub, parts), &delivery)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    // `run` blocks this thread on the runtime, so this thread is the async worker.
    let worker = std::thread::current().id();
    let steps = steps
        .lock()
        .map(|steps| {
            steps
                .iter()
                .map(|(thread, left)| (*thread == worker, *left))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    assert_eq!(steps, [(false, free - 1), (false, free - 1)]);
    assert_eq!(
        permits.available_permits(),
        free,
        "each step frees its permit"
    );
    Ok(())
}

#[test]
fn codex_without_the_transcript_service_is_unavailable() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let parts = Parts {
        codex: Some(codex_port(&Built::default())),
        transcripts: false,
        ..Parts::with(&pass)
    };
    let mut delivery = Delivery::claude(
        "PreToolUse",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    delivery.source = "codex";
    let outcome = run(&binding(&hub, parts), &delivery)?;
    assert_eq!(outcome, unavailable("no transcript service is bound"));
    assert_eq!(pass.seen(), None);
    Ok(())
}

/// Python's find_project_root accepts only .gobby/project.json (project_context.py:67-86):
/// a gcode.json marker alone names no project.
#[test]
fn a_gcode_json_marker_alone_is_an_invalid_request() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let marked = tempfile::tempdir()?;
    std::fs::create_dir_all(marked.path().join(".gobby"))?;
    std::fs::write(
        marked.path().join(".gobby/gcode.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    let cwd = marked.path().to_string_lossy().into_owned();
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, hub_tool_call(&cwd));
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(
        outcome,
        Err(AdapterExecutionError::InvalidRequest {
            message: format!(
                "No .gobby/project.json found in {cwd}. Run 'gobby init' in your project \
                 directory first."
            ),
        })
    );
    Ok(())
}

/// Python resolves the cwd before it walks up: a link to a project's subdirectory finds
/// the project the link's target belongs to. Unix only: the test makes a Unix symlink.
#[cfg(unix)]
#[test]
fn a_symlinked_cwd_resolves_through_its_target() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let source = PathBuf::from(&hub.project_dir).join("src");
    std::fs::create_dir_all(&source)?;
    let links = tempfile::tempdir()?;
    let link = links.path().join("app");
    std::os::unix::fs::symlink(&source, &link)?;
    let cwd = link.to_string_lossy().into_owned();
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, hub_tool_call(&cwd));
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    // Registered on the miss (session_lookup.py:69-83, :669-680; hook_manager.py:759-760).
    assert_eq!(outcome.map(|outcome| outcome.evaluated), Ok(true));
    assert_eq!(
        pass.seen().map(|seen| seen.project),
        Some(PassProject::Project(uuid(PROJECT)?))
    );
    Ok(())
}

/// A project.json whose id is empty names no project (project_context.py:61-73).
#[test]
fn an_empty_project_id_is_an_invalid_request() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let empty = tempfile::tempdir()?;
    std::fs::create_dir_all(empty.path().join(".gobby"))?;
    std::fs::write(
        empty.path().join(".gobby/project.json"),
        json!({"id": ""}).to_string(),
    )?;
    let cwd = empty.path().to_string_lossy().into_owned();
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, hub_tool_call(&cwd));
    let outcome = run(&binding(&hub, Parts::with(&pass)), &delivery)?;
    assert_eq!(
        outcome,
        Err(AdapterExecutionError::InvalidRequest {
            message: format!(
                "No .gobby/project.json found in {cwd}. Run 'gobby init' in your project \
                 directory first."
            ),
        })
    );
    Ok(())
}

// --- The cwd-marker checkout registration (ruling 2f09cd06) ---------------------------

type Registration = (Uuid, String, String, Option<String>);
type Answer = fn() -> Result<bool, CheckoutRegistrationError>;

/// A recording writer: every registration it is handed, and one fixed answer.
pub(crate) struct Checkouts {
    seen: Mutex<Vec<Registration>>,
    answer: Answer,
}

impl Checkouts {
    pub(crate) fn new(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            answer,
        })
    }

    fn seen(&self) -> Vec<Registration> {
        self.seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

impl CwdMarkerCheckoutPort for Checkouts {
    fn register<'a>(
        &'a self,
        checkout: CwdMarkerCheckout<'a>,
    ) -> BoxFut<'a, Result<bool, CheckoutRegistrationError>> {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push((
                checkout.machine_id,
                checkout.project_id.to_owned(),
                checkout.project_path.to_owned(),
                checkout.name.map(str::to_owned),
            ));
        }
        let answer = (self.answer)();
        Box::pin(async move { answer })
    }
}

pub(crate) fn admitted() -> Result<bool, CheckoutRegistrationError> {
    Ok(true)
}

fn not_admitted() -> Result<bool, CheckoutRegistrationError> {
    Ok(false)
}

fn store_down() -> Result<bool, CheckoutRegistrationError> {
    Err(CheckoutRegistrationError::Store("pool closed".to_owned()))
}

fn with_checkouts(pass: &Arc<Recorder>, checkouts: &Arc<Checkouts>) -> Parts {
    Parts {
        checkouts: Some(Arc::clone(checkouts)),
        ..Parts::with(pass)
    }
}

fn canonical(path: &str) -> Result<String> {
    Ok(std::fs::canonicalize(path)?.to_string_lossy().into_owned())
}

/// The hub's own registration for its fixture marker.
fn hub_registration(hub: &Hub) -> Result<Registration> {
    Ok((
        uuid(HUB)?,
        PROJECT.to_owned(),
        canonical(&hub.project_dir)?,
        Some("hook-execution-hub".to_owned()),
    ))
}

#[test]
fn a_hub_cwd_marker_registers_its_checkout_and_runs_the_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let checkouts = Checkouts::new(admitted);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let outcome = run(&binding(&hub, with_checkouts(&pass, &checkouts)), &delivery)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(checkouts.seen(), vec![hub_registration(&hub)?]);
    assert_eq!(
        pass.seen().map(|seen| seen.project),
        Some(PassProject::Project(uuid(PROJECT)?))
    );
    Ok(())
}

#[test]
fn a_nested_cwd_registers_the_marker_root() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let nested = format!("{}/src/deep", hub.project_dir);
    std::fs::create_dir_all(&nested)?;
    let pass = Recorder::new(allow);
    let checkouts = Checkouts::new(admitted);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, hub_tool_call(&nested));
    let outcome = run(&binding(&hub, with_checkouts(&pass, &checkouts)), &delivery)?;
    assert_eq!(checkouts.seen(), vec![hub_registration(&hub)?]);
    assert!(outcome.is_ok(), "{outcome:?}");
    Ok(())
}

#[test]
fn a_nameless_marker_registers_without_a_name() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let nameless = tempfile::tempdir()?;
    std::fs::create_dir_all(nameless.path().join(".gobby"))?;
    std::fs::write(
        nameless.path().join(".gobby/project.json"),
        json!({"id": PROJECT}).to_string(),
    )?;
    let cwd = nameless.path().to_string_lossy().into_owned();
    let pass = Recorder::new(allow);
    let checkouts = Checkouts::new(admitted);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, hub_tool_call(&cwd));
    let outcome = run(&binding(&hub, with_checkouts(&pass, &checkouts)), &delivery)?;
    assert_eq!(
        checkouts.seen(),
        vec![(uuid(HUB)?, PROJECT.to_owned(), canonical(&cwd)?, None)]
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    Ok(())
}

/// Python ignores the writer's index admission on the hook route (project_context.py:65).
#[test]
fn an_unadmitted_checkout_still_runs_the_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(deny);
    let checkouts = Checkouts::new(not_admitted);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let outcome = run(&binding(&hub, with_checkouts(&pass, &checkouts)), &delivery)?;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(checkouts.seen().len(), 1);
    assert_eq!(
        pass.seen().map(|seen| seen.project),
        Some(PassProject::Project(uuid(PROJECT)?))
    );
    Ok(())
}

/// A captured log stream for one test thread.
#[derive(Clone, Default)]
pub(crate) struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut buffer) = self.0.lock() {
            buffer.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    pub(crate) fn lines(&self) -> Vec<String> {
        self.0
            .lock()
            .map(|buffer| {
                String::from_utf8_lossy(&buffer)
                    .lines()
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// A store failure is one warning and the hook continues (project_context.py:104-107).
#[test]
fn a_store_failure_warns_once_and_runs_the_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let checkouts = Checkouts::new(store_down);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || writer.clone())
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || {
        run(&binding(&hub, with_checkouts(&pass, &checkouts)), &delivery)
    })?;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(
        pass.seen().map(|seen| seen.project),
        Some(PassProject::Project(uuid(PROJECT)?))
    );
    let warned: Vec<String> = logs
        .lines()
        .into_iter()
        .filter(|line| line.contains("Failed to ensure project in database: pool closed"))
        .collect();
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned.iter().all(|line| line.contains("WARN")),
        "{warned:?}"
    );
    Ok(())
}

/// One typed refusal: the writer's text answers the hook, and the pass never runs.
fn refused(answer: Answer, expected: AdapterExecutionError) -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let checkouts = Checkouts::new(answer);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let outcome = run(&binding(&hub, with_checkouts(&pass, &checkouts)), &delivery)?;
    assert_eq!(outcome, Err(expected));
    assert_eq!(checkouts.seen(), vec![hub_registration(&hub)?]);
    assert_eq!(pass.seen(), None);
    Ok(())
}

/// Python's ValueError refusals answer at hooks.py:730.
fn invalid(message: &str) -> AdapterExecutionError {
    AdapterExecutionError::InvalidRequest {
        message: message.to_owned(),
    }
}

/// Python's RuntimeError refusals answer at hooks.py:863. Here they refuse the tool, with the
/// writer's own text.
fn failure(message: &str) -> AdapterExecutionError {
    AdapterExecutionError::Unavailable {
        message: message.to_owned(),
    }
}

#[test]
fn a_soft_deleted_project_is_an_invalid_request() -> Result<()> {
    refused(
        || Err(CheckoutRegistrationError::SoftDeleted("soft".to_owned())),
        invalid("soft"),
    )?;
    Ok(())
}

#[test]
fn a_missing_machine_context_is_an_invalid_request() -> Result<()> {
    refused(
        || {
            Err(CheckoutRegistrationError::MissingMachineContext(
                "none".to_owned(),
            ))
        },
        invalid("none"),
    )?;
    Ok(())
}

#[test]
fn an_invalid_checkout_root_is_an_invalid_request() -> Result<()> {
    refused(
        || {
            Err(CheckoutRegistrationError::InvalidCheckoutRoot(
                "root".to_owned(),
            ))
        },
        invalid("root"),
    )?;
    Ok(())
}

#[test]
fn a_marker_mismatch_is_an_invalid_request() -> Result<()> {
    refused(
        || {
            Err(CheckoutRegistrationError::MarkerMismatch(
                "marker".to_owned(),
            ))
        },
        invalid("marker"),
    )?;
    Ok(())
}

#[test]
fn an_isolated_agent_project_path_is_an_invalid_request() -> Result<()> {
    refused(
        || {
            Err(CheckoutRegistrationError::IsolatedAgentProjectPath(
                "iso".to_owned(),
            ))
        },
        invalid("iso"),
    )?;
    Ok(())
}

#[test]
fn a_rejected_overlay_is_an_invalid_request() -> Result<()> {
    refused(
        || {
            Err(CheckoutRegistrationError::OverlayRejected(
                "overlay".to_owned(),
            ))
        },
        invalid("overlay"),
    )?;
    Ok(())
}

#[test]
fn a_machine_ownership_mismatch_fails() -> Result<()> {
    refused(
        || {
            Err(CheckoutRegistrationError::MachineOwnershipMismatch(
                "owner".to_owned(),
            ))
        },
        failure("owner"),
    )?;
    Ok(())
}

#[test]
fn a_project_missing_after_its_upsert_fails() -> Result<()> {
    refused(
        || {
            Err(CheckoutRegistrationError::ProjectMissingAfterUpsert(
                "gone".to_owned(),
            ))
        },
        failure("gone"),
    )?;
    Ok(())
}

#[test]
fn a_cwd_marker_without_a_bound_writer_is_unavailable() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );
    let parts = Parts {
        checkouts: None,
        ..Parts::with(&pass)
    };
    let outcome = run(&binding(&hub, parts), &delivery)?;
    assert_eq!(
        outcome,
        unavailable("no checkout registration port is bound")
    );
    assert_eq!(pass.seen(), None);
    Ok(())
}

type Answered = Result<AdapterOutcome, AdapterExecutionError>;

/// Only a hub cwd-marker resolution registers. Every other resolution leaves the writer
/// alone; it answers the same with no writer bound, and both answers are returned. A first
/// run that materializes a session also starts it, so its answer carries the startup
/// banner the second run, on the now-known session, does not (hook_manager.py:677-685).
fn never_registers(
    hub: &Hub,
    scope: EpochScope,
    input: Value,
    session: Option<&str>,
) -> Result<[Answered; 2]> {
    let pass = Recorder::new(allow);
    let checkouts = Checkouts::new(admitted);
    let mut delivery = Delivery::claude("pre-tool-use", scope, input);
    if let Some(session) = session {
        hub.session(session, EXTERNAL, HUB, "claude", PROJECT)?;
        delivery = delivery.header(session);
    }
    let bound = run(&binding(hub, with_checkouts(&pass, &checkouts)), &delivery)?;
    assert_eq!(checkouts.seen(), Vec::<Registration>::new());
    let materialized = connect_readwrite_without_grant(hub.database.url())?.query(
        "SELECT s.id::text, p.name, s.seq_num FROM sessions s
         JOIN projects p ON p.id = s.project_id WHERE s.id::text IS DISTINCT FROM $1",
        &[&session],
    )?;
    ensure!(
        materialized.len() <= 1,
        "one run materializes at most one session"
    );
    let parts = Parts {
        checkouts: None,
        ..Parts::with(&pass)
    };
    let unbound = run(&binding(hub, parts), &delivery)?;
    let mut started = unbound.clone();
    if let (Some(row), Ok(outcome)) = (materialized.first(), started.as_mut()) {
        let id: String = row.get(0);
        let name: String = row.get(1);
        let banner = match row.get::<_, Option<i32>>(2) {
            Some(seq) => format!("\nGobby Session ID: {name}#{seq} ({id})"),
            None => format!("\nGobby Session ID: {id}"),
        };
        // The pass's own message would win over the banner (hook_manager.py:677-685).
        ensure!(
            !outcome.response.contains_key("systemMessage"),
            "the unbound answer carries no message of its own: {:?}",
            outcome.response
        );
        outcome
            .response
            .insert("systemMessage".to_owned(), json!(banner));
    }
    assert_eq!(bound, started);
    Ok([bound, unbound])
}

fn both_run(outcomes: [Answered; 2]) {
    for outcome in outcomes {
        assert!(outcome.is_ok(), "{outcome:?}");
    }
}

#[test]
fn an_explicit_project_never_registers() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let mut input = hub_tool_call(&hub.project_dir);
    input["project_id"] = json!(PROJECT);
    both_run(never_registers(&hub, EpochScope::Local, input, None)?);
    Ok(())
}

#[test]
fn a_session_resolution_never_registers() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let input = hub_tool_call(&hub.project_dir);
    both_run(never_registers(
        &hub,
        EpochScope::Local,
        input,
        Some(SESSION),
    )?);
    Ok(())
}

/// The probe directory sits inside the hub's own marker, so only the probe shortcut
/// keeps the writer away.
#[test]
fn a_contract_probe_never_registers() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let probe = format!("{}/tmp/gobby-contract-probe-3b/work", hub.project_dir);
    std::fs::create_dir_all(&probe)?;
    both_run(never_registers(
        &hub,
        EpochScope::Local,
        hub_tool_call(&probe),
        None,
    )?);
    Ok(())
}

#[test]
fn a_hub_hook_without_a_cwd_never_registers() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let mut input = hub_tool_call("");
    if let Some(fields) = input.as_object_mut() {
        fields.remove("cwd");
    }
    both_run(never_registers(&hub, EpochScope::Local, input, None)?);
    Ok(())
}

/// A node delivery whose cwd is the hub's own marker directory: the node's checkout rows
/// decide, and the hub marker is never read or registered (ruling 2f09cd06, term C). It names
/// no conversation, so there is nothing to claim.
#[test]
fn a_node_delivery_never_registers() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let input = json!({
        "cwd": hub.project_dir,
        "machine_id": NODE,
        "hook_event_name": "PreToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": "README.md"},
    });
    let no_row = project_error(&ProjectError::NoCheckoutRow {
        machine: uuid(NODE)?,
    });
    assert_eq!(
        never_registers(&hub, node()?, input, None)?,
        [Err(no_row.clone()), Err(no_row)]
    );
    Ok(())
}

/// Droid and AGY read their local transcript only through the bound session's own row, under
/// the provider's folder in the OS home (rulings 38f7bc2c, 9c6d6aa8). Python reads the path
/// the payload names (droid.py:179-214, agy.py:88-96); the door never does.
#[cfg(unix)]
mod transcript_readers {
    use std::os::unix::fs::symlink;

    use gobby_daemon::front_door::hook_execution::{agy_brain_root, droid_sessions_root};
    use gobby_workflows::event::{TurnDisposition, WaitKind};

    use super::*;

    const DROID_FOLDER: &str = ".factory/sessions/-srv-app";
    const AGY_LOGS: &str = ".system_generated/logs/transcript_full.jsonl";
    const CALL: &str = "toolu_fixture_1";
    const PROMPT: &str = "fix the flaky build";

    /// What the delivery's own rule pass saw: its wait, its prompt and whether it was a
    /// user's interrupt.
    #[derive(Debug, PartialEq)]
    struct Saw {
        wait: Option<WaitKind>,
        prompt: Option<Value>,
        interrupted: bool,
    }

    /// A rule pass that records what the last pass other than a start saw, frees its
    /// admission and allows.
    #[derive(Default)]
    struct Watch {
        saw: Mutex<Option<Saw>>,
    }

    impl RuleDriver for Watch {
        fn evaluate<'a>(
            &'a self,
            input: DriverInput<'a>,
        ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
            if input.event.event_type != HookEventType::SessionStart
                && let Ok(mut saw) = self.saw.lock()
            {
                *saw = Some(Saw {
                    wait: input.event.lifecycle.wait_kind,
                    prompt: input.event.data.get("prompt").cloned(),
                    interrupted: input.event.event_type == HookEventType::Interrupt
                        && input.event.lifecycle.turn_disposition
                            == TurnDisposition::UserInterrupted,
                });
            }
            input.admission.release();
            let reply = allow();
            Box::pin(async move { reply })
        }

        fn outcome_snapshot(&self) -> OutcomeSnapshot {
            OutcomeSnapshot::new()
        }
    }

    /// Creates `path` and each missing folder above it, owner-only.
    fn folder(path: &Path) -> Result<()> {
        if path.exists() {
            return Ok(());
        }
        folder(path.parent().context("a parent folder")?)?;
        std::fs::create_dir(path)?;
        std::fs::set_permissions(path, Permissions::from_mode(0o700))?;
        Ok(())
    }

    /// Writes `lines` as an owner-only file at `path`, making its folders.
    fn transcript(path: &Path, lines: &[Value]) -> Result<PathBuf> {
        folder(path.parent().context("a parent folder")?)?;
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(path, text)?;
        std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok(path.to_path_buf())
    }

    /// A private OS home, by its resolved path.
    fn os_home() -> Result<(tempfile::TempDir, PathBuf)> {
        let home = tempfile::tempdir()?;
        let path = home.path().canonicalize()?;
        std::fs::set_permissions(&path, Permissions::from_mode(0o700))?;
        Ok((home, path))
    }

    fn parts(watch: &Arc<Watch>, home: &Path) -> Parts<Watch> {
        Parts {
            droid_sessions: Some(droid_sessions_root(Some(home))),
            agy_brain: Some(agy_brain_root(Some(home))),
            ..Parts::with(watch)
        }
    }

    /// What the delivery's pass saw, with both roots bound under `home`.
    fn saw(hub: &Hub, home: &Path, delivery: &Delivery) -> Result<Saw> {
        let watch = Arc::new(Watch::default());
        let outcome = run(&binding(hub, parts(&watch, home)), delivery)?;
        ensure!(outcome.is_ok(), "{outcome:?}");
        let saw = watch.saw.lock().ok().and_then(|mut saw| saw.take());
        saw.context("the delivery's own pass ran")
    }

    /// The Droid record that names `CALL`, as the tool call that waits.
    fn droid_call() -> Value {
        json!({"type": "tool_use", "tool_use_id": CALL})
    }

    /// The bound session's own transcript, in Droid's layout under `home`.
    fn droid_own(home: &Path) -> PathBuf {
        home.join(DROID_FOLDER).join(format!("{EXTERNAL}.jsonl"))
    }

    /// A hub Droid permission wait on `CALL`, from the session `header` names.
    fn droid_wait(hub: &Hub, header: Option<&str>, payload_path: Option<&Path>) -> Delivery {
        let mut input = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "Notification",
            "notification_type": "permission_prompt",
            "tool_use_id": CALL,
        });
        if let Some(path) = payload_path {
            input["transcript_path"] = json!(path.display().to_string());
        }
        let mut delivery = Delivery::claude("Notification", EpochScope::Local, input);
        delivery.source = "droid";
        delivery.header = header.map(str::to_owned);
        delivery
    }

    /// A hub that holds the Droid session `EXTERNAL` as `SESSION`, its transcript at `path`.
    fn droid_hub(path: Option<&Path>) -> Result<Hub> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "droid", PROJECT)?;
        if let Some(path) = path {
            hub.transcript(SESSION, path)?;
        }
        Ok(hub)
    }

    const NOT_READ: Saw = Saw {
        wait: None,
        prompt: None,
        interrupted: false,
    };

    /// droid.py:179-206: a wait whose tool call the session's transcript holds is an
    /// approval wait.
    #[test]
    fn a_bound_droid_transcript_confirms_its_permission_wait() -> Result<()> {
        let (_guard, home) = os_home()?;
        let own = transcript(&droid_own(&home), &[droid_call()])?;
        let hub = droid_hub(Some(&own))?;
        let observed = saw(&hub, &home, &droid_wait(&hub, Some(SESSION), None))?;
        assert_eq!(
            observed,
            Saw {
                wait: Some(WaitKind::Approval),
                prompt: None,
                interrupted: false,
            }
        );
        Ok(())
    }

    /// A transcript longer than the reader's tail is read from the file's own offsets: the
    /// tail drops the line it starts inside, so a call cut out of a longer line confirms
    /// nothing, while a whole call line inside the tail still does.
    #[test]
    fn a_long_droid_transcript_is_read_from_its_own_offsets() -> Result<()> {
        const TAIL: usize = 262_144;
        let (_guard, home) = os_home()?;
        let call = droid_call().to_string();
        let shell = json!({"type": "note", "text": ""}).to_string();
        // The tail starts exactly where `call` starts inside the first line.
        let note = json!({"type": "note", "text": "y".repeat(TAIL - call.len() - shell.len() - 2)});
        let cut = format!("{}{call}\n{note}\n", "x".repeat(1000));
        // The whole call line sits inside the tail, after a first line longer than it.
        let whole = format!("{}\n{call}\n{shell}\n", "x".repeat(TAIL));
        let mut observed = Vec::new();
        for text in [cut, whole] {
            let own = droid_own(&home);
            folder(own.parent().context("a parent folder")?)?;
            std::fs::write(&own, text)?;
            std::fs::set_permissions(&own, Permissions::from_mode(0o600))?;
            let hub = droid_hub(Some(&own))?;
            observed.push(saw(&hub, &home, &droid_wait(&hub, Some(SESSION), None))?.wait);
        }
        assert_eq!(observed, [None, Some(WaitKind::Approval)]);
        Ok(())
    }

    /// A cancelled idle prompt from the session `header` names, in the turn `TURN`.
    fn droid_idle_cancel(hub: &Hub) -> Delivery {
        let mut delivery = droid_wait(hub, Some(SESSION), None);
        delivery.input = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "Notification",
            "notification_type": "idle_prompt",
            "reason": "cancelled",
            "turn_id": TURN,
        });
        delivery
    }

    const TURN: &str = "turn-fixture-7";

    /// droid.py:207-222: a cancelled idle prompt is the user's interrupt only when the
    /// bound session's transcript records that turn's cancellation.
    #[test]
    fn a_bound_droid_transcript_confirms_a_cancelled_turn() -> Result<()> {
        let (_guard, home) = os_home()?;
        let mut observed = Vec::new();
        for turn in [TURN, "turn-fixture-other"] {
            let own = transcript(
                &droid_own(&home),
                &[json!({"type": "turn_cancelled", "turn_id": turn})],
            )?;
            let hub = droid_hub(Some(&own))?;
            observed.push(saw(&hub, &home, &droid_idle_cancel(&hub))?.interrupted);
        }
        assert_eq!(observed, [true, false]);
        Ok(())
    }

    /// Every transcript here names the waiting call, yet none is the bound session's own
    /// under the Droid folder, so the wait stays unconfirmed.
    #[test]
    fn a_droid_transcript_outside_the_bound_row_is_not_read() -> Result<()> {
        let (_guard, home) = os_home()?;
        let (_elsewhere_guard, elsewhere) = os_home()?;
        let own = transcript(&droid_own(&home), &[droid_call()])?;
        let outside = transcript(
            &elsewhere.join(format!("{EXTERNAL}.jsonl")),
            &[droid_call()],
        )?;
        let other_name = transcript(
            &home.join(DROID_FOLDER).join("droid-external-other.jsonl"),
            &[droid_call()],
        )?;
        let linked = home
            .join(".factory/sessions/-srv-linked")
            .join(format!("{EXTERNAL}.jsonl"));
        folder(linked.parent().context("a parent folder")?)?;
        symlink(&outside, &linked)?;
        let mut wrong = Vec::new();
        for (case, row, header, payload) in [
            (
                "payload path only",
                None,
                Some(SESSION),
                Some(own.as_path()),
            ),
            ("no session header", Some(own.as_path()), None, None),
            (
                "row outside the root",
                Some(outside.as_path()),
                Some(SESSION),
                None,
            ),
            (
                "another session's name",
                Some(other_name.as_path()),
                Some(SESSION),
                None,
            ),
            ("a linked file", Some(linked.as_path()), Some(SESSION), None),
        ] {
            let hub = droid_hub(row)?;
            let observed = saw(&hub, &home, &droid_wait(&hub, header, payload))?;
            if observed != NOT_READ {
                wrong.push((case, observed));
            }
        }
        let hub = droid_hub(Some(&own))?;
        let unrooted = Parts {
            droid_sessions: None,
            ..Parts::with(&Arc::new(Watch::default()))
        };
        let watch = unrooted.pass.clone().context("a rule pass is bound")?;
        let outcome = run(
            &binding(&hub, unrooted),
            &droid_wait(&hub, Some(SESSION), None),
        )?;
        ensure!(outcome.is_ok(), "{outcome:?}");
        let observed = watch.saw.lock().ok().and_then(|mut saw| saw.take());
        if observed != Some(NOT_READ) {
            wrong.push(("no root bound", observed.unwrap_or(NOT_READ)));
        }
        assert!(wrong.is_empty(), "(case, observed): {wrong:#?}");
        Ok(())
    }

    /// A node's Droid session names its own transcript on the hub's disk; a node delivery
    /// reads nothing local.
    #[test]
    fn a_node_droid_delivery_reads_no_transcript() -> Result<()> {
        let (_guard, home) = os_home()?;
        let own = transcript(&droid_own(&home), &[droid_call()])?;
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, NODE, "droid", NODE_PROJECT)?;
        hub.transcript(SESSION, &own)?;
        let mut delivery = droid_wait(&hub, Some(SESSION), None);
        delivery.rescope(node()?);
        delivery.input["cwd"] = json!("/srv/node-app");
        delivery.input["machine_id"] = json!(NODE);
        let watch = Arc::new(Watch::default());
        let outcome = run(&binding(&hub, parts(&watch, &home)), &delivery)?;
        assert_eq!(outcome, unverified());
        let saw = watch.saw.lock().ok().and_then(|mut saw| saw.take());
        assert_eq!(saw, None, "no pass runs");
        Ok(())
    }

    /// AGY's record of the prompt the user just sent.
    fn agy_prompt() -> Value {
        json!({
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "content": format!("<USER_REQUEST>\n{PROMPT}\n</USER_REQUEST>"),
        })
    }

    fn agy_own(home: &Path) -> PathBuf {
        home.join(".gemini/antigravity-cli/brain")
            .join(EXTERNAL)
            .join(AGY_LOGS)
    }

    /// A hub AGY first invocation with no prompt, from the conversation's bound session.
    fn first_invocation(hub: &Hub, payload_path: Option<&Path>) -> Delivery {
        let mut input = json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
            "invocationNum": 0,
        });
        if let Some(path) = payload_path {
            input["transcript_path"] = json!(path.display().to_string());
        }
        let mut delivery = Delivery::claude("PreInvocation", EpochScope::Local, input)
            .header(SESSION)
            .envelope(ENVELOPE);
        delivery.source = "agy";
        delivery
    }

    fn agy_hub(path: Option<&Path>) -> Result<Hub> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
        if let Some(path) = path {
            hub.transcript(SESSION, path)?;
        }
        Ok(hub)
    }

    /// agy.py:88-96: a first invocation sent without its prompt takes the one the bound
    /// conversation's transcript ends on.
    #[test]
    fn a_bound_agy_transcript_supplies_the_first_prompt() -> Result<()> {
        let (_guard, home) = os_home()?;
        let own = transcript(&agy_own(&home), &[agy_prompt()])?;
        let hub = agy_hub(Some(&own))?;
        let observed = saw(&hub, &home, &first_invocation(&hub, None))?;
        assert_eq!(
            observed,
            Saw {
                wait: None,
                prompt: Some(json!(PROMPT)),
                interrupted: false,
            }
        );
        Ok(())
    }

    /// The prompt stays empty when the transcript is only named by the payload, lies
    /// outside the brain folder, or the conversation has no row yet: the read happens before
    /// the start pass, which is not followed by a second read (a recorded difference).
    #[test]
    fn an_agy_transcript_outside_the_bound_row_is_not_read() -> Result<()> {
        let (_guard, home) = os_home()?;
        let (_elsewhere_guard, elsewhere) = os_home()?;
        let own = transcript(&agy_own(&home), &[agy_prompt()])?;
        let outside = transcript(&elsewhere.join(AGY_LOGS), &[agy_prompt()])?;
        let mut wrong = Vec::new();
        for (case, row, payload) in [
            ("payload path only", None, Some(own.as_path())),
            ("row outside the root", Some(outside.as_path()), None),
        ] {
            let hub = agy_hub(row)?;
            let observed = saw(&hub, &home, &first_invocation(&hub, payload))?;
            if observed != NOT_READ {
                wrong.push((case, observed));
            }
        }
        let hub = Hub::new(Some(HUB))?;
        let observed = saw(&hub, &home, &first_invocation(&hub, Some(&own)))?;
        if observed != NOT_READ {
            wrong.push(("no row yet", observed));
        }
        assert!(wrong.is_empty(), "(case, observed): {wrong:#?}");
        Ok(())
    }

    /// Sets each folder from `home` down through `relative` to `mode`.
    fn open_up(home: &Path, relative: &str, mode: u32) -> Result<()> {
        let mut path = home.to_path_buf();
        for part in relative.split('/') {
            path.push(part);
            std::fs::set_permissions(&path, Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    /// The operator's ruling (b8b65b04): AGY's brain folder is read as AGY creates it, open
    /// to other accounts (0755 with 0755 parents, as seen on the hub).
    #[test]
    fn an_agy_brain_folder_others_can_read_is_read() -> Result<()> {
        let (_guard, home) = os_home()?;
        let own = transcript(&agy_own(&home), &[agy_prompt()])?;
        open_up(&home, ".gemini/antigravity-cli/brain", 0o755)?;
        let hub = agy_hub(Some(&own))?;
        let observed = saw(&hub, &home, &first_invocation(&hub, None))?;
        assert_eq!(observed.prompt, Some(json!(PROMPT)));
        Ok(())
    }

    /// Others may read AGY's brain folder, never write it. A writable one is refused in
    /// place, even under private parents: AGY's hold never climbs to a parent.
    #[test]
    fn an_agy_brain_folder_others_can_write_is_not_read() -> Result<()> {
        let (_guard, home) = os_home()?;
        let own = transcript(&agy_own(&home), &[agy_prompt()])?;
        let mut read = Vec::new();
        for mode in [0o775, 0o757] {
            open_up(&home, ".gemini/antigravity-cli", 0o700)?;
            std::fs::set_permissions(
                home.join(".gemini/antigravity-cli/brain"),
                Permissions::from_mode(mode),
            )?;
            let hub = agy_hub(Some(&own))?;
            let observed = saw(&hub, &home, &first_invocation(&hub, None))?;
            read.push((mode, observed.prompt.is_some()));
        }
        assert_eq!(read, [(0o775, false), (0o757, false)]);
        Ok(())
    }

    /// Droid keeps the private hold: a sessions folder others can read is still read through
    /// its private parent, and is refused once that parent is open too.
    #[test]
    fn droid_keeps_the_private_hold_and_its_parent_climb() -> Result<()> {
        let (_guard, home) = os_home()?;
        let own = transcript(&droid_own(&home), &[droid_call()])?;
        let mut observed = Vec::new();
        for (factory, sessions) in [(0o700, 0o755), (0o755, 0o755)] {
            open_up(&home, ".factory", factory)?;
            std::fs::set_permissions(
                home.join(".factory/sessions"),
                Permissions::from_mode(sessions),
            )?;
            let hub = droid_hub(Some(&own))?;
            observed.push(saw(&hub, &home, &droid_wait(&hub, Some(SESSION), None))?.wait);
        }
        assert_eq!(observed, [Some(WaitKind::Approval), None]);
        Ok(())
    }
}

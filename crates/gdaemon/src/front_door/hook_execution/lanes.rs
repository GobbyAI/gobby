//! The hook lanes context: the shared handles every lane reads, the cross-lane ports each lane
//! owner supplies, and the builder that asks every lane for its part.
//!
//! The door builds them once, from the [`LaneHandles`] serve inserts, and dispatches every
//! delivery through them. A lane that is not bound answers with its Unbound part: a no-op where
//! the door does nothing, a refusal only where the door refuses, and never an admission where the
//! door refuses. A lane replaces the body of its own constructor in `lanes/<lane>.rs`; no lane
//! imports another's file.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
use gobby_core::family::{ConfigEpoch, FramePublisher};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapters::help_routing::HelpRouting;
use gobby_ingress::handlers::agent::skill_hint::SkillHintSource;
use gobby_ingress::handlers::skill_interceptor::SkillMetadataSource;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::compaction::CompactionReader;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_ingress::sessions::preparation::PreparationOwner;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::compact_continuation::SameTerminal;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::AutomaticTerminalRepair;
use gobby_sessions::processor::Processor;
use gobby_sessions::status_sink_from;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_terminals::WorkspaceRead;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::event::{HookEvent, HookResponse, TurnDisposition, WaitKind, WaitResolution};
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

use crate::front_door::hook_runtime::hold_open::{Hook, Interaction};
use crate::front_door::hook_runtime::policy::RegisteredTools;
use crate::hook_agent_prompts::HubAgentPrompts;
use crate::hook_deferred_activation::{AgentInstructions, StartupClaimCommit};
use crate::hook_handlers::compaction::{CompactionPorts, CompactionTarget, pre_compact_with_proof};
use crate::hook_handlers::composer::agent_ports::AgentHostServices;
use crate::hook_handlers::composer::end_ports::EndServices;
use crate::hook_handlers::composer::provider_recovery::{RecoveryJobs, WakeBinding};
use crate::hook_handlers::composer::stop_ports::StopRuntime;
use crate::hook_handlers::shell_receipts::ShellReceiptOwner;
use crate::hook_inbox_drain::HubInboxDrain;
use crate::lifecycle::stop::control::StopControl;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::native_seat_repair::{NativeSeatRepair, SystemProbe};
use crate::websocket::broker::BroadcastBroker;

mod agent;
mod compaction;
pub(crate) use compaction::summary_scheduler;
mod composition;
mod continuation;
mod hold_open;
mod inline_mcp;
mod observation;
mod preparation;
#[cfg(test)]
pub(crate) use preparation::tests::handles as fixture_lane_handles;
mod project_reads;
mod prompt;
mod queued_calls;
mod rule_driver;
mod session_end;
mod session_start;
mod session_start_response;
mod stop;
#[cfg(test)]
mod test_speech;
mod tool;
mod tool_attribution;
mod turns;
mod webhooks;

#[cfg(test)]
pub(crate) mod replay_observation;
mod worker_handoff;
mod worktree;

pub use composition::DeliveryOwners;
pub(super) use composition::DoorPass;
pub use inline_mcp::BoundCallError;
pub(in crate::front_door) use inline_mcp::{INLINE_CALLER, InlineCaller, InlineMcpPort};
pub(super) use observation::HubSessionRefs;
pub use observation::{DoorLifecycle, ObservationLane};
#[cfg(test)]
pub(crate) use preparation::tests::handles as fixture_handles;
pub(super) use project_reads::resolve_project;
pub use prompt::catalog::installed_catalog;
pub use prompt::effects::{PromptEffects, effects};
pub use rule_driver::DoorRuleDriver;
pub(in crate::front_door) use rule_driver::claimed_run_matches;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
pub(crate) use session_end::complete_dead_run;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use session_start::LiveWindows;
pub(super) use session_start::{ClearRollout, ClearScan, StartLane, ThreadHook};
pub use tool::LaneToolServices;
pub use tool_attribution::LaneShellLedger;
#[cfg(test)]
pub(crate) use turns::composer_without_worker;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use turns::linked_submit;
pub use worktree::WorktreeLane;

/// The handles serve hands every lane, inserted once by the hook door's install and cloned
/// once into [`Lanes::build`]. Each comes from serve's own handles; none is re-read from disk.
#[derive(Clone)]
pub struct LaneHandles {
    /// The published native transcript attachment reader when communications owns it.
    pub comms_mirror_read: Option<Arc<dyn gobby_core::comms_mirror_read::CommsMirrorRead>>,
    /// Speaks final replies to attached listeners when Voice is native.
    pub attached_speech: Option<Arc<gobby_voice::attached::AttachedSpeech>>,
    /// The serve pool.
    pub pool: Arc<Pool>,
    /// The Gobby home.
    pub home: PathBuf,
    /// The user's home, the root of the provider transcript folders.
    pub user_home: PathBuf,
    /// This hub's machine id, as admission reads it.
    pub hub: Uuid,
    /// The configuration epoch, as the config publisher moves it.
    pub config: watch::Receiver<ConfigEpoch>,
    /// Broadcasts frames to WebSocket subscribers.
    pub publisher: Arc<dyn FramePublisher>,
    /// The Python worker's operation client.
    pub worker_ops: Arc<WorkerOps>,
    /// The per-session activity pulse.
    pub activity: Arc<ActivityPulse>,
    /// The transcript service.
    pub transcripts: Arc<TranscriptHost>,
    /// The serve-filled native tools.
    pub tools: Arc<NativeToolsSlot>,
    /// The session status worker.
    pub status: Arc<StatusWorker>,
    /// The daemon's one live wake dispatcher.
    pub wake: Arc<LiveWakeDispatcher>,
    /// The daemon's one owner of delayed provider recovery.
    pub recovery: Arc<RecoveryJobs>,
    /// The daemon's stop control: whether a stop is in progress is read once per delivery.
    pub stop: StopControl,
    /// The hub inbox drain; `None` until its recovery step binds it.
    pub drain: Option<Arc<HubInboxDrain>>,
    /// The daemon's one hook session coordinator.
    pub coordinator: Arc<SessionCoordinator>,
    /// The pending interactions store; `None` until the hold-open interactions bind it.
    pub hold_open_interactions: Option<Arc<dyn Interactions>>,
    /// The WebSocket broadcast broker.
    pub broker: BroadcastBroker,
    /// The daemon's one native attention store, publishing through `publisher`.
    pub attention: Arc<AttentionStore>,
}

/// The turn reducer and composer ledger half of each turn transition. Every write takes the
/// admitted binding; a reducer error is logged and swallowed by the owner.
pub trait TurnComposer: Send + Sync {
    /// `at` is the hook's own time, for a record that must wait for a worker.
    fn submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn queued_submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        consumed_at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn clear_submit<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn open_wait<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>>;
    fn close_wait<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        resolution: WaitResolution,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn hold<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        reason: BlockReason,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn begin<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<Option<TurnTransition>>>;
    fn resume<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        evidence: TurnEvidence,
        tool: Option<ResumedTool>,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn end<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn enter<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        kind: WaitKind,
        token: &'a str,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn resolve<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        token: &'a str,
        resolution: WaitResolution,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn generation<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<i64>>>;
}

/// Clears a session's background waits when its agent turn begins.
pub trait BackgroundWaits: Send + Sync {
    fn clear<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// The server names first-turn discovery suggests and stages for a session.
pub trait ServerNameSuggestions: Send + Sync {
    fn suggested_names(&self, session: &str) -> Result<HashSet<String>, DispatchError>;
    fn stage_suggested_names(&self, session: &str, names: &[String]) -> Result<(), DispatchError>;
}

/// Whether a hook skips the rule pass. The owner makes its own variable writes.
pub trait RuleBypass: Send + Sync {
    fn bypass<'a>(
        &'a self,
        event: &'a HookEvent,
        session: Option<&'a SessionRow>,
    ) -> BoxFut<'a, bool>;
}

/// The delivery-receipt acknowledgement sweep a non-decision hook runs before its handler.
pub trait PendingReceiptSweep: Send + Sync {
    fn sweep<'a>(
        &'a self,
        scope: &'a EpochScope,
        mode: SweepMode,
    ) -> BoxFut<'a, anyhow::Result<()>>;
}

/// Whether a receipt sweep runs for a live delivery or a replayed one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SweepMode {
    Live,
    Replay,
}

/// Publishes a handled hook and its exported response to the WebSocket feed, within the
/// delivery's admission. The owner logs its own failures.
pub trait HookBroadcast: Send + Sync {
    fn broadcast<'a>(
        &'a self,
        scope: &'a EpochScope,
        admission: Option<(&'a BoundSession, &'a SessionRow)>,
        event: &'a HookEvent,
        exported: &'a HookResponse,
    ) -> BoxFut<'a, ()>;
}

/// What admits a terminal question's row, and the bounds of that write.
#[derive(Clone, Copy)]
pub struct HoldAdmission<'a> {
    pub authority: Option<&'a gobby_ingress::adapter_execution::InteractionAuthority>,
    pub deadline: tokio::time::Instant,
    pub write_timeout: std::time::Duration,
}

/// The pending interactions a held answer resolves through.
pub trait Interactions: Send + Sync {
    fn pending_count(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<usize>>;
    fn resolve<'a>(
        &'a self,
        session: Uuid,
        source: &'a str,
        interaction: Interaction<'a>,
        authority: Option<&'a gobby_ingress::adapter_execution::InteractionAuthority>,
        deadline: tokio::time::Instant,
        write_timeout: std::time::Duration,
    ) -> BoxFut<'a, anyhow::Result<Value>>;
    fn terminal_question<'a>(
        &'a self,
        session: Uuid,
        hook: Hook,
        call_id: &'a str,
        arguments: &'a Map<String, Value>,
        admission: HoldAdmission<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<Value>>>;
}

/// The compaction owners, built once. Each delivery builds its own owners and ports.
pub trait CompactionPart: Send + Sync {
    fn delivery<'a>(
        &'a self,
        bound: Option<&'a BoundSession>,
        scope: HookMutationScope,
        shutting_down: bool,
        now: DateTime<Utc>,
    ) -> Box<dyn CompactionDelivery + 'a>;
    fn transcript(&self) -> Arc<dyn CompactionReader>;
}

/// One delivery's compaction owners.
pub trait CompactionDelivery: Send + Sync {
    fn ports(&self) -> CompactionPorts<'_>;

    /// Execute PRE_COMPACT with the same-seat proof admitted for this delivery.
    fn pre_compact<'a>(
        &'a self,
        event: &'a mut HookEvent,
        proof: Option<&'a dyn SameTerminal>,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move { pre_compact_with_proof(event, &self.ports(), proof).await })
    }
}

/// Starts a session's boundary summaries in the background. An error means none was started; the
/// caller logs it and the hook goes on (_agent.py:210-216).
pub trait SummaryScheduler: Send + Sync {
    fn schedule(&self, target: CompactionTarget) -> Result<(), HandlerError>;

    fn generate_owned(&self, _target: CompactionTarget) -> BoxFut<'_, Result<(), HandlerError>> {
        Box::pin(async {
            Err(HandlerError::SeamUnavailable {
                message: "The owned summary service is not bound".into(),
            })
        })
    }
}

/// Loads the help routing for one delivery. A failed read answers routing that leaves every
/// prompt as sent.
pub trait HelpRoutingSource: Send + Sync {
    fn load(&self) -> BoxFut<'_, Arc<dyn HelpRouting + Send + Sync>>;
}

/// One translated hook answer the hold-open owner may hold for an interactive decision.
pub struct HoldInput<'a> {
    pub scope: &'a EpochScope,
    pub session: Option<&'a SessionRow>,
    pub hook_type: &'a str,
    pub source: &'a str,
    pub payload: &'a Value,
    pub result: &'a Map<String, Value>,
    pub authority: Option<&'a gobby_ingress::adapter_execution::InteractionAuthority>,
    pub write_timeout: std::time::Duration,
    pub translate: &'a (dyn Fn(HookResponse) -> Map<String, Value> + Sync),
}

/// Holds a translated answer open for an interactive decision. `None` keeps the answer.
pub trait HoldOpen: Send + Sync {
    /// Whether an answer within `scope` can be held at all; `false` leaves every answer final.
    fn can_hold(&self, _scope: &EpochScope) -> bool {
        true
    }

    fn hold<'a>(
        &'a self,
        input: HoldInput<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<Map<String, Value>>>>;
}

/// Tool attribution services, with the signatures of the composer's `ToolServices`.
pub trait ToolAttribution: SkillMetadataSource + Sync {
    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>>;
    fn normalize<'a>(
        &'a self,
        scope: EpochScope,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
    fn schedule_handoff<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// The tool attribution owners for one delivery.
pub struct AttributionBundle<'a> {
    pub services: &'a dyn ToolAttribution,
    pub receipts: ShellReceiptOwner<LaneShellLedger>,
    pub skills: &'a dyn SkillMetadataSource,
}

/// The staged worker handoffs a hook triggers. Each is infallible: the owner logs its own
/// failures.
pub trait WorkerHandoff: Send + Sync {
    fn after_tool<'a>(&'a self, binding: WakeBinding<'a>, event: &'a HookEvent) -> BoxFut<'a, ()>;
    fn stop<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()>;
    fn compact_boundary<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()>;
    fn codex_compact_watch<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()>;
    /// True when this lane owns continuation, even if delivery is unavailable.
    fn continue_native<'a>(&'a self, _: WakeBinding<'a>) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }
}

/// The prompt lane's ports.
pub struct PromptPorts {
    pub rule_bypass: Arc<dyn RuleBypass>,
    pub server_names: Arc<dyn ServerNameSuggestions>,
    pub agent_instructions: Arc<dyn AgentInstructions>,
    pub skill_hints: Arc<dyn SkillHintSource>,
}

/// The webhook lane's ports.
pub struct WebhookPorts {
    pub broadcast: Arc<dyn HookBroadcast>,
    pub webhooks: Arc<dyn Webhooks>,
}

/// Test replacements for lane ports. Each `None` keeps the lane's own part.
pub trait LaneOverrides: Send + Sync {
    fn turns(&self) -> Option<Arc<dyn TurnComposer>> {
        None
    }
    fn background_waits(&self) -> Option<Arc<dyn BackgroundWaits>> {
        None
    }
    fn agent_host(&self) -> Option<Arc<dyn AgentHostServices>> {
        None
    }
    fn prompt(&self) -> Option<PromptPorts> {
        None
    }
    fn receipt_sweep(&self) -> Option<Arc<dyn PendingReceiptSweep>> {
        None
    }
    fn webhooks(&self) -> Option<WebhookPorts> {
        None
    }
    fn hold_open(&self) -> Option<Arc<dyn HoldOpen>> {
        None
    }
    fn attribution(&self) -> Option<Arc<dyn ToolAttribution + Send>> {
        None
    }
    fn worker_handoff(&self) -> Option<Arc<dyn WorkerHandoff>> {
        None
    }
    fn help_routing(&self) -> Option<Arc<dyn HelpRoutingSource>> {
        None
    }
    fn startup_claim_commit(&self) -> Option<Arc<dyn StartupClaimCommit>> {
        None
    }
    fn processor(&self) -> Option<Arc<Processor>> {
        None
    }
    fn remaining_preparation(&self) -> Option<Arc<dyn PreparationOwner + Send + Sync>> {
        None
    }
    fn observation(&self) -> Option<ObservationLane> {
        None
    }
    fn end_services(&self) -> Option<Arc<dyn EndServices + Send + Sync>> {
        None
    }
    fn compaction(&self) -> Option<Arc<dyn CompactionPart>> {
        None
    }
    fn stop_runtime(&self) -> Option<Arc<StopRuntime>> {
        None
    }
    fn receipt_inbox(&self) -> Option<PathBuf> {
        None
    }
    /// The repair a Codex terminal hook runs on its saved native seat.
    fn terminal_repair(&self) -> Option<Arc<dyn AutomaticTerminalRepair>> {
        None
    }
}

/// Every lane's part, built once from the shared handles.
pub struct Lanes {
    handles: LaneHandles,
    turns: Arc<dyn TurnComposer>,
    background_waits: Arc<dyn BackgroundWaits>,
    agent_host: Arc<dyn AgentHostServices>,
    prompt: PromptPorts,
    receipt_sweep: Arc<dyn PendingReceiptSweep>,
    webhooks: WebhookPorts,
    hold_open: Arc<dyn HoldOpen>,
    attribution: Arc<dyn ToolAttribution + Send>,
    worker_handoff: Arc<dyn WorkerHandoff>,
    native_handoff: Option<Arc<crate::hook_handoff_delivery::ProductionHandoff>>,
    help_routing: Arc<dyn HelpRoutingSource>,
    startup_claim_commit: Arc<dyn StartupClaimCommit>,
    processor: Option<Arc<Processor>>,
    remaining_preparation: Arc<dyn PreparationOwner + Send + Sync>,
    observation: ObservationLane,
    end_services: Arc<dyn EndServices + Send + Sync>,
    end_admissions: crate::hook_session_end::durable::Admissions,
    compaction: Arc<dyn CompactionPart>,
    stop_runtime: Option<Arc<StopRuntime>>,
    receipt_inbox: Option<PathBuf>,
    terminal_repair: TerminalRepair,
    worktree: WorktreeLane,
    start: StartLane,
    pub(super) launch_attention: Option<Arc<crate::wake_host::NativeAttentionHost>>,
}

struct OwnedComposer {
    turns: Arc<dyn TurnComposer>,
    handoff: Option<Arc<crate::hook_handoff_delivery::ProductionHandoff>>,
}

impl Lanes {
    pub(super) fn build_owned_composer(
        handles: LaneHandles,
        ledger: Option<Arc<crate::wake_host::NativeComposerLedger>>,
        handoff: Option<Arc<crate::hook_handoff_delivery::ProductionHandoff>>,
    ) -> Self {
        let turns = turns::native_composer(&handles, ledger);
        Self::assemble(handles, None, Some(OwnedComposer { turns, handoff }))
    }

    /// Asks every lane for its part; an override replaces that lane's part.
    pub fn build(handles: LaneHandles, overrides: Option<Arc<dyn LaneOverrides>>) -> Self {
        Self::assemble(handles, overrides.as_deref(), None)
    }

    fn assemble(
        handles: LaneHandles,
        swap: Option<&dyn LaneOverrides>,
        owned_composer: Option<OwnedComposer>,
    ) -> Self {
        tool::bind(&handles);
        let start = session_start::bind(&handles);
        let worktree = worktree::bind(&handles);
        // Attribution, stop, and compaction share the selected lane owners.
        let (turns, worker_handoff, native_handoff) = match owned_composer {
            Some(OwnedComposer { turns, handoff }) => {
                let worker: Arc<dyn WorkerHandoff> =
                    Arc::new(worker_handoff::NativeLane(handoff.clone()));
                (turns, worker, handoff)
            }
            None => {
                let worker_handoff = swap
                    .and_then(LaneOverrides::worker_handoff)
                    .unwrap_or_else(|| worker_handoff::worker_handoff(&handles));
                let turns = swap
                    .and_then(LaneOverrides::turns)
                    .unwrap_or_else(|| turns::composer(&handles));
                (turns, worker_handoff, None)
            }
        };
        let processor = swap
            .and_then(LaneOverrides::processor)
            .or_else(|| session_end::processor(&handles));
        let stop_runtime = swap.and_then(LaneOverrides::stop_runtime).or_else(|| {
            stop::runtime(
                &handles,
                Arc::clone(&turns),
                Arc::clone(&worker_handoff),
                processor.clone(),
            )
        });
        Self {
            background_waits: swap
                .and_then(LaneOverrides::background_waits)
                .unwrap_or_else(|| agent::background_waits(&handles)),
            agent_host: swap
                .and_then(LaneOverrides::agent_host)
                .unwrap_or_else(|| agent::agent_host(&handles, summary_scheduler())),
            prompt: swap
                .and_then(LaneOverrides::prompt)
                .unwrap_or_else(|| prompt::ports(&handles)),
            receipt_sweep: swap
                .and_then(LaneOverrides::receipt_sweep)
                .unwrap_or_else(|| stop::receipt_sweep(&handles)),
            webhooks: swap
                .and_then(LaneOverrides::webhooks)
                .unwrap_or_else(|| webhooks::ports(&handles)),
            hold_open: swap
                .and_then(LaneOverrides::hold_open)
                .unwrap_or_else(|| hold_open::hold_open(&handles)),
            attribution: swap
                .and_then(LaneOverrides::attribution)
                .unwrap_or_else(|| {
                    tool_attribution::services(&handles, Arc::clone(&worker_handoff))
                }),
            help_routing: swap
                .and_then(LaneOverrides::help_routing)
                .unwrap_or_else(|| compaction::help_routing(&handles)),
            startup_claim_commit: swap
                .and_then(LaneOverrides::startup_claim_commit)
                .unwrap_or_else(|| session_start_response::startup_claim_commit(&handles)),
            processor,
            remaining_preparation: swap
                .and_then(LaneOverrides::remaining_preparation)
                .unwrap_or_else(|| preparation::bind(&handles)),
            observation: swap
                .and_then(LaneOverrides::observation)
                .unwrap_or_else(|| observation::bind(&handles)),
            end_services: swap
                .and_then(LaneOverrides::end_services)
                .unwrap_or_else(|| session_end::end_services(&handles)),
            end_admissions: Default::default(),
            compaction: swap.and_then(LaneOverrides::compaction).unwrap_or_else(|| {
                compaction::part(&handles, Arc::clone(&turns), Arc::clone(&worker_handoff))
            }),
            stop_runtime,
            receipt_inbox: swap
                .and_then(LaneOverrides::receipt_inbox)
                .or_else(|| stop::receipt_inbox(&handles)),
            terminal_repair: TerminalRepair::bind(
                &handles,
                swap.and_then(LaneOverrides::terminal_repair),
            ),
            turns,
            worker_handoff,
            native_handoff,
            worktree,
            start,
            launch_attention: None,
            handles,
        }
    }

    pub(crate) fn with_launch_attention(
        mut self,
        host: Option<Arc<crate::wake_host::NativeAttentionHost>>,
    ) -> Self {
        self.launch_attention = host;
        self
    }

    /// The session-start admission lane.
    pub fn session_start(&self) -> &StartLane {
        &self.start
    }

    pub fn handles(&self) -> &LaneHandles {
        &self.handles
    }

    pub fn turns(&self) -> &dyn TurnComposer {
        &*self.turns
    }

    /// The turn composer, shared with an owner that keeps it.
    pub fn turns_arc(&self) -> Arc<dyn TurnComposer> {
        Arc::clone(&self.turns)
    }

    pub fn background_waits(&self) -> &dyn BackgroundWaits {
        &*self.background_waits
    }

    pub fn agent_host(&self) -> &dyn AgentHostServices {
        &*self.agent_host
    }

    pub fn rule_bypass(&self) -> &dyn RuleBypass {
        &*self.prompt.rule_bypass
    }

    pub fn server_names(&self) -> &dyn ServerNameSuggestions {
        &*self.prompt.server_names
    }

    pub fn agent_instructions(&self) -> Arc<dyn AgentInstructions> {
        Arc::clone(&self.prompt.agent_instructions)
    }

    /// The agent prompt reads over the installed help catalog, which each call reads again.
    pub async fn agent_prompts(&self) -> HubAgentPrompts {
        HubAgentPrompts::new(
            Arc::clone(&self.handles.pool),
            installed_catalog(&self.handles.pool).await,
        )
    }

    pub fn skill_hints(&self) -> Arc<dyn SkillHintSource> {
        Arc::clone(&self.prompt.skill_hints)
    }

    pub fn receipt_sweep(&self) -> &dyn PendingReceiptSweep {
        &*self.receipt_sweep
    }

    pub fn broadcast(&self) -> &dyn HookBroadcast {
        &*self.webhooks.broadcast
    }

    pub fn webhooks(&self) -> Arc<dyn Webhooks> {
        Arc::clone(&self.webhooks.webhooks)
    }

    pub fn hold_open(&self) -> &dyn HoldOpen {
        &*self.hold_open
    }

    /// The tool attribution owners for one delivery, within its mutation scope.
    pub fn tool_attribution(&self, scope: HookMutationScope) -> AttributionBundle<'_> {
        tool_attribution::bundle(&self.handles, &*self.attribution, scope)
    }

    pub fn worker_handoff(&self) -> &dyn WorkerHandoff {
        &*self.worker_handoff
    }

    /// The help routing for one delivery, read fresh each time.
    pub fn help_routing(&self) -> BoxFut<'_, Arc<dyn HelpRouting + Send + Sync>> {
        self.help_routing.load()
    }

    pub fn startup_claim_commit(&self) -> Arc<dyn StartupClaimCommit> {
        Arc::clone(&self.startup_claim_commit)
    }

    pub fn registered_tools(&self) -> Arc<dyn RegisteredTools> {
        Arc::new(NativeToolsSlot::clone(&self.handles.tools))
    }

    /// The session processor, once the end lane fills it.
    pub fn processor(&self) -> Option<&Arc<Processor>> {
        self.processor.as_ref()
    }

    pub fn remaining_preparation(&self) -> &(dyn PreparationOwner + Send + Sync) {
        &*self.remaining_preparation
    }

    pub fn observation(&self) -> &ObservationLane {
        &self.observation
    }

    pub fn end_services(&self) -> &(dyn EndServices + Send + Sync) {
        &*self.end_services
    }

    pub fn compaction(&self) -> &dyn CompactionPart {
        &*self.compaction
    }

    /// The stop runtime, once the stop lane binds it.
    pub fn stop_runtime(&self) -> Option<&Arc<StopRuntime>> {
        self.stop_runtime.as_ref()
    }

    /// The trusted receipt inbox, once the stop lane binds it.
    pub fn receipt_inbox(&self) -> Option<&Path> {
        self.receipt_inbox.as_deref()
    }

    pub fn worktree(&self) -> &WorktreeLane {
        &self.worktree
    }

    /// The native terminal repair and the session-start lane announce the pane labels their
    /// rebinds clear through `workspaces`; an overridden repair is kept as it is. Without a
    /// reader a rebind still clears the label and announces nothing.
    pub(crate) fn announcing_labels(mut self, workspaces: Option<Arc<WorkspaceRead>>) -> Self {
        if let Some(workspaces) = workspaces {
            self.start = self.start.announcing_labels(Arc::clone(&workspaces));
            self.terminal_repair = self.terminal_repair.announcing_labels(workspaces);
        }
        self
    }
}

/// Automatic native seat repair for eligible terminal hooks, with an override for tests.
enum TerminalRepair {
    Native(NativeSeatRepair),
    Override(Arc<dyn AutomaticTerminalRepair>),
}

impl TerminalRepair {
    /// The override, or else the native seat repair over serve's handles.
    fn bind(handles: &LaneHandles, swap: Option<Arc<dyn AutomaticTerminalRepair>>) -> Self {
        match swap {
            Some(repair) => Self::Override(repair),
            None => Self::Native(NativeSeatRepair::new(
                Arc::clone(&handles.pool),
                handles.hub,
                status_sink_from(
                    Arc::clone(&handles.publisher),
                    Some(Arc::clone(&handles.status)),
                    Some(Arc::clone(&handles.activity)),
                ),
                Arc::new(SystemProbe),
            )),
        }
    }

    fn announcing_labels(self, workspaces: Arc<WorkspaceRead>) -> Self {
        match self {
            Self::Native(repair) => Self::Native(repair.announcing_labels(workspaces)),
            kept @ Self::Override(_) => kept,
        }
    }

    fn get(&self) -> &dyn AutomaticTerminalRepair {
        match self {
            Self::Native(repair) => repair,
            Self::Override(repair) => &**repair,
        }
    }
}

#[cfg(test)]
mod terminal_repair_tests {
    use gobby_core::domain_error::DomainError;
    use gobby_terminals::{
        WorkspaceEventScope, WorkspaceOpError, WorkspaceReadPorts, WorkspaceReadSelection,
        WorkspaceReadSnapshot,
    };

    use super::*;

    struct Untouched;

    impl AutomaticTerminalRepair for Untouched {
        fn repair<'a>(
            &'a self,
            _: &'a SessionRow,
        ) -> BoxFut<'a, Result<Option<String>, DomainError>> {
            Box::pin(async { Ok(None) })
        }
    }

    struct NoPorts;

    impl WorkspaceReadPorts for NoPorts {
        fn publish(&self, _: &str, _: WorkspaceEventScope<'_>, _: Value) {}

        fn read(
            &self,
            _: WorkspaceReadSelection,
            _: bool,
        ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>> {
            panic!("binding the label reader reads nothing")
        }
    }

    #[test]
    fn announcing_labels_keeps_an_override() {
        let swap: Arc<dyn AutomaticTerminalRepair> = Arc::new(Untouched);
        let repair = TerminalRepair::Override(Arc::clone(&swap))
            .announcing_labels(Arc::new(WorkspaceRead::new(Arc::new(NoPorts))));
        let TerminalRepair::Override(kept) = repair else {
            panic!("the override is replaced");
        };
        assert!(Arc::ptr_eq(&kept, &swap));
    }
}

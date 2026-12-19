//! The hook lanes context: the shared handles every lane reads, the cross-lane ports each lane
//! owner supplies, and the builder that asks every lane for its part.
//!
//! Dormant: serve inserts [`LaneHandles`] and nothing reads them yet. Every lane answers with its
//! Unbound part, which behaves as the door does today: a no-op where the door does nothing, a
//! refusal only where the door refuses, and never an admission where the door refuses. A lane
//! replaces the body of its own constructor in `lanes/<lane>.rs`; no lane imports another's file.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_agents::turn::{ResumedTool, TurnEvidence, TurnTransition};
use gobby_core::family::{ConfigEpoch, FramePublisher};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapters::help_routing::HelpRouting;
use gobby_ingress::handlers::skill_interceptor::SkillMetadataSource;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::model::SessionRow;
use gobby_sessions::processor::Processor;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_terminals::composer_ledger::BlockReason;
use gobby_workflows::event::{HookEvent, HookResponse, TurnDisposition, WaitKind, WaitResolution};
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

use crate::front_door::hook_runtime::policy::RegisteredTools;
use crate::hook_deferred_activation::{AgentInstructions, StartupClaimCommit};
use crate::hook_edit_owners::IndexNotification;
use crate::hook_handlers::composer::provider_recovery::{RecoveryJobs, WakeBinding};
use crate::hook_handlers::shell_receipts::ShellReceiptOwner;
use crate::hook_inbox_drain::HubInboxDrain;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::mcp::registry_hook::NativeToolsSlot;

mod agent;
mod compaction;
mod continuation;
mod hold_open;
mod observation;
mod preparation;
mod prompt;
mod session_end;
mod session_start;
mod session_start_response;
mod stop;
mod tool;
mod tool_attribution;
mod turns;
mod webhooks;
mod worker_handoff;
mod worktree;

pub use prompt::effects::{PromptEffects, effects};
pub use tool_attribution::LaneShellLedger;

/// The handles serve hands every lane, inserted once by the hook door's install and cloned
/// once into [`Lanes::build`]. Each comes from serve's own handles; none is re-read from disk.
#[derive(Clone)]
pub struct LaneHandles {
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
    /// The hub inbox drain; `None` until its recovery step binds it.
    pub drain: Option<Arc<HubInboxDrain>>,
    /// The daemon's one hook session coordinator.
    pub coordinator: Arc<SessionCoordinator>,
}

/// The turn reducer and composer ledger half of each turn transition. Every write takes the
/// admitted binding; a reducer error is logged and swallowed by the owner.
pub trait TurnComposer: Send + Sync {
    fn submitted<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>>;
    fn queued_submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        consumed_at: DateTime<Utc>,
    ) -> BoxFut<'a, anyhow::Result<()>>;
    fn clear_submit<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, anyhow::Result<()>>;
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
    fn sweep<'a>(&'a self, scope: &'a EpochScope) -> BoxFut<'a, anyhow::Result<()>>;
}

/// Publishes a handled hook and its exported response to the WebSocket feed.
pub trait HookBroadcast: Send + Sync {
    fn broadcast<'a>(&'a self, event: &'a HookEvent, exported: &'a HookResponse) -> BoxFut<'a, ()>;
}

/// One translated hook answer the hold-open owner may hold for an interactive decision.
pub struct HoldInput<'a> {
    pub scope: &'a EpochScope,
    pub session: Option<&'a SessionRow>,
    pub hook_type: &'a str,
    pub source: &'a str,
    pub payload: &'a Value,
    pub result: &'a Map<String, Value>,
    pub translate: &'a (dyn Fn(HookResponse) -> Map<String, Value> + Sync),
}

/// Holds a translated answer open for an interactive decision. `None` keeps the answer.
pub trait HoldOpen: Send + Sync {
    fn hold<'a>(
        &'a self,
        input: HoldInput<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<Map<String, Value>>>>;
}

/// Tool attribution services, with the signatures of the composer's `ToolServices`.
pub trait ToolAttribution: Sync {
    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<Uuid>, HandlerError>>;
    fn normalize<'a>(&'a self, event: &'a mut HookEvent) -> BoxFut<'a, Result<(), HandlerError>>;
    fn schedule_handoff<'a>(
        &'a self,
        owner: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// The tool attribution owners for one delivery.
pub struct AttributionBundle<'a> {
    pub services: &'a dyn ToolAttribution,
    pub receipts: Option<ShellReceiptOwner<LaneShellLedger>>,
    pub notify_index: Option<IndexNotification<'a>>,
    pub skills: &'a dyn SkillMetadataSource,
}

/// The staged worker handoffs a hook triggers. Each is infallible: the owner logs its own
/// failures.
pub trait WorkerHandoff: Send + Sync {
    fn after_tool<'a>(&'a self, binding: WakeBinding<'a>, event: &'a HookEvent) -> BoxFut<'a, ()>;
    fn stop<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()>;
    fn compact_boundary<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()>;
    fn codex_compact_watch<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, ()>;
}

/// The prompt lane's ports.
pub struct PromptPorts {
    pub rule_bypass: Arc<dyn RuleBypass>,
    pub server_names: Arc<dyn ServerNameSuggestions>,
    pub agent_instructions: Arc<dyn AgentInstructions>,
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
    fn help_routing(&self) -> Option<Arc<dyn HelpRouting + Send + Sync>> {
        None
    }
    fn startup_claim_commit(&self) -> Option<Arc<dyn StartupClaimCommit>> {
        None
    }
    fn processor(&self) -> Option<Arc<Processor>> {
        None
    }
}

/// Every lane's part, built once from the shared handles.
pub struct Lanes {
    handles: LaneHandles,
    turns: Arc<dyn TurnComposer>,
    background_waits: Arc<dyn BackgroundWaits>,
    prompt: PromptPorts,
    receipt_sweep: Arc<dyn PendingReceiptSweep>,
    webhooks: WebhookPorts,
    hold_open: Arc<dyn HoldOpen>,
    attribution: Arc<dyn ToolAttribution + Send>,
    worker_handoff: Arc<dyn WorkerHandoff>,
    help_routing: Arc<dyn HelpRouting + Send + Sync>,
    startup_claim_commit: Arc<dyn StartupClaimCommit>,
    processor: Option<Arc<Processor>>,
}

impl Lanes {
    /// Asks every lane for its part; an override replaces that lane's part.
    pub fn build(handles: LaneHandles, overrides: Option<Arc<dyn LaneOverrides>>) -> Self {
        let swap = overrides.as_deref();
        tool::bind(&handles);
        session_start::bind(&handles);
        worktree::bind(&handles);
        continuation::bind(&handles);
        preparation::bind(&handles);
        observation::bind(&handles);
        Self {
            turns: swap
                .and_then(LaneOverrides::turns)
                .unwrap_or_else(|| turns::composer(&handles)),
            background_waits: swap
                .and_then(LaneOverrides::background_waits)
                .unwrap_or_else(|| agent::background_waits(&handles)),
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
                .unwrap_or_else(|| tool_attribution::services(&handles)),
            worker_handoff: swap
                .and_then(LaneOverrides::worker_handoff)
                .unwrap_or_else(|| worker_handoff::worker_handoff(&handles)),
            help_routing: swap
                .and_then(LaneOverrides::help_routing)
                .unwrap_or_else(|| compaction::help_routing(&handles)),
            startup_claim_commit: swap
                .and_then(LaneOverrides::startup_claim_commit)
                .unwrap_or_else(|| session_start_response::startup_claim_commit(&handles)),
            processor: swap
                .and_then(LaneOverrides::processor)
                .or_else(|| session_end::processor(&handles)),
            handles,
        }
    }

    pub fn handles(&self) -> &LaneHandles {
        &self.handles
    }

    pub fn turns(&self) -> &dyn TurnComposer {
        &*self.turns
    }

    pub fn background_waits(&self) -> &dyn BackgroundWaits {
        &*self.background_waits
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

    /// The tool attribution owners for one delivery.
    pub fn tool_attribution(&self) -> AttributionBundle<'_> {
        tool_attribution::bundle(&self.handles, &*self.attribution)
    }

    pub fn worker_handoff(&self) -> &dyn WorkerHandoff {
        &*self.worker_handoff
    }

    pub fn help_routing(&self) -> Arc<dyn HelpRouting + Send + Sync> {
        Arc::clone(&self.help_routing)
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
}

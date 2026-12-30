//! The session-start admission lane: one delivery's start owners, and the hub's deferred startup
//! (session_materialize.py), which a deferred session's first activity hook runs on that
//! delivery's own door.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::admission::VerifiedSocketPeer;
use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapters::help_routing::HelpRouting;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::pipeline::project::ProjectReads;
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::verified_identity::VerifiedSession;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::processor::Processor;
use gobby_sessions::status_sink_from;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_terminals::WorkspaceRead;
use gobby_workflows::engine::driver::RuleDriver;
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

use self::seat_processes::SeatCapture;
use super::{LaneHandles, TurnComposer};
use crate::agent_workspaces::AgentWorkspaceBinding;
use crate::front_door::hook_runtime::policy::RegisteredTools;
use crate::hook_clear_seat::HubClearSeat;
use crate::hook_deferred_activation::{
    AgentInstructions, CallerTerminal, HubDeferredMaterialization, HubMaterializedActivation,
    HubTranscriptRederive, StartupClaimCommit,
};
use crate::hook_handlers::composer::start_authority::{
    ClearStartLookup, LocalStartCaller, NativeStartAuthority,
};
use crate::hook_handlers::session_start::admission::native::NativeStartAdmission;
use crate::hook_handlers::session_start::materialize::native::{
    NativeStartRows, StartTerminalEffects,
};
use crate::hook_handlers::session_start::terminal_owner::TerminalOwner;
use crate::hook_handlers::session_start::terminal_owner::native::NativeTerminalStore;
use crate::hook_startup_registration::HookStartupRegistration;

mod seat_processes;
mod thread_seat;

pub use seat_processes::{ClearRollout, ClearScan, LiveWindows};
pub(in crate::front_door::hook_execution) use thread_seat::ThreadHook;

/// The start lane's owned parts, built once from the shared handles.
pub struct StartLane {
    pool: Arc<Pool>,
    hub: Uuid,
    user_home: PathBuf,
    config: watch::Receiver<ConfigEpoch>,
    workspaces: PathBuf,
    /// The reader a rebind announces its cleared pane label through; without one it announces
    /// nothing.
    labels: Option<Arc<WorkspaceRead>>,
}

/// One admitted delivery's inputs. Each comes from a verified source, never the payload,
/// except `clear`.
pub struct StartDelivery<'a> {
    pub scope: EpochScope,
    pub project: Uuid,
    pub rows: &'a HookRows<'a>,
    pub status: &'a StatusSink,
    pub projects: &'a dyn ProjectReads,
    pub turns: Arc<dyn TurnComposer>,
    /// When the CLI raised the start.
    pub raised_at: chrono::DateTime<chrono::Utc>,
    /// The caller's trusted terminal context.
    pub owner_context: &'a Map<String, Value>,
    /// The proven local CLI; without one the start owns no terminal.
    pub caller: Option<LocalStartCaller<'a>>,
    /// The original verified seat of a held compact start, for matching only.
    pub held_seat: Option<gobby_ingress::sessions::seat_search::Seat>,
    /// The hook's paths, for a Codex `/clear` alone; without them no predecessor is proved.
    pub clear: Option<ClearRollout<'a>>,
    /// The process capture the claim may already have decided on.
    pub scan: &'a ClearScan,
}

/// The owners one SessionStart borrows, kept for the whole dispatch.
pub struct StartAdmissionParts<'a> {
    scope: EpochScope,
    hub: Uuid,
    project: Uuid,
    pool: &'a Pool,
    rows: &'a HookRows<'a>,
    projects: &'a dyn ProjectReads,
    marks: HookStartupRegistration<'a>,
    authority: NativeStartAuthority<'a>,
    terminal: TerminalOwner<NativeTerminalStore>,
    folders: TranscriptFolders,
    workspace: AgentWorkspaceBinding,
}

impl StartAdmissionParts<'_> {
    pub fn admission(&self) -> NativeStartAdmission<'_> {
        NativeStartAdmission {
            scope: self.scope,
            hub_machine: self.hub,
            resolved_project: Some(self.project),
            pool: self.pool,
            rows: self.rows,
            projects: self.projects,
            marks: &self.marks,
            authority: &self.authority,
            launch_binding: Some(self.rows),
        }
    }

    pub fn rows(&self) -> NativeStartRows<'_> {
        NativeStartRows {
            pool: self.pool,
            rows: self.rows,
            transcript_folders: &self.folders,
        }
    }

    pub fn terminal(&self) -> &dyn StartTerminalEffects {
        &self.terminal
    }

    /// The session the caller's live CLI proved, if any.
    pub fn verified_resume(&self) -> Option<&VerifiedSession> {
        self.authority.verified_session()
    }

    pub fn workspace(&self) -> &AgentWorkspaceBinding {
        &self.workspace
    }
}

impl StartLane {
    /// Proves the caller, then builds the start owners for one delivery.
    pub fn delivery<'a>(
        &'a self,
        input: StartDelivery<'a>,
    ) -> BoxFut<'a, Result<StartAdmissionParts<'a>, HandlerError>> {
        Box::pin(async move {
            let mut authority =
                NativeStartAuthority::project(self.hub, input.project, input.owner_context);
            if let Some(seat) = input.held_seat {
                authority = authority.with_held_seat(seat)?;
            }
            let folders = self.folders();
            let marks = HookStartupRegistration::new(&self.pool, input.rows);
            if let Some(caller) = input.caller {
                let seats = match &input.clear {
                    Some(clear) => input.scan.capture(clear.cwd).await,
                    None => None,
                };
                let processes = seats.map(SeatCapture::processes);
                let owner = HubClearSeat::new(&self.pool, self.hub, folders.roots().into());
                let clear = match (&input.clear, &seats, &processes) {
                    (Some(clear), Some(seats), Some(processes)) => Some(ClearStartLookup {
                        owner: &owner,
                        marks: &marks,
                        processes,
                        rollout_path: clear.path,
                        cwd: &seats.cwd,
                    }),
                    _ => None,
                };
                authority = authority.prove_local_cli(&self.pool, caller, clear).await?;
                // A void capture has already said so.
                if seats.is_some() && authority.clear_pending() {
                    tracing::warn!("A clear ends no session: no predecessor matches its window");
                }
            }
            let store = self
                .terminal_store(input.status.clone(), input.turns)
                .raised_at(input.raised_at);
            let terminal = TerminalOwner::new(store, authority.cli());
            Ok(StartAdmissionParts {
                scope: input.scope,
                hub: self.hub,
                project: input.project,
                pool: &self.pool,
                rows: input.rows,
                projects: input.projects,
                marks,
                authority,
                terminal,
                folders,
                workspace: self.workspace(),
            })
        })
    }

    /// The transcript folders under the configuration in force now.
    fn folders(&self) -> TranscriptFolders {
        TranscriptFolders::new(&self.user_home, Some(&self.config.borrow()))
    }

    fn workspace(&self) -> AgentWorkspaceBinding {
        AgentWorkspaceBinding::new(self.workspaces.clone())
    }

    /// The store a start's terminal binds and expiries write through, announcing this lane's
    /// cleared pane labels.
    pub(in crate::front_door::hook_execution) fn terminal_store(
        &self,
        status: StatusSink,
        turns: Arc<dyn TurnComposer>,
    ) -> NativeTerminalStore {
        let store = NativeTerminalStore::new(Arc::clone(&self.pool), self.hub, status, turns);
        match &self.labels {
            Some(labels) => store.announcing_labels(Arc::clone(labels)),
            None => store,
        }
    }

    /// Announce the pane labels this lane's rebinds clear through `labels`.
    pub(super) fn announcing_labels(mut self, labels: Arc<WorkspaceRead>) -> Self {
        self.labels = Some(labels);
        self
    }
}

/// The start lane over the hub pool, the configured transcript folders and the agent
/// workspaces under the daemon's home.
pub(super) fn bind(handles: &LaneHandles) -> StartLane {
    StartLane {
        pool: Arc::clone(&handles.pool),
        hub: handles.hub,
        user_home: handles.user_home.clone(),
        config: handles.config.clone(),
        workspaces: handles.home.join("agents_workspaces"),
        labels: None,
    }
}

/// The hub's deferred startup for one delivery, with that delivery's help routing and the
/// configured transcript folders. The door runs it only through
/// [`HubDeferredMaterialization::for_delivery`], so `rules` never drives its startup there.
/// The session's terminal is settled through `start`'s store and the delivery's peer, as a
/// start settles it.
pub(super) fn deferred_startup(
    handles: &LaneHandles,
    start: &StartLane,
    delivery: DeferredDelivery,
    webhooks: Arc<dyn Webhooks>,
    agent_instructions: Arc<dyn AgentInstructions>,
    startup_claim: Arc<dyn StartupClaimCommit>,
    turns: Arc<dyn TurnComposer>,
) -> HubDeferredMaterialization {
    let DeferredDelivery {
        rules,
        tools,
        help,
        peer,
        processor,
    } = delivery;
    let status = status_sink_from(
        Arc::clone(&handles.publisher),
        Some(Arc::clone(&handles.status)),
        Some(Arc::clone(&handles.activity)),
    );
    let folders = TranscriptFolders::new(&handles.user_home, Some(&handles.config.borrow()));
    let terminal = CallerTerminal {
        store: start.terminal_store(Arc::clone(&status), turns),
        peer,
    };
    HubDeferredMaterialization {
        pool: Arc::clone(&handles.pool),
        status: Arc::clone(&status),
        hub_machine: handles.hub,
        rules,
        tools,
        webhooks,
        help,
        body: Arc::new(
            HubMaterializedActivation::new(
                Arc::clone(&handles.pool),
                AgentWorkspaceBinding::new(handles.home.join("agents_workspaces")),
                handles.hub,
                Arc::clone(&status),
            )
            .with_caller_terminal(terminal)
            .with_profile_home(handles.home.clone())
            .with_processor(processor),
        ),
        transcript: Arc::new(HubTranscriptRederive::new(
            Arc::clone(&handles.pool),
            status,
            handles.hub,
            folders,
        )),
        agent_instructions,
        startup_claim,
    }
}

/// One delivery's own inputs to its deferred startup.
pub(super) struct DeferredDelivery {
    pub rules: Arc<dyn RuleDriver>,
    pub tools: Arc<dyn RegisteredTools>,
    pub help: Arc<dyn HelpRouting + Send + Sync>,
    /// A local delivery's verified socket peer, whose live CLI alone proves its terminal.
    pub peer: Option<VerifiedSocketPeer>,
    pub processor: Option<Arc<Processor>>,
}

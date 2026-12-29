//! The door's handlers for one delivery. SessionStart, the stop family, the agent family
//! (BeforeAgent, AfterAgent and the subagent start and stop), the two worktree hooks, the two tool
//! hooks, the two compaction hooks and the observation arm (the neutral events, the model reports
//! and the permission events) run their native handlers; every other family answers as
//! [`UnboundHandlers`] until its lane binds it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use chrono::Utc;
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_core::admission::PeerClaimant;
use gobby_core::hook_ledger::{EpochScope, Ledger};
use gobby_core::process_identity::process_birth_identity;
use gobby_core::route_family::BoxFut;
use gobby_ingress::pipeline::compaction::HookRoute;
use gobby_ingress::project_checkouts::{CheckoutRow, checkouts_for_machine};
use gobby_ingress::seams::{HandlerError, HookHandlers};
use gobby_ingress::sessions::cli_claim::{StartupPin, same_process};
use gobby_ingress::sessions::seat_search::Seat;
use gobby_projects::user_document::read_user_profile;
use gobby_sessions::hook_rows::{
    HookMutationScope, HookRegistration, HookRows, RegistrationParent,
};
use gobby_sessions::model::SessionRow;
use gobby_sessions::status_sink_from;
use gobby_workflows::engine::observers::tdd_skill_from_config;
use gobby_workflows::event::{HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use super::super::super::replay_evidence::{AdmittedHookDelivery, AdmittedLaunchRun};
use super::super::super::{LaunchSubmission, answer::bound_session, binding_reads::proven_row};
use super::super::continuation::StartContinuation;
use super::super::session_start::{ClearRollout, StartDelivery};
use super::super::tool_attribution::ToolDelivery;
use super::super::{Lanes, effects};
use super::chain::{LIVE_EVENT, PinnedProject, UnboundHandlers};
use super::refusal::refusal;
use crate::codex_thread_seat::ThreadSeat;
use crate::hook_agent_prompts::HubAgentPrompts;
use crate::hook_dispatch_composition::registered_checkout;
use crate::hook_handlers::agent::{self, AdmittedPromptReceipt, AgentPorts};
use crate::hook_handlers::compaction::{CompactionPorts, post_compact, pre_compact};
use crate::hook_handlers::composer::agent_ports::{NativeAgent, NativeAgentHost};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::composer::start_authority::LocalStartCaller;
use crate::hook_handlers::composer::stop_ports::{NativeStop, StopBinding};
use crate::hook_handlers::composer::worker_compact::{
    CatalogModels, CompactContinuation, StartRuntime,
};
use crate::hook_handlers::continuation_delivery::NativePromptPublisher;
use crate::hook_handlers::observation;
use crate::hook_handlers::session_start::NativeSessionStart;
use crate::hook_handlers::session_start::materialize::native::NativeStartInputs;
use crate::hook_handlers::session_start::response::context_variables::UserProfileReader;
use crate::hook_handlers::session_start::response::native::NativeSessionStartResponse;
use crate::hook_handlers::session_start::response::startup_claim::ClaimOwner;
use crate::hook_handlers::session_start::response::{StartEffect, StartupClaim};
use crate::hook_handlers::stop;
use crate::hook_handlers::worktree::native::Owner;
use crate::hook_handlers::worktree::{worktree_create_recovering, worktree_remove};

mod session_end;

const DEBUG_ECHO_KEY: &str = "workflow.debug_echo_context";

fn unbound(part: &str) -> HandlerError {
    HandlerError::SeamUnavailable {
        message: format!("{part} is unbound"),
    }
}

fn launch_start_owner_conflict() -> HandlerError {
    HandlerError::Ingress {
        reason: "managed launch start could not acquire terminal ownership".to_owned(),
    }
}

fn terminal_owner_pin(row: &SessionRow) -> Option<(u32, &Value)> {
    let context = row.terminal_context.as_ref()?.as_object()?;
    let pid = match context.get("parent_pid")? {
        Value::Number(pid) => u32::try_from(pid.as_u64()?).ok()?,
        Value::String(pid) => pid.trim().parse().ok()?,
        _ => return None,
    };
    Some((pid, context.get("parent_create_time")?))
}

fn different_live_terminal_owner(row: &SessionRow, peer: StartupPin) -> bool {
    let Some((pid, recorded_birth)) = terminal_owner_pin(row) else {
        return false;
    };
    !same_process(peer, pid, Some(recorded_birth))
        && process_birth_identity(pid).is_some_and(|birth| {
            same_process(
                StartupPin {
                    cli_pid: pid,
                    cli_create_time: birth.created_at,
                },
                pid,
                Some(recorded_birth),
            )
        })
}

/// A bound row as its own turn writes name it: a write for another row, machine or project
/// matches nothing.
fn wake_binding(row: &SessionRow) -> WakeBinding<'_> {
    WakeBinding {
        session: row.id,
        scope: HookMutationScope {
            machine_id: row.machine_id,
            project_id: row.project_id,
        },
        source: &row.source,
        external_id: &row.external_id,
    }
}

impl Lanes {
    /// The stop owners of one delivery for its `bound` row; `None` without a stop runtime.
    pub(in crate::front_door::hook_execution) fn native_stop(
        &self,
        bound: Option<&SessionRow>,
        shutting_down: bool,
    ) -> Option<NativeStop> {
        Some(NativeStop {
            runtime: Arc::clone(self.stop_runtime.as_ref()?),
            binding: bound.map(|row| {
                let WakeBinding { session, scope, .. } = wake_binding(row);
                StopBinding {
                    session,
                    scope,
                    source: row.source.clone(),
                    external_id: row.external_id.clone(),
                }
            }),
            jobs: Arc::downgrade(&self.handles.recovery),
            comms_mirror_read: self.handles.comms_mirror_read.clone(),
            // Python writes no session status while the daemon stops (_base.py:292-306).
            suppress_status: shutting_down,
            debug_echo: self
                .handles
                .config
                .borrow()
                .active_values
                .get(DEBUG_ECHO_KEY)
                .and_then(Value::as_bool)
                .unwrap_or(false),
            now: Utc::now(),
        })
    }
}

/// The user profile a session start seeds, read from the hub's files owner (profile.py:66-77).
struct HubProfile<'a>(&'a Path);

impl UserProfileReader for HubProfile<'_> {
    fn read(&self) -> StartEffect<'_, String> {
        Box::pin(async move {
            read_user_profile(self.0)
                .await
                .map_err(|message| HandlerError::SeamUnavailable { message })
        })
    }
}

/// The startup claim the adapter proved for this delivery (agy.rs), never the payload's.
fn preflight_claim(metadata: &Map<String, Value>) -> Option<StartupClaim> {
    let claim = metadata.get("_gobby_startup_claim")?;
    let generation = i32::try_from(claim.get("generation")?.as_i64()?).ok()?;
    let owner = claim.get("owner_token")?.as_str()?;
    (!owner.is_empty()).then(|| StartupClaim {
        generation,
        owner: owner.to_owned(),
    })
}

/// The launcher's agent depth as flow.py:301-305 reads it: a number or a numeric string, else 0.
fn agent_depth(data: &Map<String, Value>) -> i32 {
    let depth = match data.get("agent_depth") {
        Some(Value::Number(depth)) => depth.as_i64(),
        Some(Value::String(depth)) => depth.trim().parse().ok(),
        _ => None,
    };
    depth
        .and_then(|depth| i32::try_from(depth).ok())
        .unwrap_or(0)
}

/// One delivery's handlers.
pub(super) struct DoorHandlers<'a> {
    pub delivery: &'a AdmittedHookDelivery,
    pub live_event: &'a Value,
    pub skipped_begin: &'a OnceLock<()>,
    pub launch_submission: &'a OnceLock<LaunchSubmission>,
    pub lanes: &'a Lanes,
    pub rows: &'a HookRows<'a>,
    /// The row the door bound.
    pub bound: Option<&'a SessionRow>,
    /// The row of the session the dispatcher picked when the door bound none.
    pub picked: &'a OnceLock<SessionRow>,
    pub project: Uuid,
    /// Whether the hook ran on the hub itself.
    pub local: bool,
    /// The admitted scope, for registering a session the door found unbound at its start.
    pub scope: EpochScope,
    /// Whether the daemon was stopping when the delivery was dispatched.
    pub shutting_down: bool,
    /// The delivery's blocking deadline.
    pub deadline: Instant,
    /// Serve's completion hand-off for an ended managed run.
    pub completion: Option<&'a dyn CompletionDelivery>,
    pub rest: UnboundHandlers,
}

impl DoorHandlers<'_> {
    fn row(&self) -> Option<&SessionRow> {
        self.bound.or_else(|| self.picked.get())
    }

    fn managed_launch_peer(
        &self,
        row: &SessionRow,
        event: &HookEvent,
    ) -> Option<(&AdmittedLaunchRun, StartupPin)> {
        let caller = self.delivery.caller();
        let run = caller.launch_run.as_ref()?;
        let PeerClaimant::Cli { cli_pid, start, .. } = caller.peer.as_ref()?.claimant()? else {
            return None;
        };
        (self.local
            && !self.delivery.is_detached_replay()
            && row.machine_id == self.lanes.handles.hub
            && row.project_id == self.project
            && row.source == event.source.as_str()
            && row.external_id == event.session_id
            && run.matches_row(row))
        .then_some((
            run,
            StartupPin {
                cli_pid: *cli_pid,
                cli_create_time: start.legacy_seconds(),
            },
        ))
    }

    fn admitted_launch_run(&self, row: &SessionRow, event: &HookEvent) -> Option<Uuid> {
        let caller = self.delivery.caller();
        if !self.local
            || self.delivery.is_detached_replay()
            || row.machine_id != self.lanes.handles.hub
            || row.project_id != self.project
            || row.source != event.source.as_str()
            || row.external_id != event.session_id
        {
            return None;
        }
        caller.peer.as_ref()?;
        if caller.claim.is_some() && caller.launch_run.is_none() {
            return row.agent_run_id;
        }
        let (run, peer) = self.managed_launch_peer(row, event)?;
        let (pid, recorded_birth) = terminal_owner_pin(row)?;
        same_process(peer, pid, Some(recorded_birth)).then_some(run.run)
    }

    fn stop(&self) -> Result<NativeStop, HandlerError> {
        self.lanes
            .native_stop(self.row(), self.shutting_down)
            .ok_or_else(|| unbound("the stop runtime"))
    }

    /// The agent family: a prompt, and a subagent's start and stop, which move the bound row's
    /// subagent count (`_agent.py:737-799`).
    async fn agent_hook(&self, event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
        let stop = self.stop()?;
        let pool = &self.lanes.handles.pool;
        let effects = effects(self.lanes);
        let agent = NativeAgent {
            pool,
            rows: self.rows,
            status: &stop.runtime.status,
            models: &CatalogModels(pool),
            prompts: &effects,
            binding: self.row().map(wake_binding),
        };
        let host = NativeAgentHost {
            agent: &agent,
            stop: &stop,
            services: &*self.lanes.agent_host,
        };
        let (prompts, skills, instructions) = if event.event_type == HookEventType::AfterAgent {
            (HubAgentPrompts::new(Arc::clone(pool), None), None, None)
        } else {
            (
                self.lanes.agent_prompts().await,
                Some(self.lanes.skill_hints()),
                Some(self.lanes.agent_instructions()),
            )
        };
        let ports = AgentPorts {
            session: self.row(),
            project: Some(self.project),
            session_effects: &agent,
            host: &host,
            turns: &agent,
            prompts: &prompts,
            skills: skills.as_deref(),
            instructions: instructions.as_deref(),
            debug_echo_enabled: stop.debug_echo,
            shutting_down: self.shutting_down,
        };
        match event.event_type {
            HookEventType::AfterAgent => return agent::after_agent(event, &ports).await,
            HookEventType::SubagentStart => return agent::subagent_start(event, &ports).await,
            HookEventType::SubagentStop => return agent::subagent_stop(event, &ports).await,
            _ => {}
        }
        let Some(replay) = self.delivery.turn_replay() else {
            let occurrence = self.delivery.live_prompt_occurrence();
            let publisher = if !self.shutting_down
                && event.event_type == HookEventType::BeforeAgent
                && occurrence.is_some()
                && let (Some(handoff), Some(row), Some(peer)) = (
                    self.lanes.native_handoff.as_ref(),
                    self.bound,
                    self.delivery.caller().peer.as_ref(),
                )
                && handoff.receipts().watching(row.id)
                && let Some(terminal) = handoff.prompt_terminal(wake_binding(row)).await
            {
                NativePromptPublisher::from_admitted_peer(pool, handoff.receipts(), terminal, peer)
                    .await
            } else {
                None
            };
            let receipts = publisher.as_ref().zip(occurrence).map(|(publisher, time)| {
                AdmittedPromptReceipt::from_admitted_occurrence(publisher, time)
            });
            let response = agent::before_agent_with_receipts(event, &ports, receipts).await?;
            if !self.shutting_down
                && event.event_type == HookEventType::BeforeAgent
                && let Some(row) = self.bound
                && let Some(run) = self.admitted_launch_run(row, event)
            {
                let _ = self.launch_submission.set(LaunchSubmission {
                    session: row.id,
                    project: row.project_id,
                    run,
                });
            }
            return Ok(response);
        };
        if let Some(response) = agent::before_agent_replay(event, &ports, replay).await? {
            return Ok(response);
        }
        let _ = self.skipped_begin.set(());
        Ok(HookResponse::default())
    }

    /// Every start runs the native start handler (flow.py) over the door's verified caller, so an
    /// unbound start registers before the start rules run (hook_manager.py:570-582).
    async fn session_start(&self, event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
        let lanes = self.lanes;
        let handles = &lanes.handles;
        let processor = lanes
            .processor()
            .ok_or_else(|| unbound("the session processor"))?;
        let status = status_sink_from(
            Arc::clone(&handles.publisher),
            Some(Arc::clone(&handles.status)),
            Some(Arc::clone(&handles.activity)),
        );
        let data = &event.data;
        let text = |key: &str| data.get(key).and_then(Value::as_str).map(str::to_owned);
        let mode = text("source").unwrap_or_default();
        let source = event.source;
        let external_id = event.session_id.clone();
        let transcript_path = text("transcript_path");
        let workflow_name = text("workflow_name");
        let project_path = text("cwd").or_else(|| event.cwd.clone());
        let parent = match text("parent_session_id").map(|id| id.parse::<Uuid>()) {
            Some(Ok(parent)) => RegistrationParent::Explicit(Some(parent)),
            _ => RegistrationParent::Infer,
        };
        let agent_depth = agent_depth(data);
        let sandbox_enabled = data.get("sandbox_enabled").and_then(Value::as_bool);
        let owner_context = data
            .get("terminal_context")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let preflight = preflight_claim(&event.metadata);
        let active_task = event.task_id.as_deref().and_then(|id| id.parse().ok());
        let rollout = transcript_path.as_deref().map(PathBuf::from);
        let cwd = event.cwd.as_deref().map(PathBuf::from);

        let event_stamp = event.metadata.get(LIVE_EVENT);
        let held = event_stamp != Some(self.live_event);
        let held_seat = event_stamp.filter(|_| held).and_then(|stamp| {
            let seat = stamp.get("compact_seat")?;
            Some(Seat {
                pid: u32::try_from(seat.get("pid")?.as_u64()?).ok()?,
                create_time: seat.get("birth")?.as_f64()?,
            })
        });
        let caller = self.delivery.caller();
        let _start_materialization = if !held
            && let Some(host) = &lanes.launch_attention
            && let Some(bound) = self.bound
            && let Some((run, peer)) = self.managed_launch_peer(bound, event)
            && let Some(guard) = host
                .try_lock_launch_start(bound.id, bound.project_id, event.source, run.run)
                .map_err(|_| launch_start_owner_conflict())?
        {
            // Refresh under the launch lock before the handler can backfill this pin.
            let row = proven_row(self.rows, Some(&bound.id.to_string()), handles.hub)
                .await
                .ok()
                .flatten()
                .ok_or_else(launch_start_owner_conflict)?;
            if self.managed_launch_peer(&row, event).is_none()
                || different_live_terminal_owner(&row, peer)
            {
                return Err(launch_start_owner_conflict());
            }
            Some(guard)
        } else {
            None
        };
        let local_caller = match (self.local && !held, caller.peer.as_ref()) {
            (true, Some(peer)) => Some(LocalStartCaller {
                peer,
                claim: caller.claim,
                seat: caller.seat.and_then(ThreadSeat::proven),
                source,
                external_id: &external_id,
                resume: mode == "resume",
            }),
            _ => None,
        };
        let clear = match (&rollout, &cwd) {
            (Some(path), Some(cwd)) if source == SessionSource::Codex && mode == "clear" => {
                Some(ClearRollout { path, cwd })
            }
            _ => None,
        };
        let parts = lanes
            .session_start()
            .delivery(StartDelivery {
                scope: self.scope,
                project: self.project,
                rows: self.rows,
                status: &status,
                projects: &PinnedProject,
                turns: lanes.turns_arc(),
                raised_at: crate::hook_handlers::event_time(event),
                owner_context: &owner_context,
                caller: local_caller,
                held_seat,
                clear,
                scan: &caller.scan,
            })
            .await?;

        let continuation = CompactContinuation {
            pool: &handles.pool,
            worker: &*handles.worker_ops,
            deadline: self.deadline.into(),
        };
        let worker = StartRuntime {
            continuation: &continuation,
            models: CatalogModels(&handles.pool),
        };
        let runtime = StartContinuation {
            handoff: lanes.worker_handoff(),
            worker: &worker,
        };
        let ledger = Ledger::new(handles.home.join("hooks/inbox"));
        let tdd_skill = tdd_skill_from_config(&handles.config.borrow().active_values);
        let claim_owner = match (&preflight, self.delivery.receipt_id()) {
            (Some(claim), _) => ClaimOwner::Preflight(claim),
            (None, Some(receipt)) => ClaimOwner::New(receipt),
            (None, None) => ClaimOwner::Unproven,
        };
        let response = NativeSessionStartResponse {
            pool: &handles.pool,
            profile: &HubProfile(&handles.home),
            runtime: &runtime,
            ledger: &ledger,
            epoch_scope: self.scope,
            received_at: OffsetDateTime::now_utc(),
            deadline: self.deadline,
            claim_owner,
            active_task,
            tdd_skill: tdd_skill.as_deref(),
            observers: None,
        };
        let admission = parts.admission();
        let rows = parts.rows();
        let start = NativeSessionStart {
            admission: &admission,
            rows: &rows,
            terminal: (!held).then_some(parts.terminal()),
            response: &response,
            verified_resume: parts.verified_resume(),
        };
        let inputs = NativeStartInputs {
            registration: HookRegistration {
                external_id: &external_id,
                source: source.as_str(),
                project_id: Some(self.project),
                machine_id: Some(handles.hub),
                parent,
                transcript_path: transcript_path.as_deref(),
                git_branch: None,
                project_path: project_path.as_deref(),
                // The handler takes the hook's own terminal context.
                terminal_context: None,
                workflow_name: workflow_name.as_deref(),
                agent_depth,
                sandbox_enabled,
            },
            accepted_transcript: None,
            status: &status,
            workspace: parts.workspace(),
            processor,
        };
        let result = start
            .handle_with_binding(event, inputs, self.delivery.mutation_scope)
            .await?;
        // Start materialization can record the verified peer on a previously unpinned row.
        if !held
            && self.local
            && caller.peer.is_some()
            && !self.delivery.is_detached_replay()
            && let Some(host) = &lanes.launch_attention
            && let Some(session) = result.metadata.get("session_id").and_then(Value::as_str)
            && let Some(project) = result.metadata.get("project_id").and_then(Value::as_str)
            && let Ok(project) = Uuid::parse_str(project)
            && let Ok(Some(row)) = proven_row(self.rows, Some(session), handles.hub).await
            && row.project_id == project
            && caller.matches_launch_start(&row, self.bound.map(|bound| bound.id))
            && let Some(run) = self.admitted_launch_run(&row, event)
        {
            host.observe_launch_start(row.id, project, event, run);
        }
        Ok(result)
    }

    /// The repository a local worktree hook acts in: the project's registered checkout the hook
    /// ran in. A removal from outside every registered checkout acts in the project's only one,
    /// because the hook may run in the worktree it removes.
    async fn repository(&self, event: &HookEvent) -> Result<Option<PathBuf>, HandlerError> {
        if !self.local {
            return Ok(None);
        }
        let handles = &self.lanes.handles;
        let failed = || HandlerError::Handler {
            message: "the project's checkouts could not be read".to_owned(),
        };
        let rows = checkouts_for_machine(&handles.pool, handles.hub)
            .await
            .map_err(|_| failed())?;
        let project = self.project;
        let cwd = event.cwd.as_deref().map(PathBuf::from);
        let removal = event.event_type == HookEventType::WorktreeRemove;
        tokio::task::spawn_blocking(move || {
            let cwd = cwd.filter(|cwd| cwd.is_absolute())?;
            let only = removal
                .then(|| only_checkout(&cwd, &rows, project))
                .flatten();
            registered_checkout(&cwd, rows, project).or(only)
        })
        .await
        .map_err(|_| failed())
    }

    /// An observation event, a model report or a permission event, through the lane's native
    /// observation ports for the bound row (composer.rs `DormantHookHandlers`, the same table).
    async fn observation(&self, event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
        use HookEventType::*;
        let handles = &self.lanes.handles;
        // The status sink the turns lane builds: published, handed to the status worker, and
        // fencing the activity pulse.
        let status = status_sink_from(
            Arc::clone(&handles.publisher),
            Some(Arc::clone(&handles.status)),
            Some(Arc::clone(&handles.activity)),
        );
        let models = CatalogModels(&handles.pool);
        let ports = self.lanes.observation().ports(
            self.rows,
            &status,
            self.row().map(wake_binding),
            &models,
        );
        match event.event_type {
            Setup => observation::setup(event, &ports).await,
            UserPromptExpansion => observation::user_prompt_expansion(event, &ports).await,
            BeforeToolSelection => observation::before_tool_selection(event, &ports).await,
            PostToolBatch => observation::post_tool_batch(event, &ports).await,
            BeforeModel => observation::before_model(event, &ports).await,
            AfterModel => observation::after_model(event, &ports).await,
            PreModelSwitch => observation::pre_model_switch(event, &ports).await,
            PostModelSwitch => observation::post_model_switch(event, &ports).await,
            PermissionRequest => observation::permission_request(event, &ports).await,
            PermissionDenied => observation::permission_denied(event, &ports).await,
            Notification => observation::notification(event, &ports).await,
            MessageDisplay => observation::message_display(event, &ports).await,
            DirectoryAdded => observation::directory_added(event, &ports).await,
            TaskCreated => observation::task_created(event, &ports).await,
            TaskCompleted => observation::task_completed(event, &ports).await,
            TeammateIdle => observation::teammate_idle(event, &ports).await,
            InstructionsLoaded => observation::instructions_loaded(event, &ports).await,
            ConfigChange => observation::config_change(event, &ports).await,
            CwdChanged => observation::cwd_changed(event, &ports).await,
            FileChanged => observation::file_changed(event, &ports).await,
            Elicitation => observation::elicitation(event, &ports).await,
            ElicitationResult => observation::elicitation_result(event, &ports).await,
            _ => self.rest.handle_event(event).await,
        }
    }

    /// A compaction hook, for the bound row within the admitted machine and project. No proof says
    /// that another row is the same seat, so a PreCompact moves no seat whose terminal another
    /// row owns.
    async fn compaction(&self, event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
        let hub = self.lanes.handles.hub;
        let bound = bound_session(self.scope, hub, self.row(), event);
        let scope = HookMutationScope {
            machine_id: match self.scope {
                EpochScope::Local => hub,
                EpochScope::Remote(machine) => machine,
            },
            project_id: self.project,
        };
        let delivery =
            self.lanes
                .compaction()
                .delivery(bound.as_ref(), scope, self.shutting_down, Utc::now());
        let pre = event.event_type == HookEventType::PreCompact;
        if self.delivery.route == HookRoute::Chat {
            // A chat has no terminal: it submits nothing there, reports no boundary and waits for
            // no handoff, even when a terminal shares its session.
            let ports = CompactionPorts {
                terminal: None,
                ..delivery.ports()
            };
            if pre {
                let ports = CompactionPorts {
                    sessions: None,
                    ..ports
                };
                return pre_compact(event, &ports).await;
            }
            return post_compact(event, &ports).await;
        }
        if pre {
            delivery.pre_compact(event, None).await
        } else {
            post_compact(event, &delivery.ports()).await
        }
    }

    async fn worktree(&self, event: &mut HookEvent) -> Result<HookResponse, HandlerError> {
        let repository = self.repository(event).await?;
        let owner = Owner {
            project: self.project,
            machine: self.lanes.handles.hub,
            session: self.row().map(|row| row.id),
        };
        if let Some((session, scope)) = self.delivery.mutation_scope {
            let changed = || {
                crate::front_door::hook_execution::replay::replay_binding_changed();
                unbound("the replayed session's worktree scope")
            };
            if owner.session != Some(session)
                || owner.project != scope.project_id
                || owner.machine != scope.machine_id
            {
                return Err(changed());
            }
            let admitted = self.lanes.handles.pool
                .transaction::<_, anyhow::Error, _>(None, async |tx| {
                    let row = tx.query_opt(
                        "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3",
                        &[&session, &scope.machine_id, &scope.project_id],
                    ).await?;
                    Ok(row.is_some())
                })
                .await
                .map_err(|_| changed())?;
            if !admitted {
                return Err(changed());
            }
        }
        let admitted = repository.as_deref().map(|root: &Path| (owner, root));
        if self.local && admitted.is_none() {
            tracing::warn!(target: "gobby.hooks", "worktree hook names no registered checkout");
        }
        let ports = self.lanes.worktree.ports(admitted);
        if event.event_type == HookEventType::WorktreeCreate {
            let recovery = self.lanes.worktree.recovery(
                self.delivery.spool_key().map(|key| key.as_str()),
                self.delivery.is_detached_replay(),
            );
            worktree_create_recovering(event, &ports, recovery.as_ref()).await
        } else {
            worktree_remove(event, &ports).await
        }
    }
}

impl HookHandlers for DoorHandlers<'_> {
    fn has_handler(&self, event_type: HookEventType) -> bool {
        self.rest.has_handler(event_type)
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(self.session_start(event))
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(self.session_end(event))
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            use HookEventType::{
                AfterAgent, AfterModel, AfterTool, BeforeAgent, BeforeModel, BeforeTool,
                BeforeToolSelection, ConfigChange, CwdChanged, DirectoryAdded, Elicitation,
                ElicitationResult, FileChanged, InstructionsLoaded, Interrupt, MessageDisplay,
                Notification, PermissionDenied, PermissionRequest, PostCompact, PostModelSwitch,
                PostToolBatch, PreCompact, PreModelSwitch, Setup, Stop, StopFailure, SubagentStart,
                SubagentStop, TaskCompleted, TaskCreated, TeammateIdle, UserPromptExpansion,
                WorktreeCreate, WorktreeRemove,
            };
            if let Some(refused) = refusal(event, !self.local) {
                return Ok(refused);
            }
            match event.event_type {
                Stop => stop::stop(event, &self.stop()?).await,
                Interrupt => stop::interrupt(event, &self.stop()?).await,
                StopFailure => stop::stop_failure(event, &self.stop()?).await,
                BeforeAgent | AfterAgent | SubagentStart | SubagentStop => {
                    self.agent_hook(event).await
                }
                PreCompact | PostCompact => self.compaction(event).await,
                WorktreeCreate | WorktreeRemove => self.worktree(event).await,
                BeforeTool | AfterTool => {
                    let delivery = ToolDelivery {
                        edit_trigger: self.delivery.edit_trigger.as_ref(),
                        binding: self.row().map(wake_binding),
                        project: self.project,
                        scope: self.scope,
                        deadline: self.deadline,
                    };
                    self.lanes.tool_hook(delivery, event).await
                }
                Setup | UserPromptExpansion | BeforeToolSelection | PostToolBatch | BeforeModel
                | AfterModel | PreModelSwitch | PostModelSwitch | PermissionRequest
                | PermissionDenied | Notification | MessageDisplay | DirectoryAdded
                | TaskCreated | TaskCompleted | TeammateIdle | InstructionsLoaded
                | ConfigChange | CwdChanged | FileChanged | Elicitation | ElicitationResult => {
                    self.observation(event).await
                }
                _ => self.rest.handle_event(event).await,
            }
        })
    }
}

/// The project's only checkout, for a directory that lies in no registered checkout of any
/// project. A removed directory is placed by the nearest folder above it that still exists.
fn only_checkout(cwd: &Path, rows: &[CheckoutRow], project: Uuid) -> Option<PathBuf> {
    let resolved = cwd.ancestors().find_map(|path| path.canonicalize().ok())?;
    let holds = |row: &CheckoutRow| {
        let root = Path::new(&row.root_path);
        cwd.starts_with(root)
            || root
                .canonicalize()
                .is_ok_and(|root| resolved.starts_with(root))
    };
    if rows.iter().any(holds) {
        return None;
    }
    let mut own = rows
        .iter()
        .filter(|row| row.project_id.parse() == Ok(project));
    match (own.next(), own.next()) {
        (Some(row), None) => Path::new(&row.root_path).canonicalize().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod after_agent_tests;

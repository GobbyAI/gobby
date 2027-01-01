//! The owners the door's dispatch runs with until a lane binds its own.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use gobby_core::admission::AgentClaims;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapters::capabilities::hook_supports_model_context;
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::ordering::{
    AdmittedDelivery, HookCallerScope, HookManager, ResponseObservers,
};
use gobby_ingress::pipeline::project::{ProjectCheckout, ProjectReads, ProjectSession};
use gobby_ingress::seams::{HandlerError, HookHandlers};
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::ProjectScope;
use gobby_sessions::status_sink_from;
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_workflows::engine::driver::{
    AdmissionRelease, BlockingBudget, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot,
    PassProject, RuleDriver,
};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{
    ContextPart, HookDecision, HookEvent, HookEventType, HookResponse, SessionSource,
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::super::super::{
    LaunchSubmission, RulePass,
    replay_evidence::{AdmittedHookDelivery, receipt_session},
    row_binding,
    session_claim::DeliveryRun,
};
use super::super::Lanes;
use super::super::session_start::{DeferredDelivery, deferred_startup};
use super::DeliveryOwners;
use super::checks::{DoorHealth, DoorTerminal};
use super::native::DoorHandlers;
use crate::front_door::hook_runtime::helper_queries::HookRuleHelperQueries;
use crate::front_door::hook_runtime::policy::{SessionActivation, reconcile_ahead};
use crate::hook_deferred_activation::StartupAdmission;
use crate::hook_definition_reads::hook_definition_reads;
use crate::hook_dispatch_composition::LaneHookOwners;
use crate::hook_handlers::session_start::terminal_owner::LocalCliProof;
use crate::hook_handlers::session_start::terminal_owner::native::ProvenPane;
use crate::hook_handlers::session_start::terminal_owner::native::reported_pane::PaneProbe;
use crate::hook_rule_queries::{HookRuleHost, HookRuleSessionQueries, HookRuleTaskQueries};
use crate::native_seat_repair::SystemProbe;

/// The help routing of a delivery that carries no prompt: the deferred start consults routing
/// only for a prompt, so nothing here is ever asked.
struct NotAPrompt;

impl HelpRouting for NotAPrompt {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
    }
}

/// The door resolves the project before it dispatches, so the dispatch reads none. A read that
/// happens anyway refuses the delivery.
pub(in crate::front_door::hook_execution) struct PinnedProject;

impl ProjectReads for PinnedProject {
    fn by_session_id<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn cached_session<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn active_session<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn recover_session<'a>(
        &'a self,
        _event: &'a HookEvent,
    ) -> BoxFut<'a, Result<Option<ProjectSession>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn checkouts<'a>(
        &'a self,
        _machine_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<ProjectCheckout>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn current_context(&self) -> BoxFut<'_, Result<Option<String>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }

    fn local_project<'a>(
        &'a self,
        _cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        Box::pin(async { Err(DispatchError::SeamUnavailable) })
    }
}

/// The handlers of every family no lane has bound: each allows its hook and writes nothing. A
/// start names the session the door bound, so its rule pass still runs for that session.
pub(in crate::front_door::hook_execution) struct UnboundHandlers {
    pub(in crate::front_door::hook_execution) session: Option<Uuid>,
}

impl HookHandlers for UnboundHandlers {
    fn has_handler(&self, _event_type: HookEventType) -> bool {
        true
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move {
            let mut response = HookResponse::default();
            if let Some(session) = self.session {
                let id = json!(session.to_string());
                event
                    .metadata
                    .insert("_platform_session_id".to_owned(), id.clone());
                response.metadata.insert("session_id".to_owned(), id);
            }
            Ok(response)
        })
    }

    fn handle_session_end<'a>(
        &'a self,
        _event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async { Ok(HookResponse::default()) })
    }

    fn handle_event<'a>(
        &'a self,
        _event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async { Ok(HookResponse::default()) })
    }
}

/// What one pass of a delivery dispatches with.
pub(in crate::front_door::hook_execution) struct DoorPass<'a> {
    pub delivery: &'a AdmittedHookDelivery,
    pub skipped_begin: &'a OnceLock<()>,
    pub launch_submission: &'a OnceLock<LaunchSubmission>,
    pub manager: &'a HookManager,
    pub pass: &'a RulePass,
    pub rows: &'a HookRows<'a>,
    /// Resolved by the door, and the only project the dispatch runs in.
    pub project: Uuid,
    /// The row the door bound.
    pub row: Option<&'a SessionRow>,
    /// Whether the rules may run for a session the dispatcher picks itself: the door bound none
    /// and the hook, which ran on the hub, named none by header.
    pub adopts: bool,
    /// Receives the row of the session the dispatcher picked.
    pub picked: &'a OnceLock<SessionRow>,
    pub agent: Option<&'a AgentClaims>,
    pub run: DeliveryRun,
    pub scope: EpochScope,
    pub deadline: Instant,
    /// Serve's completion hand-off for an ended managed run.
    pub completion: Option<&'a dyn gobby_agents::runs::completion::CompletionDelivery>,
}

/// What one dispatched pass answers.
pub(in crate::front_door::hook_execution) struct Dispatched {
    pub response: HookResponse,
    /// What the delivery's receipt must carry.
    pub staged: StagedEffects,
    /// The session the rules ran for; `None` when they ran for none, or did not run.
    pub session: Option<Uuid>,
    /// The session the live event's own pass ran for. A start that ended the delivery names the
    /// receipt's session but gives no verdict (hook_manager.py:488-506, :759-760).
    pub verdict: Option<Uuid>,
    /// What the feed shows of a hook that ran to its end. A held or stale hook shows nothing.
    pub exported: Option<HookResponse>,
}

/// Marks the live event among the held ones the dispatcher may replay before it.
pub(super) const LIVE_EVENT: &str = "_door_live_event";

/// What the live event's own rule pass left for the door.
#[derive(Default)]
struct LivePass {
    staged: StagedEffects,
    session: Option<Uuid>,
    /// A handler failed after the pass staged effects.
    handler_failed: bool,
    /// The pass began, which takes the marker off the live event.
    ran: bool,
    /// The session a start of this delivery was reconciled for.
    reconciled: Option<Uuid>,
    /// The live hook's answer as its observers see it.
    exported: Option<HookResponse>,
}

/// The delivery's rule driver as the dispatcher calls it: it lends the door's session helpers
/// and keeps the live event's staged effects for the door's receipt step. The dispatcher has no
/// receipt owner: it hands the door what the delivery staged outside this pass (a deferred
/// start, first-turn discovery), and the door settles both in its one receipt. A replayed
/// event's effects stay in its outcome, so the dispatcher's refusal still covers them.
///
/// The dispatcher also refuses a handler that fails after effects were staged, which it cannot
/// see here; [`CheckedHandlers`] keeps that case an error.
struct HeldEffects<'a> {
    inner: &'a dyn RuleDriver,
    pool: &'a Arc<Pool>,
    project: Uuid,
    rows: &'a HookRows<'a>,
    hub: Uuid,
    /// Where the pass's checkout and session folder helpers answer.
    host: HookRuleHost,
    bound: Option<Uuid>,
    adopts: bool,
    /// An agent run's tool runs only for a session ([`DeliveryRun`]).
    needs_session: bool,
    picked: &'a OnceLock<SessionRow>,
    /// The live event's [`LIVE_EVENT`] value.
    live_event: &'a Value,
    /// The operator tools registered when the pass started.
    classes: ToolClassPolicy,
    /// The activation a start's session is reconciled with ahead of its rules.
    activation: &'a dyn SessionActivation,
    /// The ledger the pass's composer states are read from.
    composer: Option<&'a tokio::sync::Mutex<ComposerLedger>>,
    scope: EpochScope,
    live: Mutex<LivePass>,
}

impl HeldEffects<'_> {
    /// Whether this delivery may run for `session`: the door's own row, or, where the door bound
    /// none and lets the dispatcher pick, a row on this hub, which the door then keeps as picked.
    /// A pick the door may adopt that is not a hub row refuses the delivery.
    async fn admit(&self, session: Uuid) -> Result<bool, DriverError> {
        if Some(session) == self.bound {
            return Ok(true);
        }
        if !self.adopts {
            return Ok(false);
        }
        let row = self.rows.get(session).await;
        let row = row
            .map_err(|_| DriverError::InputUnavailable)?
            .filter(|row| row.machine_id == self.hub)
            .ok_or(DriverError::InputUnavailable)?;
        let _ = self.picked.set(row);
        Ok(true)
    }

    /// Settles which session the live rules run for, by [`Self::admit`]. Any other pick runs the
    /// rules for no session, so nothing is written for it.
    async fn settle_session(&self, input: &mut DriverInput<'_>) -> Result<(), DriverError> {
        let Some(session) = input.session_id else {
            return Ok(());
        };
        if self.admit(session).await? {
            return Ok(());
        }
        input.session_id = None;
        input.session_binding = None;
        input.event.metadata.remove("_platform_session_id");
        input.event.metadata.remove("_platform_session_machine");
        Ok(())
    }

    /// Whether the live event's session still needs its one reconcile: the dispatcher picked it,
    /// so the door ran none, and no start of this delivery did. The repair writes, so it runs
    /// only within the picked row's own project. In another one the agent's limits stay unknown,
    /// and the tool check refuses a session that waits for them.
    fn reconciles_picked(&self, session: Uuid) -> bool {
        let Some(row) = self.picked.get().filter(|row| row.id == session) else {
            return false;
        };
        if self.bound.is_some() {
            return false;
        }
        if row.project_id != self.project {
            tracing::warn!(
                session_id = %session,
                "Session activation reconcile skipped: the session belongs to another project"
            );
            return false;
        }
        let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        live.reconciled != Some(session)
    }
}

/// A deferred start runs only for a session the live pass would run for.
impl StartupAdmission for HeldEffects<'_> {
    fn admits(&self, session: Uuid) -> BoxFut<'_, Result<bool, HandlerError>> {
        Box::pin(async move {
            self.admit(session)
                .await
                .map_err(|error| HandlerError::SeamUnavailable {
                    message: format!("deferred start admission: {error:?}"),
                })
        })
    }
}

impl RuleDriver for HeldEffects<'_> {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.evaluate_within(input, None)
    }

    fn evaluate_within<'a>(
        &'a self,
        mut input: DriverInput<'a>,
        budget: Option<&'a BlockingBudget>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let live = input.event.metadata.remove(LIVE_EVENT).as_ref() == Some(self.live_event);
            if live {
                self.live.lock().unwrap_or_else(PoisonError::into_inner).ran = true;
                self.settle_session(&mut input).await?;
            }
            let session = input.session_id;
            let event_type = input.event.event_type;
            if live
                && self.needs_session
                && session.is_none()
                && matches!(
                    event_type,
                    HookEventType::BeforeTool | HookEventType::PermissionRequest
                )
            {
                return Err(DriverError::AgentLimitsUnknown);
            }
            // A start reaches its rules only once its handler accepted it and settled its row
            // (ordering.rs refuses a blocked or unbound start first), and Python reconciles that
            // session then, ahead of the rules (hook_manager.py:570-586). Live or replayed, this
            // is the start's one reconcile; the door runs none before its handler. A live prompt
            // or tool call of a session the dispatcher picked has had none yet either.
            let start = event_type == HookEventType::SessionStart;
            if let Some(session) = session
                && (start
                    || (live
                        && matches!(
                            event_type,
                            HookEventType::BeforeAgent | HookEventType::BeforeTool
                        )
                        && self.reconciles_picked(session)))
            {
                if start {
                    let mut pass = self.live.lock().unwrap_or_else(PoisonError::into_inner);
                    pass.reconciled = Some(session);
                }
                reconcile_ahead(
                    self.activation,
                    &*input.event,
                    session,
                    Some(self.project),
                    Some(self.scope),
                    input.deadline,
                )
                .await;
            }
            // The pass's session and task helpers read the hub's rows within the resolved
            // project.
            let definitions = hook_definition_reads(Arc::clone(self.pool));
            let local_project_context = input.checkout_origin == EpochScope::Local
                && input
                    .session_binding
                    .as_ref()
                    .is_some_and(|binding| binding.machine_id == self.hub);
            let mut helpers = HookRuleHelperQueries::new(
                HookRuleSessionQueries::new(self.pool, ProjectScope::Confined(self.project))
                    .with_local_project_context(local_project_context)
                    .with_composer(self.composer)
                    .with_host(self.host.clone()),
                definitions(),
            );
            let mut tasks =
                HookRuleTaskQueries::new(self.pool, ProjectScope::Confined(self.project));
            let supports_model_context = hook_supports_model_context(
                input.event.source.as_str(),
                input.event.event_type.as_str(),
                &Value::Object(input.event.metadata.clone()),
            );
            let DriverInput {
                event,
                session_id,
                session_binding,
                project,
                checkout_origin,
                deadline,
                admission,
                ownership,
                ..
            } = input;
            let mut outcome = self
                .inner
                .evaluate_within(
                    DriverInput {
                        event,
                        supports_model_context,
                        session_id,
                        session_binding,
                        project,
                        checkout_origin,
                        tool_classes: &self.classes,
                        deadline,
                        admission: &mut *admission,
                        ownership,
                        session_queries: Some(&mut helpers),
                        task_queries: Some(&mut tasks),
                    },
                    budget,
                )
                .await?;
            if live {
                let mut pass = self.live.lock().unwrap_or_else(PoisonError::into_inner);
                pass.session = session;
                // Effects of a pass that ran for no session belong to nobody. A bound pass's stay
                // in the outcome, so the dispatcher merges them once, before the handler's; the
                // copy only tells a failing handler that the pass staged.
                if session.is_some() {
                    pass.staged = outcome.staged_effects.clone();
                } else {
                    outcome.staged_effects = StagedEffects::default();
                }
                // The native driver has already written these.
                outcome.eager_changes.clear();
            }
            Ok(outcome)
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        self.inner.outcome_snapshot()
    }
}

/// The delivery's response observers. They also keep what the live hook's end exported, which
/// leaves out a rewrite only the CLI may read; a replayed event's end is not the hook's.
struct CompletedObservers<'a> {
    lanes: &'a Lanes,
    inner: &'a dyn ResponseObservers,
    live_event: &'a Value,
    live: &'a Mutex<LivePass>,
}

impl ResponseObservers for CompletedObservers<'_> {
    /// A help prompt's pass context is not delivered: it waits for the next work turn
    /// (event_enrichment.py:130-134). The installed routing decides what is a help prompt.
    fn enrich<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a mut HookResponse,
        workflow_context: &'a [ContextPart],
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            let prompt = (event.event_type == HookEventType::BeforeAgent
                && !workflow_context.is_empty())
            .then(|| event.data.get("prompt").and_then(Value::as_str))
            .flatten();
            let help = match prompt {
                Some(prompt) => self
                    .lanes
                    .help_routing()
                    .await
                    .help_prefix(prompt)
                    .is_some(),
                None => false,
            };
            let context: &[ContextPart] = if help { &[] } else { workflow_context };
            self.inner.enrich(event, response, context).await
        })
    }

    fn broadcast<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> BoxFut<'a, Result<(), DispatchError>> {
        let mut pass = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if pass.ran || event.metadata.get(LIVE_EVENT) == Some(self.live_event) {
            pass.exported = Some(response.clone());
        }
        drop(pass);
        self.inner.broadcast(event, response)
    }
}

/// The delivery's handlers as the dispatcher calls them. A handler that fails after the live
/// rule pass staged effects fails the dispatch, so no receipt carries them.
struct CheckedHandlers<'a> {
    inner: &'a dyn HookHandlers,
    live: &'a Mutex<LivePass>,
}

impl CheckedHandlers<'_> {
    fn check(
        &self,
        result: Result<HookResponse, HandlerError>,
    ) -> Result<HookResponse, HandlerError> {
        if result.is_err() {
            let mut pass = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            pass.handler_failed = pass.staged != StagedEffects::default();
        }
        result
    }
}

impl HookHandlers for CheckedHandlers<'_> {
    fn has_handler(&self, event_type: HookEventType) -> bool {
        self.inner.has_handler(event_type)
    }

    fn handle_session_start<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move { self.check(self.inner.handle_session_start(event).await) })
    }

    fn handle_session_end<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move { self.check(self.inner.handle_session_end(event).await) })
    }

    fn handle_event<'a>(
        &'a self,
        event: &'a mut HookEvent,
    ) -> BoxFut<'a, Result<HookResponse, HandlerError>> {
        Box::pin(async move { self.check(self.inner.handle_event(event).await) })
    }
}

impl Lanes {
    /// Dispatches one pass of an admitted delivery: its rules, its blocking webhooks, then its
    /// handler.
    pub(in crate::front_door::hook_execution) async fn dispatch(
        &self,
        door: DoorPass<'_>,
        event: &mut HookEvent,
        admission: &mut dyn AdmissionRelease,
    ) -> Result<Dispatched, DispatchError> {
        let DoorPass {
            delivery,
            skipped_begin,
            launch_submission,
            manager,
            pass,
            rows,
            project,
            row,
            adopts,
            picked,
            agent,
            run,
            scope,
            deadline,
            completion,
        } = door;
        let bound = row.map(row_binding);
        // Built first: the delivery's blocking budget covers the repair below too.
        let rules = self
            .rule_driver(&*pass.driver, rows, agent)
            .matching_no_row(run.matches_no_row);
        // Python reconciles only a session with a platform id (session_activation.py:136-142);
        // the repair writes, so it runs only for the bound row's own project. A start is
        // reconciled after its handler instead, by the rules it reaches ([`HeldEffects`]).
        if event.event_type != HookEventType::SessionStart
            && let Some(own) = bound.as_ref().filter(|row| row.project_id == project)
        {
            reconcile_ahead(
                &*pass.activation,
                event,
                own.session_id,
                Some(project),
                Some(scope),
                deadline,
            )
            .await;
        }
        let session = bound.map(|row| row.session_id);
        // The dispatcher keeps this id only for a row the admitted machine owns.
        event.metadata.remove("_platform_session_id");
        if let Some(id) = session {
            event
                .metadata
                .insert("_platform_session_id".to_owned(), json!(id.to_string()));
        }
        let mut live_event = json!({"id": Uuid::new_v4().to_string()});
        if matches!(scope, EpochScope::Local)
            && event.event_type == HookEventType::SessionStart
            && event.source == SessionSource::Claude
            && event.data.get("source").and_then(Value::as_str) == Some("compact")
            && let Some(peer) = delivery.caller().peer.as_ref()
            && let Some(proof) = LocalCliProof::from_verified_peer(peer).await
        {
            // A held start keeps its own process witness for the read-only compact match.
            live_event["compact_seat"] = json!({"pid": proof.pid, "birth": proof.birth.created_at});
        }
        event
            .metadata
            .insert(LIVE_EVENT.to_owned(), live_event.clone());
        let held = HeldEffects {
            inner: &rules,
            pool: &self.handles.pool,
            project,
            rows,
            hub: self.handles.hub,
            host: HookRuleHost {
                machine: self.handles.hub,
                workspaces: self.handles.home.join("agents_workspaces"),
            },
            bound: session,
            adopts,
            needs_session: run.needs_session,
            picked,
            live_event: &live_event,
            classes: pass.tools.tool_classes(),
            activation: &*pass.activation,
            composer: pass.composer.as_deref(),
            scope,
            live: Mutex::default(),
        };
        let webhooks = rules.webhooks();
        let native = DoorHandlers {
            delivery,
            live_event: &live_event,
            skipped_begin,
            launch_submission,
            lanes: self,
            rows,
            bound: row,
            picked,
            project,
            local: matches!(scope, EpochScope::Local),
            scope,
            shutting_down: self.handles.stop.in_progress(),
            deadline,
            completion,
            rest: UnboundHandlers { session },
        };
        let handlers = CheckedHandlers {
            inner: &native,
            live: &held.live,
        };
        let transcript = self.compaction.transcript();
        // A deferred start runs on the delivery's own driver and webhooks, within its one budget.
        // Only a prompt's start asks whether it is a help prompt, so only a prompt reads the
        // installed routing, as enrichment does.
        let help: Arc<dyn HelpRouting + Send + Sync> =
            if event.event_type == HookEventType::BeforeAgent {
                self.help_routing().await
            } else {
                Arc::new(NotAPrompt)
            };
        // Only a local delivery's peer can prove the terminal a deferred start settles, or the
        // pane a live hook binds.
        let peer = delivery
            .caller()
            .peer
            .clone()
            .filter(|_| matches!(scope, EpochScope::Local));
        let handles = &self.handles;
        let status = status_sink_from(
            Arc::clone(&handles.publisher),
            Some(Arc::clone(&handles.status)),
            Some(Arc::clone(&handles.activity)),
        );
        let pane = ProvenPane::new(
            self.session_start()
                .terminal_store(status, self.turns_arc()),
            PaneProbe::configured(
                Arc::new(SystemProbe),
                &handles.config.borrow().active_values,
            ),
            peer.clone(),
            delivery.caller().revived,
        );
        let startup = deferred_startup(
            &self.handles,
            self.session_start(),
            DeferredDelivery {
                rules: Arc::clone(&pass.driver),
                tools: Arc::clone(&pass.tools),
                help,
                peer,
                processor: self
                    .processor()
                    .cloned()
                    .filter(|_| matches!(scope, EpochScope::Local)),
            },
            self.webhooks(),
            self.agent_instructions(),
            self.startup_claim_commit(),
            self.turns_arc(),
        );
        let deferral = startup.for_delivery(&held, &webhooks, &held, rows);
        let mut composition = self.composition(DeliveryOwners {
            rows,
            project: PassProject::Project(project),
            terminal: &DoorTerminal,
            refs: None,
            project_reads: &PinnedProject,
            health: &DoorHealth,
            transcript: &*transcript,
            deferred: &deferral,
            handlers: &handlers,
            rules: &held,
            mcp_registry: None,
        });
        composition.webhooks = &webhooks;
        let observers = CompletedObservers {
            lanes: self,
            inner: composition.observers,
            live_event: &live_event,
            live: &held.live,
        };
        composition.observers = &observers;
        let epoch = self.handles.config.borrow().clone();
        let folders = TranscriptFolders::new(&self.handles.user_home, Some(&epoch));
        let owners = LaneHookOwners {
            route: delivery.route,
            // Only a local hook's transcript is this host's to read.
            processor: self
                .processor()
                .map(|processor| &**processor)
                .filter(|_| matches!(scope, EpochScope::Local)),
            activity_pulse: &self.handles.activity,
            transcript_folders: &folders,
            automatic_terminal_repair: Some(self.terminal_repair.get()),
            proven_pane: Some(&pane),
            thread_seat: delivery.caller().seat,
        };
        let mut carried = StagedEffects::default();
        let after_tool = event.event_type == HookEventType::AfterTool;
        let own_start = event.event_type == HookEventType::SessionStart;
        let response = composition
            .dispatch_with_lane_owners(
                manager,
                AdmittedDelivery {
                    event,
                    // The door prepares the one receipt, after it has rendered the answer.
                    receipt_delivery_id: None,
                    scope,
                    caller: Some(HookCallerScope::Project {
                        caller_project: project,
                        admitted_project: Some(project),
                    }),
                    received_at: OffsetDateTime::now_utc(),
                    deadline,
                    admission,
                },
                owners,
                &mut carried,
            )
            .await;
        let pass = std::mem::take(&mut *held.live.lock().unwrap_or_else(PoisonError::into_inner));
        // A failed after-tool handler answers as it does without staged effects, so the hook stays
        // queued. The effects are dropped here, and the replay stages them again.
        if pass.handler_failed && !after_tool {
            return Err(DispatchError::Rule(DriverError::SeamUnavailable));
        }
        let response = response?;
        // The CLI's own start has finished once its rules ran, or once its handler blocked it.
        if own_start
            && (pass.session.is_some()
                || matches!(response.decision, HookDecision::Block | HookDecision::Deny))
        {
            rows.finish_start();
        }
        let session = receipt_session(pass.session, deferral.started(), &carried)?;
        Ok(Dispatched {
            response,
            // The dispatcher hands out the startup pass's effects, then the rule pass's, then the
            // handler's, each winning over the last.
            staged: carried,
            session,
            verdict: pass.session,
            exported: pass.exported,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: Uuid = Uuid::from_u128(1);
    const START: Uuid = Uuid::from_u128(2);

    fn startup() -> StagedEffects {
        StagedEffects {
            session_variables: Some(json!({"startup_marker": 1})),
            ..StagedEffects::default()
        }
    }

    fn refused(outcome: Result<Option<Uuid>, DispatchError>) -> bool {
        matches!(
            outcome,
            Err(DispatchError::Rule(DriverError::SeamUnavailable))
        )
    }

    #[test]
    fn two_sessions_in_one_delivery_refuse_it() {
        assert!(refused(receipt_session(
            Some(LIVE),
            Some(START),
            &startup()
        )));
        assert!(refused(receipt_session(
            Some(LIVE),
            Some(START),
            &StagedEffects::default()
        )));
    }

    #[test]
    fn startup_effects_with_no_session_refuse_and_are_never_dropped() {
        assert!(refused(receipt_session(None, None, &startup())));
    }

    #[test]
    fn the_receipt_goes_to_the_live_pass_or_the_start_that_ended_the_delivery() {
        let none = StagedEffects::default();
        assert!(matches!(
            receipt_session(Some(LIVE), Some(LIVE), &startup()),
            Ok(Some(LIVE))
        ));
        assert!(matches!(
            receipt_session(None, Some(START), &startup()),
            Ok(Some(START))
        ));
        assert!(matches!(
            receipt_session(Some(LIVE), None, &none),
            Ok(Some(LIVE))
        ));
        assert!(matches!(receipt_session(None, None, &none), Ok(None)));
    }
}

//! The adapter execution binding: one admitted Claude, Codex, Grok, Droid or AGY delivery
//! through its adapter, the hook's project and session, and the rule pass (Python's
//! `adapter.handle_native(payload, hook_manager)`).
//!
//! Every read binds the admitted machine. A missing piece answers `Unavailable`, so the
//! door fails closed instead of treating it as an allow that skips the rule pass.

use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::path::{Component, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use gobby_core::admission::AgentClaims;
use gobby_core::family::{Extensions, FamilyContext};
use gobby_core::files_home::RelPath;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::telemetry::Telemetry;
use gobby_ingress::adapter_execution::{
    AdapterExecutionError, AdapterOutcome, AdmittedDelivery, AnswerHold, InteractionAuthority,
    PendingHold,
};
use gobby_ingress::adapters::agy::{
    self, AgyDispatches, explicit_invocation_zero, merge_start, strip_force_continue,
    strip_unbudgeted_force_continue,
};
use gobby_ingress::adapters::capabilities::is_tool_decision;
use gobby_ingress::adapters::claude::{is_post_tool, spill_path};
use gobby_ingress::adapters::droid;
use gobby_ingress::adapters::grok::names_overflow;
use gobby_ingress::adapters::{AdapterKind, select};
use gobby_ingress::encodes_denial;
use gobby_ingress::envelope::Envelope;
use gobby_ingress::handlers::agent::messages::PendingMessageReservations;
use gobby_ingress::pipeline::ordering::HookManager;
use gobby_ingress::pipeline::receipt::{
    AgyTurnBudget, ReceiptPreparation, UnboundReceiptPreparation,
};
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_sessions::model::SessionRow;
use gobby_sessions::processor::Processor;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_terminals::WorkspaceRead;
use gobby_workflows::engine::driver::AdmissionRelease;
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use super::hook_runtime::policy::status_sink;
use crate::lifecycle::stop::control::EndHold;
use crate::nodes::hooks::claude_saved_results::{read_saved_result, saved_result_limit};
use crate::nodes::hooks::codex_observations::CodexObservationLimits;

mod answer;
mod archived_call;
mod binding_reads;
mod failures;
pub mod lanes;
mod lifecycle_route;
mod origin;
mod pending_messages;
mod ports;
pub(crate) mod replay;
mod replay_evidence;
mod run_session;
mod session_claim;
mod steps;
mod window_notice;

use answer::{LaneHold, broadcast};
use binding_reads::{bound_session, proven_session};
pub use failures::project_error;
use failures::{failed, failed_pass, registration_error, unavailable};
use lanes::{ClearScan, LaneHandles, Lanes, SweepMode};
pub use ports::{
    AgyBrainRoot, ClaudeProjectsRoot, CodexObservationsFactory, CodexObservationsPort,
    CwdMarkerCheckouts, DroidSessionsRoot, GrokSessionsRoot, ReceiptStore, RulePass,
    UnboundCheckoutBackend, agy_brain_root, claude_projects_root, droid_sessions_root,
    grok_sessions_root, receipt_store, session_codex_observations,
};
use replay::Detached;
use session_claim::{Attribution, HookCaller, ProvenClaim, attributed_session, claim};
pub(super) use steps::row_binding;
use steps::{CodexReads, GrokOverflow, TranscriptRead, Translator, forces_continue};

/// The adapter execution binding over the daemon's handles.
pub struct HookExecution {
    context: FamilyContext,
    door: OnceLock<DoorLanes>,
    mailbox_reservations: PendingMessageReservations,
}

/// What every delivery of one door shares: the lanes, and the manager that remembers a held
/// compaction between deliveries.
struct DoorLanes {
    lanes: Arc<Lanes>,
    manager: HookManager,
}

fn build_lanes(
    handles: &LaneHandles,
    labels: Option<Arc<WorkspaceRead>>,
    launch_attention: Option<Arc<crate::wake_host::NativeAttentionHost>>,
) -> Lanes {
    Lanes::build(handles.clone(), None)
        .announcing_labels(labels)
        .with_launch_attention(launch_attention)
}

/// Registers the door's lanes during serve startup when native processor ownership is selected.
pub(crate) fn registered_processor(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
) -> Result<Arc<Processor>, &'static str> {
    if extensions.get::<Lanes>().is_none() {
        let handles = extensions
            .get::<LaneHandles>()
            .ok_or("missing processor ports")?;
        let lanes = build_lanes(&handles, extensions.get(), extensions.get());
        extensions.insert(lanes);
    }
    let lanes = extensions.get::<Lanes>().ok_or("missing processor lanes")?;
    if !Arc::ptr_eq(pool, &lanes.handles().pool) {
        return Err("processor lanes use a different serve pool");
    }
    lanes
        .processor()
        .cloned()
        .ok_or("missing registered processor")
}

fn merge_rendered_mail_effects(staged: &StagedEffects, mail: &StagedEffects) -> StagedEffects {
    let mut merged = staged.merge(mail);
    if let Some(mail_ids) = mail.grok_context_ids.as_ref().and_then(Value::as_array) {
        // Both the represented turn context and the rendered mail share this receipt.
        let represented_ids = staged
            .grok_context_ids
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        let mut seen = HashSet::new();
        let ids = represented_ids
            .chain(mail_ids)
            .filter_map(Value::as_str)
            .filter(|id| seen.insert(*id))
            .map(|id| Value::String(id.to_owned()))
            .collect();
        merged.grok_context_ids = Some(Value::Array(ids));
    }
    merged
}

impl HookExecution {
    pub fn new(context: FamilyContext) -> Self {
        Self {
            context,
            door: OnceLock::new(),
            mailbox_reservations: PendingMessageReservations::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn shares_lanes(&self, lanes: &Arc<Lanes>) -> bool {
        self.door()
            .is_some_and(|door| Arc::ptr_eq(&door.lanes, lanes))
    }

    /// The door's lanes, built by the first delivery that finds serve's handles.
    fn door(&self) -> Option<&DoorLanes> {
        if let Some(door) = self.door.get() {
            return Some(door);
        }
        let lanes = match self.context.extension::<Lanes>() {
            Some(lanes) => lanes,
            None => {
                let handles = self.context.extension::<LaneHandles>()?;
                return Some(self.door.get_or_init(|| DoorLanes {
                    lanes: Arc::new(build_lanes(
                        &handles,
                        self.context.extension(),
                        self.context.extension(),
                    )),
                    manager: HookManager::default(),
                }));
            }
        };
        Some(self.door.get_or_init(|| DoorLanes {
            lanes,
            manager: HookManager::default(),
        }))
    }

    /// Runs one delivery. A session end that a stop still waits for at its bound is dropped
    /// there and answers `Unavailable`, so it settles nothing and is replayed.
    async fn adapt(
        &self,
        delivery: AdmittedDelivery,
        mode: SweepMode,
        proven: &mut Option<ProvenClaim>,
        replay: Option<Detached>,
    ) -> Result<AdapterOutcome, AdapterExecutionError> {
        let stop = self.door().map(|door| &door.lanes.handles().stop);
        // Outlives the delivery's future, so the stop waits until all of it is gone.
        let end = OnceLock::new();
        let cut = async {
            match stop {
                Some(stop) => stop.ends_cut().await,
                None => std::future::pending().await,
            }
            // Any other delivery runs on.
            if end.get().is_none() {
                std::future::pending().await
            }
        };
        tokio::select! { biased;
            () = cut => Err(unavailable("the daemon stopped before the session end finished")),
            outcome = self.adapt_admitted(delivery, mode, proven, replay, &end) => outcome,
        }
    }

    /// `end` holds the stop from before a session end's first rule until the delivery is over.
    async fn adapt_admitted(
        &self,
        delivery: AdmittedDelivery,
        mode: SweepMode,
        proven: &mut Option<ProvenClaim>,
        replay: Option<Detached>,
        end: &OnceLock<EndHold>,
    ) -> Result<AdapterOutcome, AdapterExecutionError> {
        let closes_archived = matches!(replay, Some(Detached::CloseArchived(_)));
        let (hub, admitted_machine) = origin::bind(delivery.hub, delivery.scope)?;
        let AdmittedDelivery {
            mut envelope,
            admitted_header,
            live_decision_id,
            platform_session_id,
            verified_agent,
            key_machine,
            agent_run,
            replayed,
            peer,
            scope,
            hub: _,
            deadline,
            interaction_authority,
            mut admission,
        } = delivery;
        let source = envelope.source.clone();
        let kind = match select(&source) {
            Some(
                kind @ (AdapterKind::ClaudeCode
                | AdapterKind::CodexHooks
                | AdapterKind::Droid
                | AdapterKind::Grok
                | AdapterKind::Agy),
            ) => kind,
            _ => return Err(unavailable(format!("no adapter execution for {source}"))),
        };
        let pass = self
            .context
            .extension::<RulePass>()
            .ok_or_else(|| unavailable("no rule pass is bound"))?;
        let pool = self
            .context
            .serve_pool()
            .ok_or_else(|| unavailable("no hub database pool is bound"))?;
        // The session family's own sink; it exists exactly when the pool does.
        let sink = status_sink(&self.context)
            .ok_or_else(|| unavailable("no hub database pool is bound"))?;
        let rows = HookRows::new(&pool, &sink, None, hub)
            .with_ghost_wait(&self.context.config_epoch().active_values);
        let live = mode == SweepMode::Live && !replayed && scope == EpochScope::Local;
        if live {
            self.note_codex_hook(&rows, hub, &envelope).await;
        }
        let caller = HookCaller {
            scope,
            key_machine: key_machine.as_deref(),
            agent_run,
            verified_run: verified_agent
                .as_ref()
                .is_some_and(|agent| agent.agent_run_id.is_some()),
            names_session: platform_session_id.is_some(),
            peer: peer.as_ref(),
        };
        // Python lets a replayed hook's rules call (recorded difference).
        let matches_no_row = replayed || (caller.agent_run && !caller.verified_run);
        let mut seat = None;
        let mut launch_run = None;
        let scan = ClearScan::default();
        let Attribution {
            session: platform_session_id,
            proven: proven_session_id,
        } = if replay.is_some() {
            Attribution {
                session: platform_session_id,
                proven: false,
            }
        } else {
            let agent = verified_agent.as_ref();
            let header = platform_session_id.as_deref();
            let moved = run_session::admit(&pool, &rows, &caller, agent, header, &envelope).await?;
            if scope == EpochScope::Local
                && !replayed
                && peer.is_some()
                && moved.is_none()
                && crate::hook_inbox_drain::provider_session_id(Some(&envelope.input_data))
                    .is_some()
            {
                // Run admission has checked the named provider conversation against the
                // verified capability. A header without that capability contributes nothing.
                launch_run = agent.and_then(|claims| {
                    Some(replay_evidence::AdmittedLaunchRun {
                        run: claims.agent_run_id.as_ref()?.parse().ok()?,
                        session: claims.session_id.parse().ok()?,
                        machine: claims.machine_id.parse().ok()?,
                        project: claims.project_id.parse().ok()?,
                        source: envelope.source.clone(),
                    })
                });
            }
            // Only Claude's compact start is held, under its conversation.
            if let Some(moved) = moved
                && kind == AdapterKind::ClaudeCode
                && let Some(door) = self.door()
            {
                door.manager
                    .carry_compaction(&moved.from, &moved.to, moved.project);
            }
            let lane = self.door().map(|door| door.lanes.session_start());
            (*proven, seat) = claim(&pool, &rows, lane, &caller, &scan, &mut envelope).await?;
            attributed_session(
                &pool,
                &rows,
                verified_agent.as_ref(),
                platform_session_id,
                &envelope.input_data,
            )
            .await?
        };
        let mutation_scope = replay.and_then(|replay| replay.binding().mutation_scope());
        let replay_row = match mutation_scope {
            Some(scope) => Some(replay::scoped_row(&rows, scope).await?),
            None => None,
        };
        if let Some(row) = &replay_row {
            replay::admit_replayed_start(&pool, self.context.home(), row, &envelope).await?;
        }
        let tool_decision = is_tool_decision(&source, &envelope.hook_type);
        if !tool_decision
            && !closes_archived
            && let Some(door) = self.door()
            && let Err(error) = door.lanes.receipt_sweep().sweep(&scope, mode).await
        {
            tracing::warn!(target: "gobby.hooks", %error, "receipt sweep failed");
        }
        let codex = match kind {
            AdapterKind::CodexHooks => {
                let port = self
                    .context
                    .extension::<CodexObservationsPort>()
                    .ok_or_else(|| unavailable("no Codex observations are bound"))?;
                let transcripts = self
                    .context
                    .extension::<TranscriptHost>()
                    .ok_or_else(|| unavailable("no transcript service is bound"))?;
                Some(CodexReads {
                    port,
                    permits: Arc::clone(transcripts.permits()),
                    limits: CodexObservationLimits::from_values(
                        &self.context.config_epoch().active_values,
                    ),
                })
            }
            _ => None,
        };
        let header = platform_session_id.clone();
        // Codex observations are built to translate, so a Codex row is checked before the
        // event exists, on the id the adapter copies into it.
        let codex_row = if codex.is_some() {
            let external_id = envelope
                .input_data
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if replay.is_some() {
                replay_row.clone().filter(|row| {
                    row.external_id == external_id && row.source == SessionSource::Codex.as_str()
                })
            } else {
                bound_session(
                    &rows,
                    header.as_deref(),
                    admitted_machine,
                    &external_id,
                    SessionSource::Codex,
                )
                .await
            }
        } else {
            None
        };
        let saved_result = match kind {
            AdapterKind::ClaudeCode if is_post_tool(&envelope.hook_type) => {
                let agent = verified_agent.as_ref();
                self.saved_result(&rows, hub, agent, scope, &envelope.input_data)
                    .await
            }
            _ => Err(refused_read()),
        };
        let overflow = match kind {
            AdapterKind::Grok => {
                let agent = verified_agent.as_ref();
                self.overflow(&rows, hub, agent, scope, &envelope).await
            }
            _ => None,
        };
        let (overflow, overflow_permit) = overflow.unzip();
        let transcript = self
            .transcript(
                &rows,
                hub,
                scope,
                header.as_deref(),
                kind,
                &envelope.input_data,
            )
            .await;
        let (transcript, transcript_permit) = transcript.unzip();
        let mut delivery_caller =
            replay_evidence::DeliveryCaller::new(peer, proven.as_ref(), seat, scan);
        if scope == EpochScope::Local
            && delivery_caller.peer.is_some()
            && launch_run.is_none()
            && let Some(claim) = proven.as_ref()
        {
            delivery_caller.cli_launch_run = claim.launch_run(&pool, &rows, hub).await;
        }
        delivery_caller.launch_run = launch_run;
        let adapter = Arc::new(Translator {
            kind,
            saved_result,
            overflow,
            transcript,
            envelope,
            admitted_header,
            live_decision_id,
            platform_session_id,
            scope,
            codex,
            hub,
            row: codex_row,
            caller: delivery_caller,
            telemetry: Telemetry::global(),
        });
        let empty = AdapterOutcome {
            response: Map::new(),
            evaluated: false,
            credential: None,
            hold: None,
            notice: None,
        };
        let translated = adapter
            .translate(
                overflow_permit.or(transcript_permit),
                tool_decision && !replayed,
                closes_archived,
            )
            .await?;
        let translated = match translated {
            Ok(translated) => translated,
            Err(_) if closes_archived => {
                let session = replay.and_then(|archived| archived.binding().session);
                archived_call::log_unparsable(session.map(|session| session.id));
                return Ok(empty);
            }
            Err(cause) => {
                // The door sends a denial as final although no rule pass evaluated it.
                let response = adapter
                    .render_answer(cause.denial())
                    .map_err(|_| unavailable("the denial could not be rendered"))?;
                return Ok(AdapterOutcome { response, ..empty });
            }
        };
        let Some(event) = translated else {
            if closes_archived {
                archived_call::log_unproven("envelope");
            }
            return Ok(empty);
        };
        let (start, mut event) = match adapter.dispatches(event) {
            AgyDispatches::None => {
                if closes_archived {
                    archived_call::log_unproven("envelope");
                }
                return Ok(empty);
            }
            AgyDispatches::One(event) => (None, event),
            AgyDispatches::Pair { start, original } => (Some(start), original),
        };
        if closes_archived {
            let (Some(door), Some(scope)) = (self.door(), mutation_scope) else {
                return Err(unavailable("no hook lanes are bound"));
            };
            archived_call::close(door.lanes.handles(), scope, &event, deadline)
                .await
                .map_err(|error| unavailable(error.to_string()))?;
            return Ok(empty);
        }
        if event.event_type == HookEventType::SessionEnd
            && let Some(door) = self.door()
        {
            let stop = &door.lanes.handles().stop;
            let held = stop
                .hold_end()
                .ok_or_else(|| unavailable("the daemon is stopping"))?;
            end.get_or_init(|| held);
        }
        let (mut delivery, delivery_id) =
            replay_evidence::AdmittedHookDelivery::project(&adapter, replayed);
        delivery.mutation_scope = mutation_scope;
        // Both prebuilt lanes and lanes built on first use receive this delivery.
        if !replayed && event.event_type == HookEventType::AfterTool && scope == EpochScope::Local {
            delivery.edit_trigger = self.context.extension();
        }
        let binding = PassBinding {
            delivery: &delivery,
            rows: &rows,
            pool: &pool,
            pass: &pass,
            adapter: &adapter,
            hub,
            scope,
            admitted_machine,
            header: header.as_deref(),
            proven_header: proven_session_id,
            agent: verified_agent.as_ref(),
            matches_no_row,
            deadline,
        };
        // agy.py:146-204: the start pass leaves the delivery's admission to the original's.
        let started = match start {
            Some(mut start) => Some(self.pass(&binding, &mut start, &mut Held).await?),
            None => None,
        };
        let Passed {
            response: mut decision,
            staged: mut staged_effects,
            session: session_id,
            verdict,
            skipped_begin,
            launch_submission,
            row,
            exported,
        } = self.pass(&binding, &mut event, &mut *admission).await?;
        let mut receipt_owner = session_id;
        if let Some(Passed {
            response: start,
            staged: start_effects,
            session: start_session,
            ..
        }) = started
        {
            receipt_owner = replay_evidence::carry_paired_start(
                receipt_owner,
                start_session,
                &start,
                start_effects,
                &mut staged_effects,
            )
            .map_err(|error| unavailable(error.to_string()))?;
            decision = merge_start(start, decision);
        }
        if let (Some(exported), Some(door)) = (exported, self.door()) {
            broadcast(&door.lanes, scope, hub, row.as_ref(), &event, &exported).await;
        }
        let store = self.context.extension::<ReceiptStore>();
        // A stale prompt or detached replay leaves queued context for the next live turn.
        let carrier = receipt_owner
            .filter(|_| !replayed && !skipped_begin && delivery_id.is_some() && store.is_some());
        let recipient = carrier.zip(row.as_ref()).filter(|(session, row)| {
            live && *session == row.id
                && (verified_agent.as_ref().is_some_and(|agent| {
                    Uuid::parse_str(&agent.machine_id).ok() == Some(row.machine_id)
                        && Uuid::parse_str(&agent.project_id).ok() == Some(row.project_id)
                        && (Uuid::parse_str(&agent.session_id).ok() == Some(row.id)
                            || (proven_session_id
                                && header.as_deref().and_then(|id| Uuid::parse_str(id).ok())
                                    == Some(row.id)))
                }) || proven.as_ref().is_some_and(|claim| claim.matches_row(row)))
        });
        let mut mail = if let Some((recipient, _)) = recipient {
            pending_messages::Delivery::prepare(
                &self.context,
                &pool,
                &self.mailbox_reservations,
                &lanes::HubSessionRefs {
                    pool: Arc::clone(&pool),
                },
                hub,
                recipient,
                &event,
            )
            .await
        } else {
            None
        };
        let carrier_pool = carrier.map(|id| (id, &*pool));
        let enriched = if let Some(mail) = &mail {
            let mut with_mail = decision.clone();
            mail.add_to(&mut with_mail);
            match adapter.render_decision(with_mail, carrier_pool).await {
                Ok(rendered)
                    if rendered.context_shown
                        && mail.appeared_in(event.source, &rendered.response)
                        && pending_messages::open(&self.context)
                        && mail.pin() =>
                {
                    Some(rendered)
                }
                _ => None,
            }
        } else {
            None
        };
        let allowed = decision.decision == HookDecision::Allow;
        let rendered = match enriched {
            Some(rendered) => {
                if let Some(mail) = &mail {
                    staged_effects = merge_rendered_mail_effects(&staged_effects, &mail.effects());
                }
                rendered
            }
            None => {
                mail = None;
                adapter
                    .render_decision(decision.clone(), carrier_pool)
                    .await?
            }
        };
        staged_effects = rendered.carried(staged_effects);
        let mut response = rendered.response;
        let agy_turn_budget = if kind == AdapterKind::Agy
            && scope == EpochScope::Local
            && mode == SweepMode::Live
            && !replayed
        {
            if adapter.envelope.hook_type == "PreInvocation"
                && adapter
                    .envelope
                    .input_data
                    .as_object()
                    .is_some_and(explicit_invocation_zero)
            {
                Some(AgyTurnBudget::Start)
            } else if forces_continue(&response) {
                Some(AgyTurnBudget::Continue)
            } else {
                None
            }
        } else {
            None
        };
        let receipt_session = receipt_owner.map(|id| id.to_string());
        let request = replay_evidence::receipt_request(
            scope,
            receipt_session.as_deref().zip(delivery_id.as_deref()),
            agy_turn_budget,
            &staged_effects,
            tool_decision,
            skipped_begin,
        );
        let port = store.as_ref().map_or(
            &UnboundReceiptPreparation as &dyn ReceiptPreparation,
            |store| store.0.as_ref(),
        );
        let (receipt, shown_mail) = match (request, recipient, mail.is_some()) {
            (Some(request), Some((session, row)), true) => {
                let binding = (
                    session,
                    HookMutationScope {
                        machine_id: row.machine_id,
                        project_id: row.project_id,
                    },
                );
                replay::prepare_mailbox_receipt(port, request, binding, &|| {
                    pending_messages::open(&self.context)
                })
                .await?
            }
            (request, _, _) => (
                replay::prepare_receipt(port, request, mutation_scope).await?,
                false,
            ),
        };
        if !shown_mail && mail.is_some() {
            mail = None;
            response = adapter
                .render_decision(decision, carrier_pool)
                .await?
                .response;
        }
        // receipt_redelivery.py:113-148: a marker stands only within a counted budget. Python
        // also keeps one on a receipt without a count (recorded difference). A fresh Stop
        // whose count is unknown keeps its refusal, as in Python, until AGY's own number of it
        // reaches the limit.
        if kind == AdapterKind::Agy {
            let count = receipt
                .as_ref()
                .and_then(|receipt| receipt.force_continue_count);
            // The store counts every charge except one for an envelope it already recorded.
            let recorded = agy_turn_budget == Some(AgyTurnBudget::Continue)
                && receipt.is_some()
                && count.is_none();
            response = if replayed || mode == SweepMode::Replay || recorded {
                strip_force_continue(response)
            } else {
                strip_unbudgeted_force_continue(response, count)
            };
            if count.is_none()
                && let Some(input) = adapter.envelope.input_data.as_object()
            {
                response = agy::end_uncounted_stop(response, input, receipt_session.as_deref());
            }
        }
        // receipt_redelivery.py:113-114, :138-144: without a receipt the response stands.
        if let Some(receipt) = receipt {
            if let Some(mail) = &mut mail {
                mail.keep_for_receipt();
            }
            response.insert(
                "_gobby_delivery_receipt".to_owned(),
                json!({
                    "receipt_id": receipt.receipt_id,
                    "original_envelope_id": receipt.original_envelope_id,
                    "delivery_generation": receipt.delivery_generation,
                }),
            );
        }
        let notice = if live {
            self.window_notice(&pool, &adapter, row.as_ref()).await
        } else {
            None
        };
        let hold = self
            .hold(
                scope,
                &event,
                row,
                &adapter,
                &response,
                interaction_authority,
            )
            .await;
        if allowed
            && !encodes_denial(&response)
            && !skipped_begin
            && hold.is_none()
            && let Some(submission) = launch_submission
            && let Some(host) = self
                .door()
                .and_then(|door| door.lanes.launch_attention.as_ref())
        {
            host.observe_launch_submit(
                submission.session,
                submission.project,
                &event,
                submission.run,
            );
        }
        // hook_manager.py:488-506, :759-760: a tool decision its own pass evaluated is a verdict.
        Ok(AdapterOutcome {
            response,
            evaluated: tool_decision && verdict.is_some(),
            credential: None,
            hold,
            notice,
        })
    }

    /// The hold a tool decision's answer still waits on. An after-tool hook ends its question's
    /// wait here instead, and keeps its own answer whatever comes of it (hooks.py:607-646).
    async fn hold(
        &self,
        scope: EpochScope,
        event: &HookEvent,
        row: Option<SessionRow>,
        translator: &Arc<Translator>,
        response: &Map<String, Value>,
        authority: Option<InteractionAuthority>,
    ) -> Option<PendingHold> {
        let lanes = &self.door()?.lanes;
        let row = row.filter(|_| lanes.hold_open().can_hold(&scope))?;
        let hold = LaneHold {
            lanes: Arc::clone(lanes),
            scope,
            row,
            translator: Arc::clone(translator),
            authority,
            write_timeout: gobby_ingress::adapter_timeout(&self.context),
        };
        match event.event_type {
            HookEventType::BeforeTool | HookEventType::PermissionRequest
                if !encodes_denial(response) =>
            {
                Some(PendingHold(Arc::new(hold)))
            }
            HookEventType::AfterTool => {
                if hold.hold(response).await.is_err() {
                    tracing::warn!(target: "gobby.hooks", "a question could not be settled after its tool");
                }
                None
            }
            _ => None,
        }
    }

    /// The saved result a local post-tool delivery's notice names, read on the blocking pool
    /// under a transcript permit. The session is the payload's own, so the verified agent must
    /// prove it first: a token minted on the hub, for the hub's row of that Claude session.
    async fn saved_result(
        &self,
        rows: &HookRows<'_>,
        hub: Uuid,
        agent: Option<&AgentClaims>,
        scope: EpochScope,
        input: &Value,
    ) -> io::Result<String> {
        let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or_default();
        let external_id = text("session_id");
        let path = spill_path(text("tool_response"), external_id)
            .filter(|_| scope == EpochScope::Local)
            .ok_or_else(refused_read)?
            .to_path_buf();
        proven_session(rows, hub, agent, external_id, SessionSource::Claude)
            .await
            .ok_or_else(refused_read)?;
        let root = self
            .context
            .extension::<ClaudeProjectsRoot>()
            .and_then(|root| root.0.clone())
            .ok_or_else(refused_read)?;
        let permits = self
            .context
            .extension::<TranscriptHost>()
            .map(|transcripts| Arc::clone(transcripts.permits()))
            .ok_or_else(refused_read)?;
        let limit = saved_result_limit(&self.context.config_epoch().active_values);
        let permit = permits.acquire_owned().await.map_err(|_| refused_read())?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            read_saved_result(&root, &path, limit)
        })
        .await
        .map_err(|_| refused_read())?
    }

    /// What a local post-tool delivery reads its Grok overflow file with, and the transcript
    /// permit the read holds. The session is proven as for a saved result. `None` keeps the
    /// truncated output.
    async fn overflow(
        &self,
        rows: &HookRows<'_>,
        hub: Uuid,
        agent: Option<&AgentClaims>,
        scope: EpochScope,
        envelope: &Envelope,
    ) -> Option<(GrokOverflow, OwnedSemaphorePermit)> {
        let input = &envelope.input_data;
        if scope != EpochScope::Local || !names_overflow(&envelope.hook_type, input) {
            return None;
        }
        // Grok sends `sessionId`; the adapter prefers the canonical key, as here.
        let session = input
            .get("session_id")
            .or_else(|| input.get("sessionId"))?
            .as_str()?;
        proven_session(rows, hub, agent, session, SessionSource::Grok).await?;
        let root = self.context.extension::<GrokSessionsRoot>()?.0.clone()?;
        let transcripts = self.context.extension::<TranscriptHost>()?;
        let permits = Arc::clone(transcripts.permits());
        let permit = permits.acquire_owned().await.ok()?;
        let session = session.to_owned();
        Some((GrokOverflow { root, session }, permit))
    }

    /// The transcript a local Droid or AGY delivery's adapter may read, and the permit the
    /// read holds. Only the hub's row of the session the admitted header names, carrying this
    /// delivery's CLI session id and source, names it, and only in the CLI's own layout below
    /// its root, as plain names (droid.py:179-206, agy.py:88-96). The payload's own path is
    /// never read. `None` reads nothing.
    async fn transcript(
        &self,
        rows: &HookRows<'_>,
        hub: Uuid,
        scope: EpochScope,
        header: Option<&str>,
        kind: AdapterKind,
        input: &Value,
    ) -> Option<(TranscriptRead, OwnedSemaphorePermit)> {
        if scope != EpochScope::Local || hub.is_nil() {
            return None;
        }
        // Each tail is the one its gsessions reader asks for, so its offsets line up. AGY's
        // root is read as AGY creates it, open to other accounts (operator ruling b8b65b04).
        let (external_id, source, root, tail, readable) = match kind {
            AdapterKind::Droid => {
                let root = self.context.extension::<DroidSessionsRoot>()?.0.clone()?;
                let id = droid::session_external_id(input.as_object()?)?;
                (id, SessionSource::Droid, root, 262_144, false)
            }
            AdapterKind::Agy => {
                let root = self.context.extension::<AgyBrainRoot>()?.0.clone()?;
                let id = agy::session_external_id(input)?;
                (id, SessionSource::Agy, root, 65_536, true)
            }
            _ => return None,
        };
        let transcripts = self.context.extension::<TranscriptHost>()?;
        if !root.is_absolute() {
            return None;
        }
        let row = bound_session(rows, header, hub, &external_id, source).await?;
        let path = PathBuf::from(row.transcript_path?);
        let parts: Vec<&str> = path
            .strip_prefix(&root)
            .ok()?
            .components()
            .map(|part| match part {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let own = match kind {
            // <project folder>/<session id>.jsonl
            AdapterKind::Droid => {
                matches!(parts.as_slice(), [_, file] if *file == format!("{external_id}.jsonl"))
            }
            // <session id>/.system_generated/logs/transcript_full.jsonl
            _ => {
                parts
                    == [
                        external_id.as_str(),
                        ".system_generated",
                        "logs",
                        "transcript_full.jsonl",
                    ]
            }
        };
        if !own {
            return None;
        }
        let relative = RelPath::new(&parts.join("/")).ok()?;
        let permit = Arc::clone(transcripts.permits())
            .acquire_owned()
            .await
            .ok()?;
        Some((
            TranscriptRead {
                root,
                relative,
                tail,
                readable,
            },
            permit,
        ))
    }
}

/// What one rule pass answered.
#[derive(Default)]
struct Passed {
    skipped_begin: bool,
    launch_submission: Option<LaunchSubmission>,
    response: HookResponse,
    staged: StagedEffects,
    /// The session the rules ran for.
    session: Option<Uuid>,
    /// The session the live event's own pass ran for: a tool decision with one is a verdict.
    verdict: Option<Uuid>,
    /// The row the door bound, or the one the dispatcher picked.
    row: Option<SessionRow>,
    /// What the feed shows of a hook that ran to its end.
    exported: Option<HookResponse>,
}

/// The native handler's authenticated binding, observed only after the live reply succeeds.
struct LaunchSubmission {
    session: Uuid,
    project: Uuid,
    run: Uuid,
}

/// What every rule pass of one delivery runs with.
struct PassBinding<'a> {
    delivery: &'a replay_evidence::AdmittedHookDelivery,
    rows: &'a HookRows<'a>,
    pool: &'a Arc<Pool>,
    pass: &'a RulePass,
    adapter: &'a Translator,
    hub: Uuid,
    scope: EpochScope,
    admitted_machine: Uuid,
    header: Option<&'a str>,
    /// The credential alone proves the header's session: the body names no conversation.
    proven_header: bool,
    agent: Option<&'a AgentClaims>,
    /// The delivery vouches for no row: it is replayed, or it names an agent run nobody verified.
    matches_no_row: bool,
    deadline: Instant,
}

/// An AGY start pass's admission: releasing it leaves the delivery's admission held for
/// the original pass.
struct Held;

impl AdmissionRelease for Held {
    fn release(&mut self) {}
}

/// The answer that leaves a saved result's notice as it arrived.
fn refused_read() -> io::Error {
    ErrorKind::PermissionDenied.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_grok_mail_keeps_represented_context_ids_in_order() {
        let staged = StagedEffects {
            grok_context_ids: Some(json!(["turn:second", "turn:first", "p2p:seen"])),
            ..Default::default()
        };
        let mail = StagedEffects {
            grok_context_ids: Some(json!(["p2p:new", "p2p:seen", "p2p:new"])),
            pending_message_ids: Some(json!(["new", "seen"])),
            ..Default::default()
        };

        let merged = merge_rendered_mail_effects(&staged, &mail);

        assert_eq!(
            merged.grok_context_ids,
            Some(json!(["turn:second", "turn:first", "p2p:seen", "p2p:new"]))
        );
        assert_eq!(merged.pending_message_ids, mail.pending_message_ids);
    }
}

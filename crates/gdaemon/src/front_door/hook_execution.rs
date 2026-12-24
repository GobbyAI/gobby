//! The adapter execution binding: one admitted Claude, Codex, Grok, Droid or AGY delivery
//! through its adapter, the hook's project and session, and the rule pass (Python's
//! `adapter.handle_native(payload, hook_manager)`).
//!
//! Every read binds the admitted machine. A missing piece answers `Unavailable`, so the
//! door fails closed instead of treating it as an allow that skips the rule pass.

use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use gobby_core::admission::AgentClaims;
use gobby_core::family::FamilyContext;
use gobby_core::files_home::RelPath;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::telemetry::Telemetry;
use gobby_ingress::adapter_execution::{
    AdapterExecutionError, AdapterOutcome, AdmittedDelivery, AnswerHold, InteractionAuthority,
    PendingHold,
};
use gobby_ingress::adapters::agy::{
    self, AgyDispatches, execution_num, merge_start, strip_unbudgeted_force_continue,
};
use gobby_ingress::adapters::capabilities::is_tool_decision;
use gobby_ingress::adapters::claude::{is_post_tool, spill_path};
use gobby_ingress::adapters::codex::CodexObservations;
use gobby_ingress::adapters::droid;
use gobby_ingress::adapters::grok::names_overflow;
use gobby_ingress::adapters::{AdapterKind, select};
use gobby_ingress::cwd_marker_checkout::{CheckoutRegistrationError, CwdMarkerCheckoutPort};
use gobby_ingress::encodes_denial;
use gobby_ingress::envelope::Envelope;
use gobby_ingress::handlers::agent::messages::PendingMessageReservations;
use gobby_ingress::pipeline::ordering::HookManager;
use gobby_ingress::pipeline::receipt::{ReceiptPreparation, UnboundReceiptPreparation};
use gobby_ingress::project::ProjectError;
use gobby_ingress::receipt_store::HubReceiptPreparation;
use gobby_sessions::hook_rows::{HookMutationScope, HookRows};
use gobby_sessions::model::SessionRow;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_workflows::engine::driver::{AdmissionRelease, DriverError, RuleDriver};
use gobby_workflows::engine::lifecycle::tool_identity;
use gobby_workflows::engine::native_driver::{BlockAuditRow, DriverStore, HubDriverStore};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
use serde_json::{Map, Value, json};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use super::hook_runtime::policy::{RegisteredTools, SessionActivation, status_sink};
use crate::nodes::hooks::claude_saved_results::{read_saved_result, saved_result_limit};
use crate::nodes::hooks::codex_observations::{CodexObservationLimits, SessionCodexObservations};

mod answer;
mod binding_reads;
pub mod lanes;
mod lifecycle_route;
mod origin;
mod pending_messages;
pub(crate) mod replay;
mod replay_evidence;
mod session_claim;
mod steps;

use crate::hook_inbox_drain::ReplayBinding;
use answer::{LaneHold, broadcast};
use binding_reads::{bound_session, proven_session};
use lanes::{LaneHandles, Lanes, SweepMode};
use session_claim::{Attribution, HookCaller, ProvenClaim, attributed_session, claim};
pub(super) use steps::row_binding;
use steps::{CodexReads, GrokOverflow, TranscriptRead, Translator, forces_continue};

/// The rule pass a delivery runs through. The driver owns audit records and session
/// variables, and derives whether it may rewrite tool input from the event's source.
pub struct RulePass {
    pub driver: Arc<dyn RuleDriver>,
    pub tools: Arc<dyn RegisteredTools>,
    pub activation: Arc<dyn SessionActivation>,
}

/// Builds the Codex observations for one delivery from its admitted scope, this hub's
/// machine id, its checked session row and the active configuration's read limits. Without
/// a row they must observe nothing. No delivery is passed, because a path in a hook is not
/// a trusted file location.
pub type CodexObservationsFactory = dyn Fn(EpochScope, Uuid, Option<&SessionRow>, CodexObservationLimits) -> Box<dyn CodexObservations>
    + Send
    + Sync;

/// The Codex observations factory, as a context extension.
pub struct CodexObservationsPort(pub Arc<CodexObservationsFactory>);

/// The production factory. It trusts only Codex's sessions directory under the OS `home`
/// (Python's `CODEX_SESSIONS_DIR`, codex_impl/client.py:35); without a home it observes nothing.
pub fn session_codex_observations(home: Option<&Path>) -> CodexObservationsPort {
    let trusted: Vec<PathBuf> = home
        .map(|home| home.join(".codex/sessions"))
        .into_iter()
        .collect();
    CodexObservationsPort(Arc::new(move |scope, hub, row, limits| {
        let roots = TranscriptRoots {
            transcript_roots: &trusted,
            // The observations never read the archive.
            archive_dir: Path::new(""),
        };
        Box::new(
            SessionCodexObservations::from_session(scope, hub, row, &roots).with_limits(limits),
        )
    }))
}

/// The one directory a Claude saved result may be read back under, as a context extension.
/// While none is bound, every saved result's notice stays as it arrived.
pub struct ClaudeProjectsRoot(pub Option<PathBuf>);

/// The production root: Claude's projects directory under the OS `home`. A delivery never
/// names it; without a home no saved result is read.
pub fn claude_projects_root(home: Option<&Path>) -> ClaudeProjectsRoot {
    ClaudeProjectsRoot(home.map(|home| home.join(".claude/projects")))
}

/// The one directory a Grok overflow file may be read back under, as a context extension.
/// While none is bound, every truncated Grok result stays as it arrived.
pub struct GrokSessionsRoot(pub Option<PathBuf>);

/// The production root: Grok's sessions directory under the OS `home`. A delivery never
/// names it; without a home no overflow file is read.
pub fn grok_sessions_root(home: Option<&Path>) -> GrokSessionsRoot {
    GrokSessionsRoot(home.map(|home| home.join(".grok/sessions")))
}

/// The one directory a Droid session's transcript may be read under, as a context extension.
/// While none is bound, no Droid transcript is read.
pub struct DroidSessionsRoot(pub Option<PathBuf>);

/// The production root: Droid's sessions directory under the OS `home`. A delivery never
/// names it; without a home no transcript is read.
pub fn droid_sessions_root(home: Option<&Path>) -> DroidSessionsRoot {
    DroidSessionsRoot(home.map(|home| home.join(".factory/sessions")))
}

/// The one directory an AGY conversation's transcript may be read under, as a context
/// extension. While none is bound, no AGY transcript is read.
pub struct AgyBrainRoot(pub Option<PathBuf>);

/// The production root: AGY's brain directory under the OS `home`. A delivery never names
/// it; without a home no transcript is read.
pub fn agy_brain_root(home: Option<&Path>) -> AgyBrainRoot {
    AgyBrainRoot(home.map(|home| home.join(".gemini/antigravity-cli/brain")))
}

/// The projects domain's cwd-marker checkout writer, as a context extension.
pub struct CwdMarkerCheckouts(pub Arc<dyn CwdMarkerCheckoutPort + Send>);

/// The hub's delivery receipt preparation, as a context extension.
pub struct ReceiptStore(pub Arc<dyn ReceiptPreparation>);

/// The production receipt store: the hub's own `hook_receipt_effects` over `pool`, the armed
/// serve pool, on the wall clock. Nothing binds it yet.
pub fn receipt_store(pool: Arc<Pool>) -> ReceiptStore {
    ReceiptStore(Arc::new(HubReceiptPreparation::new(
        pool,
        Arc::new(chrono::Utc::now),
    )))
}

/// The node checkout transport, until the node hook transport binds it. Every node read
/// fails closed as a closed channel.
pub struct UnboundCheckoutBackend;

impl NodeCheckoutBackend for UnboundCheckoutBackend {
    fn read(
        &mut self,
        _machine_id: Uuid,
        _request: NodeRequest,
    ) -> Result<NodeReply, NodeReadError> {
        Err(NodeReadError::TransportClosed)
    }
}

/// The door's answer for a project the hook could not resolve: a refused request for a
/// project nothing names (hooks.py:730), a failed hook for a failed read (hooks.py:863).
pub fn project_error(error: &ProjectError) -> AdapterExecutionError {
    match error {
        ProjectError::NoCheckoutRow { .. } | ProjectError::NoProjectJson(_) => {
            AdapterExecutionError::InvalidRequest {
                message: error.to_string(),
            }
        }
        ProjectError::ReadUnavailable(_) => failed(error.to_string()),
    }
}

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

    /// The door's lanes, built by the first delivery that finds serve's handles.
    fn door(&self) -> Option<&DoorLanes> {
        if let Some(door) = self.door.get() {
            return Some(door);
        }
        let lanes = match self.context.extension::<Lanes>() {
            Some(lanes) => lanes,
            None => {
                let handles = self.context.extension::<LaneHandles>()?;
                return Some(self.door.get_or_init(|| {
                    DoorLanes {
                        lanes: Arc::new(
                            Lanes::build(LaneHandles::clone(&handles), None)
                                .announcing_labels(self.context.extension()),
                        ),
                        manager: HookManager::default(),
                    }
                }));
            }
        };
        Some(self.door.get_or_init(|| DoorLanes {
            lanes,
            manager: HookManager::default(),
        }))
    }

    async fn adapt(
        &self,
        delivery: AdmittedDelivery,
        mode: SweepMode,
        proven: &mut Option<ProvenClaim>,
        replay: Option<ReplayBinding>,
    ) -> Result<AdapterOutcome, AdapterExecutionError> {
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
        let rows = HookRows::new(&pool, &sink, None, hub);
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
        let Attribution {
            session: platform_session_id,
            proven: proven_session_id,
        } = if replay.is_some() {
            Attribution {
                session: platform_session_id,
                proven: false,
            }
        } else {
            *proven = claim(&pool, &rows, &caller, &mut envelope).await?;
            attributed_session(
                &pool,
                &rows,
                verified_agent.as_ref(),
                platform_session_id,
                &envelope.input_data,
            )
            .await?
        };
        let mutation_scope = replay.and_then(|binding| binding.mutation_scope());
        let replay_row = match mutation_scope {
            Some(scope) => Some(replay::scoped_row(&rows, scope).await?),
            None => None,
        };
        let tool_decision = is_tool_decision(&source, &envelope.hook_type);
        if !tool_decision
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
            caller: replay_evidence::DeliveryCaller::new(peer, proven.as_ref()),
            telemetry: Telemetry::global(),
        });
        let empty = AdapterOutcome {
            response: Map::new(),
            evaluated: false,
            credential: None,
            hold: None,
        };
        let Some(event) = adapter
            .translate(overflow_permit.or(transcript_permit))
            .await?
        else {
            return Ok(empty);
        };
        let (start, mut event) = match adapter.dispatches(event) {
            AgyDispatches::None => return Ok(empty),
            AgyDispatches::One(event) => (None, event),
            AgyDispatches::Pair { start, original } => (Some(start), original),
        };
        let (mut delivery, delivery_id) =
            replay_evidence::AdmittedHookDelivery::project(&adapter, replayed);
        delivery.mutation_scope = mutation_scope;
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
        // A stale prompt leaves the queued context for the next admitted turn.
        let carrier =
            receipt_owner.filter(|_| !skipped_begin && delivery_id.is_some() && store.is_some());
        let recipient = carrier.zip(row.as_ref()).filter(|(session, row)| {
            !replayed
                && mode == SweepMode::Live
                && scope == EpochScope::Local
                && *session == row.id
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
                        && mail.appeared_in(&rendered.response)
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
        // hooks.py:282-284: only a forced continuation spends its execution's budget.
        let execution_num = forces_continue(&response)
            .then(|| execution_num(&adapter.envelope.input_data))
            .flatten();
        let receipt_session = receipt_owner.map(|id| id.to_string());
        let request = replay_evidence::receipt_request(
            scope,
            receipt_session.as_deref().zip(delivery_id.as_deref()),
            execution_num,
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
        // receipt_redelivery.py:113-148: a forced continuation stands only within a counted
        // budget. Python keeps an uncounted one; it is stripped here (recorded difference).
        let count = receipt
            .as_ref()
            .and_then(|receipt| receipt.force_continue_count);
        response = strip_unbudgeted_force_continue(response, count);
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
        // hook_manager.py:488-506, :759-760: a tool decision its own pass evaluated is a verdict.
        Ok(AdapterOutcome {
            response,
            evaluated: tool_decision && verdict.is_some(),
            credential: None,
            hold,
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

/// Python's answer to a failed rule pass (rule_evaluator.py:185-203): a timeout is retried
/// except on Stop and StopFailure, any other failure blocks a tool decision, and every other
/// hook continues. Stop blocks when its session variables cannot be read
/// (workflows/hooks.py:389-405). A block is audited under the bound session.
async fn failed_pass(
    pool: &Pool,
    event: &HookEvent,
    session_id: Option<Uuid>,
    error: DriverError,
) -> Result<HookResponse, AdapterExecutionError> {
    let kind = event.event_type;
    let stopping = matches!(kind, HookEventType::Stop | HookEventType::StopFailure);
    if error == DriverError::DeadlineExceeded && !stopping {
        return Err(AdapterExecutionError::EvaluationTimedOut {
            message: format!("{error:?}"),
        });
    }
    tracing::warn!("Workflow evaluation failed: {error:?}");
    let (rule_name, reason) = if error == DriverError::StopLoadFailure {
        (
            "variable-load-failure",
            "Could not load session state. Try again.".to_owned(),
        )
    } else if matches!(
        kind,
        HookEventType::BeforeTool | HookEventType::PermissionRequest
    ) {
        (
            "hook-before-tool-safety",
            format!("Workflow evaluation failed; blocking tool call for safety: {error:?}"),
        )
    } else {
        return Ok(HookResponse::default());
    };
    if let Some(session_id) = session_id {
        let tool = tool_identity(&event.data);
        let row = BlockAuditRow {
            rule_name,
            condition: None,
            reason: &reason,
        };
        HubDriverStore::new(pool)
            .audit(
                session_id,
                "-",
                if tool.is_empty() { "-" } else { &tool },
                &[row],
            )
            .await;
    }
    Ok(HookResponse {
        decision: HookDecision::Block,
        reason: Some(reason),
        ..HookResponse::default()
    })
}

/// The door's answer for a writer's typed refusal (hooks.py:730 and :863).
fn registration_error(refusal: &CheckoutRegistrationError) -> AdapterExecutionError {
    if refusal.is_runtime() {
        failed(refusal.to_string())
    } else {
        AdapterExecutionError::InvalidRequest {
            message: refusal.to_string(),
        }
    }
}

fn unavailable(message: impl Into<String>) -> AdapterExecutionError {
    AdapterExecutionError::Unavailable {
        message: message.into(),
    }
}

fn failed(message: impl Into<String>) -> AdapterExecutionError {
    AdapterExecutionError::Failed {
        message: message.into(),
    }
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

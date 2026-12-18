//! The adapter execution binding: one admitted Claude, Codex, Grok, Droid or AGY delivery
//! through its adapter, the hook's project and session, and the rule pass (Python's
//! `adapter.handle_native(payload, hook_manager)`).
//!
//! Every read binds the admitted machine. A missing piece answers `Unavailable`, so the
//! door fails closed instead of treating it as an allow that skips the rule pass.

use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use gobby_core::admission::AgentClaims;
use gobby_core::family::FamilyContext;
use gobby_core::files_home::RelPath;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery,
};
use gobby_ingress::adapters::agy::{
    self, AgyDispatches, execution_num, merge_start, start_clears_help_deferral,
    strip_unbudgeted_force_continue,
};
use gobby_ingress::adapters::capabilities::{hook_supports_model_context, is_tool_decision};
use gobby_ingress::adapters::claude::{is_post_tool, spill_path};
use gobby_ingress::adapters::codex::CodexObservations;
use gobby_ingress::adapters::droid;
use gobby_ingress::adapters::grok::names_overflow;
use gobby_ingress::adapters::{AdapterKind, select};
use gobby_ingress::cwd_marker_checkout::{
    CheckoutRegistrationError, CwdMarker, CwdMarkerCheckoutPort, register_marker,
};
use gobby_ingress::envelope::Envelope;
use gobby_ingress::pipeline::receipt::{
    ReceiptPreparation, ReceiptRequest, UnboundReceiptPreparation, prepare_delivery_receipt,
};
use gobby_ingress::project::{
    HookProjectReads, OwnedRow, ProjectError, Resolution, resolve_hook_project,
};
use gobby_ingress::project_checkouts::{CheckoutRow, checkouts_for_machine};
use gobby_ingress::receipt_store::HubReceiptPreparation;
use gobby_sessions::hook_rows::{HookExternalSession, HookRows};
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::ProjectScope;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverError, DriverInput, PassProject, RuleDriver,
};
use gobby_workflows::engine::lifecycle::tool_identity;
use gobby_workflows::engine::native_driver::{BlockAuditRow, DriverStore, HubDriverStore};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
use serde_json::{Map, Value, json};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use super::hook_runtime::helper_queries::HookRuleHelperQueries;
use super::hook_runtime::policy::{SessionActivation, reconcile_ahead, status_sink};
use crate::hook_definition_reads::hook_definition_reads;
use crate::hook_rule_queries::HookRuleSessionQueries;
use crate::nodes::hooks::claude_saved_results::{read_saved_result, saved_result_limit};
use crate::nodes::hooks::codex_observations::{CodexObservationLimits, SessionCodexObservations};

mod steps;

pub(super) use steps::row_binding;
use steps::{CodexReads, GrokOverflow, TranscriptRead, Translator, forces_continue};

/// The rule pass a delivery runs through. The driver owns audit records and session
/// variables, and derives whether it may rewrite tool input from the event's source.
pub struct RulePass {
    pub driver: Arc<dyn RuleDriver>,
    pub tool_classes: ToolClassPolicy,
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
/// (Python's `CODEX_SESSIONS_DIR`, codex_impl/client.py:35); without a home it observes
/// nothing.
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
}

impl HookExecution {
    pub fn new(context: FamilyContext) -> Self {
        Self { context }
    }

    async fn run(
        &self,
        delivery: AdmittedDelivery,
    ) -> Result<AdapterOutcome, AdapterExecutionError> {
        let AdmittedDelivery {
            envelope,
            admitted_header,
            live_decision_id,
            platform_session_id,
            verified_agent,
            scope,
            hub: _,
            deadline,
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
        let hub = read_machine_id_from_home(self.context.home())
            .ok()
            .and_then(|id| Uuid::parse_str(&id).ok())
            .ok_or_else(|| unavailable("hub machine id unavailable"))?;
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
        let rows = HookRows::new(&pool, &sink, None, hub);
        let admitted_machine = match scope {
            EpochScope::Local => hub,
            EpochScope::Remote(machine) => machine,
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
            bound_session(
                &rows,
                header.as_deref(),
                admitted_machine,
                &external_id,
                SessionSource::Codex,
            )
            .await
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
        });
        let empty = AdapterOutcome {
            response: Map::new(),
            evaluated: false,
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
        let binding = PassBinding {
            rows: &rows,
            pool: &pool,
            pass: &pass,
            adapter: &adapter,
            hub,
            scope,
            admitted_machine,
            header: header.as_deref(),
            deadline,
        };
        // agy.py:146-204: the start pass leaves the delivery's admission to the original's.
        let started = match start {
            Some(mut start) => Some(self.pass(&binding, &mut start, &mut Held).await?),
            None => None,
        };
        let (mut decision, mut staged_effects, session_id) =
            self.pass(&binding, &mut event, &mut *admission).await?;
        if let Some((start, start_effects, start_session)) = started {
            // agy.py:178-187, staged with the receipt (recorded difference).
            let clear = StagedEffects {
                session_variables: Some(json!({"_help_deferred_activation": false})),
                ..StagedEffects::default()
            };
            let cleared = if start_session.is_some() && start_clears_help_deferral(&start) {
                start_effects.merge(&clear)
            } else {
                start_effects
            };
            staged_effects = cleared.merge(&staged_effects);
            decision = merge_start(start, decision);
        }
        let tool_decision = is_tool_decision(&source, &adapter.envelope.hook_type);
        // hooks.py:261-263: `Envelope::delivery` names it `live-<id>`, else the stripped header.
        let delivery_id = adapter.delivery().input_data["source_event_id"]
            .as_str()
            .map(str::to_owned);
        let store = self.context.extension::<ReceiptStore>();
        // A carried queue is read only when a receipt can carry its remainder.
        let carrier = session_id.filter(|_| delivery_id.is_some() && store.is_some());
        let rendered = adapter
            .render_decision(decision, carrier.map(|id| (id, &*pool)))
            .await?;
        staged_effects = rendered.carried(staged_effects);
        let mut response = rendered.response;
        // hooks.py:282-284: only a forced continuation spends its execution's budget.
        let execution_num = forces_continue(&response)
            .then(|| execution_num(&adapter.envelope.input_data))
            .flatten();
        // The store picks receipts by session id alone, so only a bound session asks it.
        let receipt_session = session_id.map(|id| id.to_string());
        let request = receipt_session.as_deref().zip(delivery_id.as_deref()).map(
            |(session_id, envelope_id)| ReceiptRequest {
                scope,
                session_id,
                envelope_id,
                execution_num,
                staged_effects: &staged_effects,
                skip_empty_receipt: tool_decision,
            },
        );
        let port = store.as_ref().map_or(
            &UnboundReceiptPreparation as &dyn ReceiptPreparation,
            |store| store.0.as_ref(),
        );
        let receipt = prepare_delivery_receipt(port, request).await;
        // receipt_redelivery.py:113-148: a forced continuation stands only within a counted
        // budget. Python keeps an uncounted one; it is stripped here (recorded difference).
        let count = receipt
            .as_ref()
            .and_then(|receipt| receipt.force_continue_count);
        response = strip_unbudgeted_force_continue(response, count);
        // receipt_redelivery.py:113-114, :138-144: without a receipt the response stands.
        if let Some(receipt) = receipt {
            response.insert(
                "_gobby_delivery_receipt".to_owned(),
                json!({
                    "receipt_id": receipt.receipt_id,
                    "original_envelope_id": receipt.original_envelope_id,
                    "delivery_generation": receipt.delivery_generation,
                }),
            );
        }
        // hook_manager.py:759-760: a tool decision with a bound session is a verdict.
        Ok(AdapterOutcome {
            response,
            evaluated: tool_decision && session_id.is_some(),
        })
    }

    /// One rule pass over `event`: its project, its bound session and the driver's answer,
    /// as the decision, its staged effects and its session. A hook that names no project
    /// answers an allow with no session; a failed pass answers as `failed_pass` does.
    async fn pass(
        &self,
        binding: &PassBinding<'_>,
        event: &mut HookEvent,
        admission: &mut dyn AdmissionRelease,
    ) -> Result<(HookResponse, StagedEffects, Option<Uuid>), AdapterExecutionError> {
        let reads = BindingReads {
            rows: binding.rows,
            pool: binding.pool,
        };
        let hub_machine = binding.hub.to_string();
        let resolution = resolve_hook_project(event, binding.scope, &hub_machine, &reads)
            .await
            .map_err(|error| project_error(&error))?;
        let project = match resolution {
            Resolution::Skipped { .. } => {
                return Ok((HookResponse::default(), StagedEffects::default(), None));
            }
            Resolution::Project { id, marker, .. } => {
                // Only a hub cwd marker carries one: Python registers its checkout inside
                // resolution (project_context.py:65), on the hub's own machine id.
                if let Some(marker) = marker {
                    let writer = self
                        .context
                        .extension::<CwdMarkerCheckouts>()
                        .ok_or_else(|| unavailable("no checkout registration port is bound"))?;
                    register_marker(writer.0.as_ref(), binding.hub, &marker)
                        .await
                        .map_err(|refusal| registration_error(&refusal))?;
                }
                Uuid::parse_str(&id)
                    .map_err(|_| failed(format!("invalid hook project id: {id}")))?
            }
        };
        let adapter = binding.adapter;
        let bound = if adapter.codex.is_some() {
            adapter.row.as_ref().map(row_binding)
        } else {
            bound_session(
                binding.rows,
                binding.header,
                binding.admitted_machine,
                &event.session_id,
                event.source,
            )
            .await
            .map(|row| row_binding(&row))
        };
        let session_id = bound.as_ref().map(|bound| bound.session_id);
        if session_id.is_none() {
            refuse_missing_claude_node_session(binding, event, project).await?;
        }
        // Python reconciles only a session with a platform id (session_activation.py:136-142);
        // the repair writes, so it runs only for the bound row's own project.
        if let Some(own) = bound.as_ref().filter(|row| row.project_id == project) {
            reconcile_ahead(
                binding.pass.activation.as_ref(),
                event,
                own.session_id,
                Some(project),
                Some(binding.scope),
                binding.deadline,
            )
            .await;
        }
        // The pass's session helpers read the hub's rows within the resolved project.
        let definitions = hook_definition_reads(Arc::clone(binding.pool));
        let mut helpers = HookRuleHelperQueries::new(
            HookRuleSessionQueries::new(binding.pool, ProjectScope::Confined(project)),
            definitions(),
        );
        let supports_model_context = hook_supports_model_context(
            event.source.as_str(),
            event.event_type.as_str(),
            &Value::Object(event.metadata.clone()),
        );
        let evaluated = binding
            .pass
            .driver
            .evaluate(DriverInput {
                event: &mut *event,
                supports_model_context,
                session_id,
                session_binding: bound,
                project: PassProject::Project(project),
                checkout_origin: binding.scope,
                tool_classes: &binding.pass.tool_classes,
                deadline: binding.deadline,
                admission,
                ownership: None,
                session_queries: Some(&mut helpers),
            })
            .await;
        Ok(match evaluated {
            Ok(outcome) => (outcome.response, outcome.staged_effects, session_id),
            Err(error) => (
                failed_pass(binding.pool, event, session_id, error).await?,
                StagedEffects::default(),
                session_id,
            ),
        })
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

/// What every rule pass of one delivery runs with.
struct PassBinding<'a> {
    rows: &'a HookRows<'a>,
    pool: &'a Arc<Pool>,
    pass: &'a RulePass,
    adapter: &'a Translator,
    hub: Uuid,
    scope: EpochScope,
    admitted_machine: Uuid,
    header: Option<&'a str>,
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

impl AdapterExecution for HookExecution {
    fn execute(
        &self,
        delivery: AdmittedDelivery,
    ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
        Box::pin(self.run(delivery))
    }
}

/// The row of the session `id` names, only when it belongs to `machine` and carries this
/// hook's CLI session id and source.
async fn bound_session(
    rows: &HookRows<'_>,
    id: Option<&str>,
    machine: Uuid,
    external_id: &str,
    source: SessionSource,
) -> Option<SessionRow> {
    let id = Uuid::parse_str(id?).ok()?;
    let row = rows.get(id).await.ok().flatten()?;
    (row.machine_id == machine && row.external_id == external_id && row.source == source.as_str())
        .then_some(row)
}

/// Claude's node pre-tool delivery cannot auto-register a missing session on the hub.
async fn refuse_missing_claude_node_session(
    binding: &PassBinding<'_>,
    event: &HookEvent,
    project: Uuid,
) -> Result<(), AdapterExecutionError> {
    let EpochScope::Remote(machine) = binding.scope else {
        return Ok(());
    };
    if machine == binding.hub
        || event.source != SessionSource::Claude
        || event.event_type != HookEventType::BeforeTool
        || event.session_id.is_empty()
        || event
            .data
            .get("terminal_context")
            .and_then(|context| context.get("gobby_acp_child"))
            .and_then(Value::as_str)
            == Some("1")
    {
        return Ok(());
    }
    let query = HookExternalSession {
        external_id: &event.session_id,
        source: event.source.as_str(),
        project_id: Some(project),
        session_type: Some("terminal"),
    };
    let lookup_error = |error| failed(format!("could not look up hook session: {error}"));
    if binding
        .rows
        .find_by_external_id(query)
        .await
        .map_err(lookup_error)?
        .is_some()
        || binding
            .rows
            .recover_session(query)
            .await
            .map_err(lookup_error)?
            .is_some()
    {
        return Ok(());
    }
    Err(failed(format!(
        "Session {} belongs to machine {machine}, not current machine {}",
        event.session_id, binding.hub
    )))
}

/// The hub's row of the CLI session `external_id`, which a token minted on the hub proves.
async fn proven_session(
    rows: &HookRows<'_>,
    hub: Uuid,
    agent: Option<&AgentClaims>,
    external_id: &str,
    source: SessionSource,
) -> Option<SessionRow> {
    let agent =
        agent.filter(|agent| Uuid::parse_str(&agent.machine_id).is_ok_and(|id| id == hub))?;
    bound_session(rows, Some(&agent.session_id), hub, external_id, source).await
}

/// The hub reads resolution runs on. A failed session read answers `None`, as Python's
/// do; the checkout read and the cwd read fail closed.
struct BindingReads<'a> {
    rows: &'a HookRows<'a>,
    pool: &'a Pool,
}

impl HookProjectReads for BindingReads<'_> {
    fn session<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let id = Uuid::parse_str(session_id).ok()?;
            owned(self.rows.get(id).await.ok().flatten())
        })
    }

    /// Documented difference: Python's process-wide registration cache has no binding
    /// here, so the cached read answers nothing and the hub reads below decide.
    fn cached_session<'a>(
        &'a self,
        _external_id: &'a str,
        _source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async { None })
    }

    /// Python's `find_active_by_external_id`: an ended session names no project here.
    fn active_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let row = self
                .rows
                .find_active_by_external_id(external_id, source, "terminal")
                .await;
            owned(row.ok().flatten())
        })
    }

    fn recover_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let row = self
                .rows
                .recover_session(HookExternalSession {
                    external_id,
                    source,
                    project_id: None,
                    session_type: Some("terminal"),
                })
                .await;
            owned(row.ok().flatten())
        })
    }

    fn checkout_rows(&self, machine: Uuid) -> BoxFut<'_, Result<Vec<CheckoutRow>, ProjectError>> {
        Box::pin(async move {
            checkouts_for_machine(self.pool, machine)
                .await
                .map_err(|error| ProjectError::ReadUnavailable(error.to_string()))
        })
    }

    /// Documented difference (ruling e764e5f9): no current project context binds here.
    fn current_context(&self) -> Option<String> {
        None
    }

    fn cwd_project(&self, cwd: &str) -> Result<CwdMarker, ProjectError> {
        project_json_marker(Path::new(cwd))
            .ok_or_else(|| ProjectError::NoProjectJson(cwd.to_owned()))
    }
}

fn owned(row: Option<SessionRow>) -> Option<OwnedRow> {
    row.map(|row| OwnedRow {
        project_id: Some(row.project_id.to_string()),
        machine_id: Some(row.machine_id.to_string()),
    })
}

/// Python's `find_project_root` and `get_project_context` for a hook cwd
/// (src/gobby/utils/project_context.py:67-146): resolve the cwd, walk up to the first
/// `.gobby/project.json`, and read its `id`, stripped and non-empty (`_as_nonempty_str`),
/// its root (`project_path`) and its string `name`. Only `project.json` counts.
fn project_json_marker(cwd: &Path) -> Option<CwdMarker> {
    let resolved = std::fs::canonicalize(cwd)
        .or_else(|_| std::path::absolute(cwd))
        .ok()?;
    let root = resolved
        .ancestors()
        .find(|dir| dir.join(".gobby").join("project.json").exists())?;
    let text = std::fs::read_to_string(root.join(".gobby").join("project.json")).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    Some(CwdMarker {
        id: id.to_owned(),
        root: root.to_string_lossy().into_owned(),
        name: value.get("name").and_then(Value::as_str).map(str::to_owned),
    })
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

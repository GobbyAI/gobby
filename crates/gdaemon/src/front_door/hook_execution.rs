//! The adapter execution binding: one admitted Claude, Codex, Grok or Droid delivery through
//! its adapter, the hook's project and session, and the rule pass (Python's
//! `adapter.handle_native(payload, hook_manager)`).
//!
//! Every read binds the admitted machine. A missing piece answers `Unavailable`, so the
//! door fails closed instead of treating it as an allow that skips the rule pass.

use std::cell::RefCell;
use std::error::Error;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::admission::AgentClaims;
use gobby_core::family::FamilyContext;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery,
};
use gobby_ingress::adapters::capabilities::is_tool_decision;
use gobby_ingress::adapters::claude::{ClaudeAdapter, is_post_tool, spill_path};
use gobby_ingress::adapters::codex::{CodexAdapter, CodexObservations};
use gobby_ingress::adapters::degradation::ContextError;
use gobby_ingress::adapters::droid::DroidAdapter;
use gobby_ingress::adapters::grok::{GrokAdapter, GrokSpillReader, names_overflow};
use gobby_ingress::adapters::help_routing::{HelpRouting, SkillExpansion};
use gobby_ingress::adapters::{Adapter, AdapterKind, select};
use gobby_ingress::cwd_marker_checkout::{
    CheckoutRegistrationError, CwdMarker, CwdMarkerCheckoutPort, register_marker,
};
use gobby_ingress::encodes_denial;
use gobby_ingress::envelope::{AdapterDelivery, Envelope};
use gobby_ingress::pipeline::receipt::{
    ReceiptPreparation, ReceiptRequest, UnboundReceiptPreparation, prepare_delivery_receipt,
};
use gobby_ingress::project::{
    HookProjectReads, OwnedRow, ProjectError, Resolution, resolve_hook_project,
};
use gobby_ingress::project_checkouts::{CheckoutRow, checkouts_for_machine};
use gobby_sessions::hook_rows::{HookExternalSession, HookRows};
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::transcript_service::TranscriptHost;
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_workflows::engine::driver::{DriverError, DriverInput, PassProject, RuleDriver};
use gobby_workflows::engine::lifecycle::tool_identity;
use gobby_workflows::engine::native_driver::{BlockAuditRow, DriverStore, HubDriverStore};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use gobby_workflows::seams::{
    CheckoutReads, LocalCheckout, NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest,
};
use serde_json::{Map, Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use crate::nodes::hooks::claude_saved_results::{read_saved_result, saved_result_limit};
use crate::nodes::hooks::codex_observations::{CodexObservationLimits, SessionCodexObservations};

/// The rule pass a delivery runs through. The driver owns audit records and session
/// variables, and derives whether it may rewrite tool input from the event's source.
pub struct RulePass {
    pub driver: Arc<dyn RuleDriver>,
    pub tool_classes: ToolClassPolicy,
}

/// Where the session reads report status effects.
pub struct HookStatusSink(pub StatusSink);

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

/// The projects domain's cwd-marker checkout writer, as a context extension.
pub struct CwdMarkerCheckouts(pub Arc<dyn CwdMarkerCheckoutPort + Send>);

/// The hub's delivery receipt preparation, as a context extension.
pub struct ReceiptStore(pub Arc<dyn ReceiptPreparation>);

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
            deadline,
            mut admission,
        } = delivery;
        let source = envelope.source.clone();
        let kind = match select(&source) {
            Some(
                kind @ (AdapterKind::ClaudeCode
                | AdapterKind::CodexHooks
                | AdapterKind::Droid
                | AdapterKind::Grok),
            ) => kind,
            _ => return Err(unavailable(format!("no adapter execution for {source}"))),
        };
        let pass = self
            .context
            .extension::<RulePass>()
            .ok_or_else(|| unavailable("no rule pass is bound"))?;
        let sink = self
            .context
            .extension::<HookStatusSink>()
            .ok_or_else(|| unavailable("no session status sink is bound"))?;
        let pool = self
            .context
            .serve_pool()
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
        let rows = HookRows::new(&pool, &sink.0, None, hub);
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
        let adapter = Arc::new(Translator {
            kind,
            saved_result,
            overflow,
            envelope,
            admitted_header,
            live_decision_id,
            platform_session_id,
            scope,
            codex,
            hub,
            row: codex_row,
        });
        let Some(mut event) = adapter.translate(overflow_permit).await? else {
            return Ok(AdapterOutcome {
                response: Map::new(),
                evaluated: false,
            });
        };

        let reads = BindingReads {
            rows: &rows,
            pool: &pool,
        };
        let hub_machine = hub.to_string();
        let resolution = resolve_hook_project(&mut event, scope, &hub_machine, &reads)
            .await
            .map_err(|error| project_error(&error))?;
        let project = match resolution {
            Resolution::Skipped { .. } => {
                return Ok(AdapterOutcome {
                    response: adapter.render(HookResponse::default()).await?,
                    evaluated: false,
                });
            }
            Resolution::Project { id, marker, .. } => {
                // Only a hub cwd marker carries one: Python registers its checkout inside
                // resolution (project_context.py:65), on the hub's own machine id.
                if let Some(marker) = marker {
                    let writer = self
                        .context
                        .extension::<CwdMarkerCheckouts>()
                        .ok_or_else(|| unavailable("no checkout registration port is bound"))?;
                    register_marker(writer.0.as_ref(), hub, &marker)
                        .await
                        .map_err(|refusal| registration_error(&refusal))?;
                }
                Uuid::parse_str(&id)
                    .map_err(|_| failed(format!("invalid hook project id: {id}")))?
            }
        };

        let session_id = if adapter.codex.is_some() {
            adapter.row.as_ref().map(|row| row.id)
        } else {
            bound_session(
                &rows,
                header.as_deref(),
                admitted_machine,
                &event.session_id,
                event.source,
            )
            .await
            .map(|row| row.id)
        };
        let evaluated = pass
            .driver
            .evaluate(DriverInput {
                event: &mut event,
                session_id,
                project: PassProject::Project(project),
                checkout_origin: scope,
                tool_classes: &pass.tool_classes,
                deadline,
                admission: &mut *admission,
            })
            .await;
        let (decision, mut staged_effects) = match evaluated {
            Ok(outcome) => (outcome.response, outcome.staged_effects),
            Err(error) => (
                failed_pass(&pool, &event, session_id, error).await?,
                StagedEffects::default(),
            ),
        };
        let tool_decision = is_tool_decision(&source, &adapter.envelope.hook_type);
        let (mut response, context_shown) = adapter.render_decision(decision).await?;
        if !context_shown {
            // A receipt must not mark what the CLI never saw as delivered.
            staged_effects = StagedEffects::default();
        }
        // The store picks receipts by session id alone, so only a bound session asks it.
        let receipt_session = session_id.map(|id| id.to_string());
        // hooks.py:261-263: `Envelope::delivery` names it `live-<id>`, else the stripped header.
        let delivery_id = adapter.delivery().input_data["source_event_id"]
            .as_str()
            .map(str::to_owned);
        let request = receipt_session.as_deref().zip(delivery_id.as_deref()).map(
            |(session_id, envelope_id)| ReceiptRequest {
                scope,
                session_id,
                envelope_id,
                execution_num: None,
                staged_effects: &staged_effects,
                skip_empty_receipt: tool_decision,
            },
        );
        let store = self.context.extension::<ReceiptStore>();
        let port = store.as_ref().map_or(
            &UnboundReceiptPreparation as &dyn ReceiptPreparation,
            |store| store.0.as_ref(),
        );
        // receipt_redelivery.py:113-114, :138-144: without a receipt the response stands.
        if let Some(receipt) = prepare_delivery_receipt(port, request).await {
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

type NativeError = Box<dyn Error + Send + Sync>;

/// What a Codex step reads its session's rollout with.
struct CodexReads {
    port: Arc<CodexObservationsPort>,
    /// The transcript service's permits, which bound every blocking transcript read.
    permits: Arc<Semaphore>,
    limits: CodexObservationLimits,
}

/// What a Grok delivery's overflow file is read with: the sessions root and the proven session.
struct GrokOverflow {
    root: PathBuf,
    session: String,
}

/// One delivery's adapter steps. Each step builds its adapter inside one synchronous call,
/// so no adapter, checkout read or Codex observation is held across an await. It owns the
/// delivery apart from its admission, so a step that reads files can run on the blocking pool.
struct Translator {
    kind: AdapterKind,
    /// The text of the saved result a Claude delivery's notice names, or why it was not read.
    saved_result: io::Result<String>,
    /// Present only for a Grok delivery whose overflow file may be read.
    overflow: Option<GrokOverflow>,
    envelope: Envelope,
    admitted_header: Option<String>,
    live_decision_id: Option<String>,
    platform_session_id: Option<String>,
    scope: EpochScope,
    /// Present only for a Codex delivery.
    codex: Option<CodexReads>,
    hub: Uuid,
    /// The delivery's checked session row, when it has one.
    row: Option<SessionRow>,
}

impl Translator {
    fn delivery(&self) -> AdapterDelivery<'_> {
        self.envelope.delivery(
            self.admitted_header.as_deref(),
            self.live_decision_id.as_deref(),
            self.platform_session_id.as_deref(),
        )
    }

    /// `overflow` is the permit of a Grok delivery's overflow read.
    async fn translate(
        self: &Arc<Self>,
        overflow: Option<OwnedSemaphorePermit>,
    ) -> Result<Option<HookEvent>, AdapterExecutionError> {
        let permit = match overflow {
            None => self.codex_permit().await?,
            held => held,
        };
        self.step(permit, |native, delivery| native.to_event(delivery))
            .await
    }

    /// Renders through a fresh adapter; a Codex render builds its observations again.
    async fn render(
        self: &Arc<Self>,
        response: HookResponse,
    ) -> Result<Map<String, Value>, AdapterExecutionError> {
        let permit = self.codex_permit().await?;
        self.step(permit, |native, _| native.to_native(response))
            .await
    }

    /// Renders the pass's answer, and whether its context went with it. A denial whose
    /// context cannot be carried is rendered again without it, so the tool stays blocked.
    /// Any other answer keeps the error.
    async fn render_decision(
        self: &Arc<Self>,
        response: HookResponse,
    ) -> Result<(Map<String, Value>, bool), AdapterExecutionError> {
        let bare = HookResponse {
            decision: response.decision,
            reason: response.reason.clone(),
            permission_decision: response.permission_decision,
            ..HookResponse::default()
        };
        let permit = self.codex_permit().await?;
        self.step(permit, move |native, _| {
            let error = match native.to_native(response) {
                Err(error) if error.is::<ContextError>() => error,
                rendered => return rendered.map(|rendered| (rendered, true)),
            };
            match native.to_native(bare) {
                Ok(denial) if encodes_denial(&denial) => {
                    // hooks.py:868-872. The error names context parts, never their text.
                    tracing::warn!("hook execution failed: {error}");
                    Ok((denial, false))
                }
                _ => Err(error),
            }
        })
        .await
    }

    /// The permit of a Codex step, whose observations read files. The caller owns the
    /// deadline, so waiting for a permit adds no timeout.
    async fn codex_permit(&self) -> Result<Option<OwnedSemaphorePermit>, AdapterExecutionError> {
        let Some(codex) = &self.codex else {
            return Ok(None);
        };
        let permit = Arc::clone(&codex.permits)
            .acquire_owned()
            .await
            .map_err(|_| failed("the transcript service is closed"))?;
        Ok(Some(permit))
    }

    /// Runs a step that reads files, one with a permit, on the blocking pool. The permit
    /// moves into the step, so an abandoned delivery frees it when the step ends.
    async fn step<T: Send + 'static>(
        self: &Arc<Self>,
        permit: Option<OwnedSemaphorePermit>,
        step: impl FnOnce(&dyn Native, &AdapterDelivery<'_>) -> Result<T, NativeError> + Send + 'static,
    ) -> Result<T, AdapterExecutionError> {
        let Some(permit) = permit else {
            return self.with_adapter(step);
        };
        let translator = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            translator.with_adapter(step)
        })
        .await
        .map_err(|_| failed("the adapter step did not finish"))?
    }

    fn with_adapter<T>(
        &self,
        step: impl FnOnce(&dyn Native, &AdapterDelivery<'_>) -> Result<T, NativeError>,
    ) -> Result<T, AdapterExecutionError> {
        let delivery = self.delivery();
        let hook_type = self.envelope.hook_type.as_str();
        let cwd = self
            .envelope
            .input_data
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("");
        let local = LocalCheckout::default();
        let mut backend = UnboundCheckoutBackend;
        let mut reads = CheckoutReads::new(self.scope, cwd, &local, &mut backend);
        let result = match &self.codex {
            Some(codex) => {
                let observations =
                    (codex.port.0)(self.scope, self.hub, self.row.as_ref(), codex.limits);
                step(
                    &CodexAdapter::new(hook_type, self.scope, &mut reads, observations.as_ref()),
                    &delivery,
                )
            }
            None => match self.kind {
                AdapterKind::Grok => step(
                    &GrokStep {
                        hook_type,
                        scope: self.scope,
                        overflow: self.overflow.as_ref(),
                        reads: RefCell::new(&mut reads),
                    },
                    &delivery,
                ),
                AdapterKind::Droid => step(
                    &DroidStep {
                        hook_type,
                        scope: self.scope,
                        reads: RefCell::new(&mut reads),
                    },
                    &delivery,
                ),
                _ => step(
                    &ClaudeAdapter::new(hook_type, self.scope, &mut reads).with_spill_reader(
                        &|_| match &self.saved_result {
                            Ok(text) => Ok(text.clone()),
                            Err(error) => Err(error.kind().into()),
                        },
                    ),
                    &delivery,
                ),
            },
        };
        result.map_err(|error| failed(error.to_string()))
    }
}

/// The two adapter steps the binding runs, over any adapter.
trait Native {
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError>;
    fn to_native(&self, response: HookResponse) -> Result<Map<String, Value>, NativeError>;
}

impl<A> Native for A
where
    A: Adapter<Event = HookEvent, Response = HookResponse, Error = NativeError>,
{
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError> {
        self.translate_to_hook_event(delivery)
    }

    fn to_native(&self, response: HookResponse) -> Result<Map<String, Value>, NativeError> {
        self.translate_from_hook_response(response)
    }
}

/// Grok's steps. A root that cannot be held reads no overflow, so the result keeps its text.
struct GrokStep<'a, 'checkout> {
    hook_type: &'a str,
    scope: EpochScope,
    overflow: Option<&'a GrokOverflow>,
    reads: RefCell<&'a mut CheckoutReads<'checkout, UnboundCheckoutBackend>>,
}

impl Native for GrokStep<'_, '_> {
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError> {
        let mut reads = self.reads.borrow_mut();
        let reader = self
            .overflow
            .and_then(|overflow| GrokSpillReader::new(&overflow.root, &overflow.session).ok());
        Ok(GrokAdapter::new(self.scope).translate_event(delivery, &mut reads, reader.as_ref())?)
    }

    fn to_native(&self, response: HookResponse) -> Result<Map<String, Value>, NativeError> {
        Ok(GrokAdapter::new(self.scope).translate_response(self.hook_type, response)?)
    }
}

/// Droid's steps. No transcript reader is bound, so it takes the no-transcript outcome.
struct DroidStep<'a, 'checkout> {
    hook_type: &'a str,
    scope: EpochScope,
    reads: RefCell<&'a mut CheckoutReads<'checkout, UnboundCheckoutBackend>>,
}

impl Native for DroidStep<'_, '_> {
    fn to_event(&self, delivery: &AdapterDelivery<'_>) -> Result<Option<HookEvent>, NativeError> {
        let mut reads = self.reads.borrow_mut();
        let event = DroidAdapter::new(self.scope, &UnboundHelp).translate_event(
            delivery,
            &mut reads,
            None::<&mut io::Empty>,
        )?;
        // droid.py:131-138, key names only.
        if let Some(event) = &event
            && event.event_type == HookEventType::SessionStart
            && event.session_id.is_empty()
        {
            let mut keys: Vec<_> = delivery
                .input_data
                .as_object()
                .into_iter()
                .flat_map(Map::keys)
                .collect();
            keys.sort();
            tracing::warn!(input_data_keys = ?keys, "Droid SessionStart missing session id");
        }
        Ok(event)
    }

    fn to_native(&self, response: HookResponse) -> Result<Map<String, Value>, NativeError> {
        Ok(DroidAdapter::new(self.scope, &UnboundHelp)
            .translate_response(self.hook_type, response)?)
    }
}

/// Help routing until HOOK-2 supplies the installed policy: every prompt stays as sent.
struct UnboundHelp;

impl HelpRouting for UnboundHelp {
    fn help_prefix(&self, _prompt: &str) -> Option<String> {
        None
    }

    fn rewrite_skill_expansion(&self, _expansion: &SkillExpansion<'_>) -> Option<String> {
        None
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

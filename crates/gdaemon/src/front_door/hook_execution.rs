//! The adapter execution binding: one admitted Claude or Codex delivery through its
//! adapter, the hook's project and session, and the rule pass (Python's
//! `adapter.handle_native(payload, hook_manager)`).
//!
//! Every read binds the admitted machine. A missing piece answers `Unavailable`, so the
//! door fails closed instead of treating it as an allow that skips the rule pass.

use std::error::Error;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use gobby_core::family::FamilyContext;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterOutcome, AdmittedDelivery,
};
use gobby_ingress::adapters::capabilities::is_tool_decision;
use gobby_ingress::adapters::claude::ClaudeAdapter;
use gobby_ingress::adapters::codex::{CodexAdapter, CodexObservations};
use gobby_ingress::adapters::{Adapter, AdapterKind, select};
use gobby_ingress::cwd_marker_checkout::{
    CheckoutRegistrationError, CwdMarker, CwdMarkerCheckoutPort, register_marker,
};
use gobby_ingress::envelope::AdapterDelivery;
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
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_workflows::engine::driver::{DriverInput, PassProject, RuleDriver};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, HookResponse, SessionSource};
use gobby_workflows::seams::{
    CheckoutReads, LocalCheckout, NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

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

/// The production factory. No rollout root is trusted yet, so it observes nothing.
pub fn session_codex_observations(_home: Option<&Path>) -> CodexObservationsPort {
    CodexObservationsPort(Arc::new(|scope, hub, row, limits| {
        let roots = TranscriptRoots {
            transcript_roots: &[],
            archive_dir: Path::new(""),
        };
        Box::new(
            SessionCodexObservations::from_session(scope, hub, row, &roots).with_limits(limits),
        )
    }))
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
        mut delivery: AdmittedDelivery,
    ) -> Result<AdapterOutcome, AdapterExecutionError> {
        let source = delivery.envelope.source.clone();
        let kind = match select(&source) {
            Some(kind @ (AdapterKind::ClaudeCode | AdapterKind::CodexHooks)) => kind,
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
            AdapterKind::CodexHooks => Some(
                self.context
                    .extension::<CodexObservationsPort>()
                    .ok_or_else(|| unavailable("no Codex observations are bound"))?,
            ),
            _ => None,
        };
        let rows = HookRows::new(&pool, &sink.0, None, hub);
        let admitted_machine = match delivery.scope {
            EpochScope::Local => hub,
            EpochScope::Remote(machine) => machine,
        };
        let header = delivery.platform_session_id.clone();
        // Codex observations are built to translate, so a Codex row is checked before the
        // event exists, on the id the adapter copies into it.
        let codex_row = if codex.is_some() {
            let external_id = delivery
                .envelope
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
        let adapter = Translator {
            codex: codex.as_deref(),
            hub,
            row: codex_row.as_ref(),
        };
        let Some(mut event) = adapter.translate(&delivery)? else {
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
        let resolution = resolve_hook_project(&mut event, delivery.scope, &hub_machine, &reads)
            .await
            .map_err(|error| project_error(&error))?;
        let project = match resolution {
            Resolution::Skipped { .. } => {
                return Ok(AdapterOutcome {
                    response: adapter.render(&delivery, HookResponse::default())?,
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

        let session_id = if codex.is_some() {
            codex_row.as_ref().map(|row| row.id)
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
        let outcome = pass
            .driver
            .evaluate(DriverInput {
                event: &mut event,
                session_id,
                project: PassProject::Project(project),
                checkout_origin: delivery.scope,
                tool_classes: &pass.tool_classes,
                deadline: delivery.deadline,
                admission: &mut *delivery.admission,
            })
            .await
            .map_err(|error| failed(format!("rule pass failed: {error:?}")))?;
        let tool_decision = is_tool_decision(&source, &delivery.envelope.hook_type);
        let mut response = adapter.render(&delivery, outcome.response)?;
        // The store picks receipts by session id alone, so only a bound session asks it.
        let receipt_session = session_id.map(|id| id.to_string());
        // hooks.py:261-263: `Envelope::delivery` names it `live-<id>`, else the stripped header.
        let delivery_id = delivery.adapter_delivery().input_data["source_event_id"]
            .as_str()
            .map(str::to_owned);
        let request = receipt_session.as_deref().zip(delivery_id.as_deref()).map(
            |(session_id, envelope_id)| ReceiptRequest {
                scope: delivery.scope,
                session_id,
                envelope_id,
                execution_num: None,
                staged_effects: &outcome.staged_effects,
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

/// Builds each adapter inside one synchronous call, so no adapter, checkout read or
/// Codex observation is held across an await.
struct Translator<'a> {
    /// Present for a Codex delivery, absent for a Claude one.
    codex: Option<&'a CodexObservationsPort>,
    hub: Uuid,
    /// The delivery's checked session row, when it has one.
    row: Option<&'a SessionRow>,
}

impl Translator<'_> {
    fn translate(
        &self,
        delivery: &AdmittedDelivery,
    ) -> Result<Option<HookEvent>, AdapterExecutionError> {
        self.with_adapter(delivery, |native| {
            native.to_event(&delivery.adapter_delivery())
        })
    }

    /// Renders through a fresh adapter; a Codex render builds its observations again.
    fn render(
        &self,
        delivery: &AdmittedDelivery,
        response: HookResponse,
    ) -> Result<Map<String, Value>, AdapterExecutionError> {
        self.with_adapter(delivery, |native| native.to_native(response))
    }

    fn with_adapter<T>(
        &self,
        delivery: &AdmittedDelivery,
        step: impl FnOnce(&dyn Native) -> Result<T, NativeError>,
    ) -> Result<T, AdapterExecutionError> {
        let hook_type = delivery.envelope.hook_type.as_str();
        let cwd = delivery
            .envelope
            .input_data
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("");
        let local = LocalCheckout::default();
        let mut backend = UnboundCheckoutBackend;
        let mut reads = CheckoutReads::new(delivery.scope, cwd, &local, &mut backend);
        let result = match self.codex {
            Some(port) => {
                let limits = CodexObservationLimits::default();
                let observations = (port.0)(delivery.scope, self.hub, self.row, limits);
                step(&CodexAdapter::new(
                    hook_type,
                    delivery.scope,
                    &mut reads,
                    observations.as_ref(),
                ))
            }
            // The adapter's default reader is unbounded and follows links. Until a contained
            // one is bound, a saved result's notice stays as it arrived.
            None => step(
                &ClaudeAdapter::new(hook_type, delivery.scope, &mut reads)
                    .with_spill_reader(&|_| Err(ErrorKind::PermissionDenied.into())),
            ),
        };
        result.map_err(|error| failed(error.to_string()))
    }
}

/// The two adapter steps the binding runs, over either adapter.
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

/// The pass's session: the header's row, only when it belongs to the admitted machine
/// and carries this hook's CLI session id and source.
async fn bound_session(
    rows: &HookRows<'_>,
    header: Option<&str>,
    machine: Uuid,
    external_id: &str,
    source: SessionSource,
) -> Option<SessionRow> {
    let id = Uuid::parse_str(header?).ok()?;
    let row = rows.get(id).await.ok().flatten()?;
    (row.machine_id == machine && row.external_id == external_id && row.source == source.as_str())
        .then_some(row)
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

    /// Python's `find_active_by_external_id`, without its live-status filter until a
    /// session reader carries it.
    fn active_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let row = self
                .rows
                .find_by_external_id_any_project(external_id, source, Some("terminal"))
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

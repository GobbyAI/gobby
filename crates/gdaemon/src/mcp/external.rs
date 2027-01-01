//! External MCP dispatch and lifecycle owned by the gateway.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use gobby_ai::llm::TextGenerationService;
use gobby_core::embedding_generation::EmbeddingGenerationState;
use gobby_core::family::ConfigEpoch;
use gobby_core::mcp::ToolCaller;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::BoxFut;
use gobby_core::tool_results::envelope::ResultForm;
use gobby_runtime::secrets::SecretStore;
use serde_json::Value;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::lifecycle::worker_ops::McpInventory;
use crate::mcp_client::{
    ConnectionStatus, McpErrorCode, McpOp, McpReply, McpRequest, Pool as ClientPool, PoolConfig,
    ServerSpec,
};

use super::authority::{AuthorityClass, DispatchedPair};
use super::cancel::{Registry, Scope};
use super::compat_client::REQUEST_MAX_BYTES;
use super::completion::{self, Finish, ReplyPreparation};
use super::dispatch::{CallContext, CanonicalCall, PreDispatch};
use super::intercept::{self, NativeTools, Target};
use super::oauth::{stored_bearer, stored_bearer_in};
use super::preflight::Served;
use super::proxy_backend::{RestAnswer, RestForm, legacy_tool_result};
use super::registry::lifecycle::lock_matching_connection;
use super::registry::spec::{ResolvedSpec, SpecError, build_spec_in, build_spec_with_bearer};
use super::registry::{self, ServerRow};
use super::rest::break_glass::ExternalRestScope;
use super::rest_shapes;
use super::session::{SessionTable, Ticket};

mod connections;
mod failure;
mod inventory;
mod lifecycle;
mod repair;
mod result_defaults;
mod worker;

pub(in crate::mcp) use connections::failure_text;
use failure::{CANCELLED, FENCED, PREPARE_TIMEOUT, TIMEOUT, oauth_target, transport_failure};
pub(in crate::mcp) use failure::{Failure, REFUSED};
use inventory::parse_inventory;
pub(crate) use lifecycle::RegistryEffectContext;
pub(in crate::mcp) use lifecycle::refresh_budget;

const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_OPEN: u8 = 0;
const CALL_CANCELLED: u8 = 1;
const CALL_ANSWERED: u8 = 2;

pub(super) enum ArgumentMode {
    AsSupplied,
    SchemaDeclared,
}

/// Writes the search vector of one stored external tool, behind the daemon-wide write permit.
pub trait ToolVectors: Send + Sync {
    /// Succeeds only once the vector is stored. Run it to its end: dropping it frees the
    /// permit while its write may still go on.
    fn write(&self, project: Uuid, tool: Uuid) -> BoxFut<'_, anyhow::Result<()>>;
}

#[derive(Debug)]
pub(crate) struct WorkerInventoryUnavailable;

/// The worker inventory retained for one catalog operation. A backend without
/// a worker inventory source can build a catalog from its other sources alone.
#[derive(Clone, Default)]
pub(crate) struct WorkerInventorySnapshot(Option<(Arc<ExternalBackend>, Arc<McpInventory>)>);

impl WorkerInventorySnapshot {
    pub(crate) fn inventory(&self) -> Option<&McpInventory> {
        self.0.as_ref().map(|(_, inventory)| inventory.as_ref())
    }

    pub(crate) fn check_current(&self) -> Result<(), WorkerInventoryUnavailable> {
        // Each attachment owns a fresh Arc, even if its inventory is identical.
        if let Some((backend, inventory)) = &self.0
            && !backend
                .worker_inventory()
                .is_some_and(|current| Arc::ptr_eq(inventory, &current))
        {
            return Err(WorkerInventoryUnavailable);
        }
        Ok(())
    }
}

/// Optional external backend supplied to the native gateway.
pub struct ExternalBackend {
    worker_ops: Option<crate::lifecycle::worker_ops::WorkerOps>,
    db: Arc<Pool>,
    secrets: SecretStore,
    clients: Arc<ClientPool>,
    journal: EmbeddingGenerationState,
    policy: Arc<dyn PreDispatch>,
    config: OnceLock<tokio::sync::watch::Receiver<ConfigEpoch>>,
    description_model: OnceLock<Arc<TextGenerationService>>,
    seen: Mutex<HashMap<(Uuid, String), Uuid>>,
    /// Servers whose last preparation lacked a secret or an authorization.
    unconfigured: Mutex<HashMap<Uuid, Vec<String>>>,
    empty_inventory: Mutex<HashMap<Uuid, String>>,
    #[cfg(feature = "mcp-fixture")]
    inventory_fixture_budget: Option<Duration>,
}

pub(super) struct Attempt {
    project: Uuid,
    fence: FenceCapture,
    deadline: Instant,
    server: ServerIdentity,
    break_glass: bool,
}

#[derive(PartialEq, Eq)]
struct ServerIdentity {
    id: Uuid,
    project: Uuid,
    name: String,
}

impl From<&ServerRow> for ServerIdentity {
    fn from(row: &ServerRow) -> Self {
        Self {
            id: row.id,
            project: row.project_id,
            name: row.name.clone(),
        }
    }
}

#[derive(Clone)]
pub(super) struct ExternalCancel {
    clients: Arc<ClientPool>,
    id: String,
    state: Arc<AtomicU8>,
}

impl ExternalCancel {
    pub(super) fn cancel(&self) -> bool {
        if self
            .state
            .compare_exchange(
                CALL_OPEN,
                CALL_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        self.clients.cancel(&self.id);
        true
    }

    fn cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == CALL_CANCELLED
    }

    /// Cancellation and accepting the reply compete for the same call state.
    fn accept_reply(&self) -> bool {
        self.state
            .compare_exchange(
                CALL_OPEN,
                CALL_ANSWERED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

impl ExternalBackend {
    pub fn new(
        db: Arc<Pool>,
        home: &Path,
        config: PoolConfig,
        policy: Arc<dyn PreDispatch>,
    ) -> Self {
        Self {
            secrets: SecretStore::new(Arc::clone(&db), home.to_owned()),
            worker_ops: None,
            journal: EmbeddingGenerationState::new(Arc::clone(&db)),
            db,
            clients: Arc::new(ClientPool::new(config)),
            policy,
            config: OnceLock::new(),
            description_model: OnceLock::new(),
            seen: Mutex::default(),
            unconfigured: Mutex::default(),
            empty_inventory: Mutex::default(),
            #[cfg(feature = "mcp-fixture")]
            inventory_fixture_budget: None,
        }
    }

    pub(crate) fn with_worker_inventory(
        mut self,
        ops: crate::lifecycle::worker_ops::WorkerOps,
    ) -> Self {
        self.worker_ops = Some(ops);
        self
    }

    pub(super) fn worker_inventory(&self) -> Option<Arc<McpInventory>> {
        self.worker_ops.as_ref()?.mcp_inventory()
    }

    pub(super) fn requires_worker_inventory(&self) -> bool {
        self.worker_ops.is_some()
    }

    pub(crate) fn worker_inventory_snapshot(
        self: &Arc<Self>,
    ) -> Result<WorkerInventorySnapshot, WorkerInventoryUnavailable> {
        match self.worker_inventory() {
            Some(inventory) => Ok(WorkerInventorySnapshot(Some((Arc::clone(self), inventory)))),
            None if self.requires_worker_inventory() => Err(WorkerInventoryUnavailable),
            None => Ok(WorkerInventorySnapshot::default()),
        }
    }

    pub(super) fn owns_external_namespace(&self, name: &str) -> bool {
        self.worker_ops.is_none()
            || self
                .worker_inventory()
                .is_some_and(|inventory| !inventory.contains_key(name))
    }

    /// Gives fixture discovery a budget independent of the caller deadline.
    #[cfg(feature = "mcp-fixture")]
    pub fn with_inventory_fixture_budget(mut self, budget: Duration) -> Self {
        self.inventory_fixture_budget = Some(budget);
        self
    }

    /// Supplies the configuration stream for native tool and background callers.
    pub fn bind_config(&self, config: tokio::sync::watch::Receiver<ConfigEpoch>) {
        let _ = self.config.set(config);
    }

    pub(crate) fn config_epoch(&self) -> ConfigEpoch {
        self.config
            .get()
            .map(|config| config.borrow().clone())
            .unwrap_or_else(ConfigEpoch::unpublished)
    }

    pub(crate) fn bind_description_model(&self, model: Arc<TextGenerationService>) {
        let _ = self.description_model.set(model);
    }

    pub fn status(&self) -> Vec<ConnectionStatus> {
        self.clients.status()
    }

    pub(super) fn policy(&self) -> &Arc<dyn PreDispatch> {
        &self.policy
    }

    pub(super) fn cancel_handle(&self) -> ExternalCancel {
        ExternalCancel {
            clients: Arc::clone(&self.clients),
            id: Uuid::new_v4().to_string(),
            state: Arc::default(),
        }
    }

    /// Resolve the caller's server identity before policy runs. Preparation later rechecks
    /// this ID, so an unrelated row admitted under the same name cannot take its place.
    pub(super) async fn begin(
        &self,
        context: &CallContext,
        call: &CanonicalCall,
        timeout: Option<f64>,
        break_glass: Option<&ExternalRestScope>,
    ) -> Result<Attempt, Failure> {
        let project = context
            .project_id
            .as_deref()
            .and_then(|id| id.parse().ok())
            .ok_or(REFUSED)?;
        if let Some(scope) = break_glass {
            if scope.project() != project
                || !context.session_id.is_empty()
                || context.effect_authority.is_some()
                || context.authorized_scope.get().is_some()
            {
                return Err(REFUSED);
            }
        } else {
            let authority = context.effect_authority.as_ref().ok_or(REFUSED)?;
            if let ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. } =
                authority.tool_caller()
                && Uuid::parse_str(&project_id).ok() != Some(project)
            {
                return Err(REFUSED);
            }
        }
        let budget = timeout
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .unwrap_or(TOOL_TIMEOUT);
        let deadline = context.policy_deadline(budget.min(Duration::from_secs(u32::MAX.into())));
        let fence = self.capture();
        let row = timeout_at(deadline, self.resolve(project, &call.server))
            .await
            .map_err(|_| PREPARE_TIMEOUT)??;
        if !self.owns_external_namespace(&row.name) {
            return Err(REFUSED);
        }
        Ok(Attempt {
            project,
            fence,
            deadline,
            server: ServerIdentity::from(&row),
            break_glass: break_glass.is_some(),
        })
    }

    pub(super) async fn invoke(
        &self,
        context: &CallContext,
        original: &CanonicalCall,
        call: &CanonicalCall,
        attempt: Attempt,
        cancel: ExternalCancel,
        argument_mode: ArgumentMode,
    ) -> Result<Value, Failure> {
        let allow_stored_oauth = if attempt.break_glass {
            // Preparation may read a stored bearer. It never starts an OAuth flow.
            true
        } else {
            let scope = context.authorized_scope.get().ok_or(REFUSED)?;
            if context.effect_authority.as_ref() != Some(scope.authority())
                || scope.dispatch_project_id().and_then(|id| id.parse().ok())
                    != Some(attempt.project)
            {
                return Err(REFUSED);
            }
            matches!(
                scope.authority().class(),
                AuthorityClass::ApiKey | AuthorityClass::Browser
            ) || context.worker_fence.is_some()
        };
        if !super::intercept::admits_effect(&**self.policy(), context) {
            return Err(FENCED);
        }
        let expected = original
            .server
            .eq_ignore_ascii_case(&call.server)
            .then_some(&attempt.server);
        let (row, resolved) = timeout_at(
            attempt.deadline,
            self.prepare(
                attempt.project,
                &call.server,
                expected,
                &attempt.fence,
                allow_stored_oauth,
            ),
        )
        .await
        .map_err(|_| PREPARE_TIMEOUT)??;
        if !self.owns_external_namespace(&row.name) {
            return Err(REFUSED);
        }
        if !super::intercept::admits_effect(&**self.policy(), context) {
            return Err(FENCED);
        }
        if cancel.cancelled() {
            return Err(CANCELLED);
        }
        self.remember(attempt.project, &call.server, row.id);
        let mut arguments = call.arguments.clone();
        if matches!(argument_mode, ArgumentMode::SchemaDeclared) {
            let discovery = McpRequest {
                call_id: cancel.id.clone(),
                op: McpOp::ListTools,
                server: resolved.spec.clone(),
                tool: None,
                arguments: None,
                uri: None,
                timeout_ms: remaining_ms(attempt.deadline),
            };
            let result = self
                .request(&discovery, &row, &attempt.fence, attempt.deadline)
                .await?;
            let schema = parse_inventory(result)
                .ok()
                .and_then(|tools| tools.into_iter().find(|tool| tool.name == call.tool))
                .and_then(|tool| tool.input_schema)
                .filter(Value::is_object)
                .ok_or_else(|| {
                    Failure::new(
                        "TOOL_SCHEMA_UNAVAILABLE",
                        "External MCP tool input schema is unavailable",
                    )
                })?;
            let properties = schema.get("properties").and_then(Value::as_object);
            arguments.retain(|name, _| properties.is_some_and(|known| known.contains_key(name)));
            if serde_json::to_vec(&arguments).map_or(0, |encoded| encoded.len()) > REQUEST_MAX_BYTES
            {
                return Err(Failure::new(
                    "REQUEST_TOO_LARGE",
                    "External MCP tool arguments exceed the request limit",
                ));
            }
            if attempt.deadline <= Instant::now() {
                return Err(TIMEOUT);
            }
            if !super::intercept::admits_effect(&**self.policy(), context) {
                return Err(FENCED);
            }
            if cancel.cancelled() {
                return Err(CANCELLED);
            }
        }
        if let Some(budget) = &context.request_budget {
            budget.dispatched(&call.server, &call.tool);
        }
        let request = McpRequest {
            call_id: cancel.id.clone(),
            op: McpOp::CallTool,
            server: resolved.spec,
            tool: Some(call.tool.clone()),
            arguments: Some(arguments),
            uri: None,
            timeout_ms: remaining_ms(attempt.deadline),
        };
        let reply = self
            .request(&request, &row, &attempt.fence, attempt.deadline)
            .await;
        if !cancel.accept_reply() {
            return Err(CANCELLED);
        }
        let mut result = reply?;
        redact(&mut result, &resolved.redactions);
        Ok(result)
    }

    pub(super) async fn read_resource(
        &self,
        project: Uuid,
        server: &str,
        uri: String,
        oauth_operator: bool,
    ) -> Result<Value, Failure> {
        let started = Instant::now();
        let seconds = timeout_at(started + TOOL_TIMEOUT, super::rest::tool_timeout(&self.db))
            .await
            .unwrap_or(TOOL_TIMEOUT.as_secs_f64());
        let budget = Duration::from_secs_f64(seconds.min(f64::from(u32::MAX)));
        let deadline = started + budget;
        let fence = self.capture();
        let (row, resolved) = timeout_at(
            deadline,
            self.prepare(project, server, None, &fence, oauth_operator),
        )
        .await
        .map_err(|_| PREPARE_TIMEOUT)??;
        let request = McpRequest {
            call_id: Uuid::new_v4().to_string(),
            op: McpOp::ReadResource,
            server: resolved.spec,
            tool: None,
            arguments: None,
            uri: Some(uri),
            timeout_ms: remaining_ms(deadline),
        };
        self.remember(project, server, row.id);
        let mut result = timeout_at(deadline, self.request(&request, &row, &fence, deadline))
            .await
            .map_err(|_| TIMEOUT)??;
        redact(&mut result, &resolved.redactions);
        result_defaults::fill_resource(&mut result);
        Ok(result)
    }

    pub async fn shutdown(&self) {
        self.clients.shutdown().await;
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.unconfigured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.empty_inventory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    pub(crate) fn capture(&self) -> FenceCapture {
        FenceCapture::current_for(&self.db).unwrap_or_else(|| self.db.capture_fence())
    }

    async fn lookup(&self, project: Uuid, server: &str) -> Result<Option<ServerRow>, Failure> {
        let row = match Uuid::parse_str(server) {
            Ok(id) => registry::get_by_id(&self.db, project, id).await,
            Err(_) => registry::resolve(&self.db, project, server).await,
        };
        row.map_err(|_| FENCED)
    }

    async fn resolve(&self, project: Uuid, server: &str) -> Result<ServerRow, Failure> {
        let row = self.lookup(project, server).await?;
        let key = (project, server.to_lowercase());
        let last = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .copied();
        if let Some(last) = last
            && row.as_ref().is_none_or(|row| row.id != last)
        {
            // A project can shadow a still-valid global row. Leave that connection for
            // other authorized projects, and retire rows that were actually removed or renamed.
            let previous = registry::get_by_id(&self.db, project, last)
                .await
                .map_err(|_| FENCED)?;
            if previous.is_none_or(|row| !row.enabled || row.name != key.1) {
                self.clients.disconnect(Some(&last.to_string())).await;
            }
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key);
        }
        match row {
            Some(row) if row.enabled => Ok(row),
            Some(row) => {
                self.clients.disconnect(Some(&row.id.to_string())).await;
                self.seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&key);
                Err(REFUSED)
            }
            None => Err(Failure::not_found(project)),
        }
    }

    fn remember(&self, project: Uuid, server: &str, id: Uuid) {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((project, server.to_lowercase()), id);
    }

    async fn prepare(
        &self,
        project: Uuid,
        server: &str,
        expected: Option<&ServerIdentity>,
        fence: &FenceCapture,
        oauth_operator: bool,
    ) -> Result<(ServerRow, ResolvedSpec), Failure> {
        let row = self.resolve(project, server).await?;
        let identity = ServerIdentity::from(&row);
        if expected.is_some_and(|expected| *expected != identity) {
            return Err(REFUSED);
        }
        self.check_current(&row, fence, None).await?;
        let bearer = self
            .bearer(&row, oauth_operator)
            .await
            .inspect_err(|failure| {
                self.note_configuration(row.id, failure.auth_command.as_ref().map(|_| &[][..]));
            })?;
        let spec = build_spec_with_bearer(&self.db, &self.secrets, &row, bearer).await;
        self.note_configuration(
            row.id,
            match &spec {
                Err(SpecError::NeedsConfiguration { missing, .. }) => Some(missing),
                Err(
                    SpecError::ReservedSecretValue { .. } | SpecError::AuthorizationRequired { .. },
                ) => Some(&[]),
                _ => None,
            },
        );
        let spec = match spec {
            Ok(spec) => spec,
            Err(error) => {
                self.clients.disconnect(Some(&row.id.to_string())).await;
                return Err(match error {
                    SpecError::NeedsConfiguration { .. } => Failure::new(
                        "NEEDS_CONFIGURATION",
                        "External MCP server has a missing secret",
                    ),
                    SpecError::ReservedSecretValue { .. } => Failure::reserved_secret_value(&error),
                    SpecError::AuthorizationRequired { .. } => {
                        Failure::authorization_required(&row)
                    }
                    _ => REFUSED,
                });
            }
        };
        if ServerIdentity::from(&self.resolve(project, server).await?) != identity {
            return Err(REFUSED);
        }
        self.check_current(&row, fence, Some(&spec.spec)).await?;
        Ok((row, spec))
    }

    async fn bearer(
        &self,
        row: &ServerRow,
        oauth_operator: bool,
    ) -> Result<Option<String>, Failure> {
        if !row.requires_oauth || row.transport == "stdio" {
            return Ok(None);
        }
        if !oauth_operator {
            return Err(REFUSED);
        }
        let target = oauth_target(row)?;
        stored_bearer(&self.secrets, &target)
            .await
            .map(Some)
            .map_err(|_| Failure::authorization_required(row))
    }

    async fn connection_matches(
        &self,
        tx: &Transaction<'_>,
        row: &ServerRow,
        expected: Option<&ServerSpec>,
    ) -> anyhow::Result<bool> {
        let Some(current) = lock_matching_connection(tx, row).await? else {
            return Ok(false);
        };
        let Some(expected) = expected else {
            return Ok(true);
        };
        let bearer = if current.requires_oauth && current.transport != "stdio" {
            let target = oauth_target(&current)?;
            Some(stored_bearer_in(tx, &self.secrets, &target).await?)
        } else {
            None
        };
        let resolved = build_spec_in(tx, &self.secrets, &current, bearer).await?;
        Ok(&resolved.spec == expected)
    }

    async fn check_current(
        &self,
        row: &ServerRow,
        fence: &FenceCapture,
        expected: Option<&ServerSpec>,
    ) -> Result<(), Failure> {
        fence
            .clone()
            .scope(self.db.fenced_transaction(None, async |tx| {
                tx.check_external_authority(&self.db).await?;
                self.connection_matches(tx, row, expected)
                    .await
                    .map_err(|_| REFUSED)?
                    .then_some(())
                    .ok_or(REFUSED)
            }))
            .await
    }

    async fn request(
        &self,
        request: &McpRequest,
        row: &ServerRow,
        fence: &FenceCapture,
        deadline: Instant,
    ) -> Result<Value, Failure> {
        let reply = self
            .clients
            .request_checked(request, || {
                self.check_current(row, fence, Some(&request.server))
            })
            .await?;
        let reply = match (request.op, request.tool.as_deref()) {
            (McpOp::CallTool, Some(tool)) => self.repair_output(row, tool, reply, deadline).await,
            _ => reply,
        };
        match reply {
            McpReply::Ok { result, .. } => Ok(result),
            McpReply::Err(error)
                if row.requires_oauth && error.code == McpErrorCode::Unauthorized =>
            {
                Err(Failure::authorization_required(row))
            }
            // A peer may control the message, data and authentication challenge. The code is
            // the only transport error field allowed past this boundary.
            McpReply::Err(error) => Err(transport_failure(error.code)),
        }
    }
}

fn remaining_ms(deadline: Instant) -> u64 {
    u64::try_from(
        deadline
            .saturating_duration_since(Instant::now())
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn redact(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(text) => redact_text(text, secrets),
        Value::Array(items) => items.iter_mut().for_each(|value| redact(value, secrets)),
        Value::Object(fields) => {
            for (mut key, mut value) in std::mem::take(fields) {
                redact_text(&mut key, secrets);
                redact(&mut value, secrets);
                fields.insert(key, value);
            }
        }
        _ => {}
    }
}

fn redact_text(text: &mut String, secrets: &[String]) {
    for secret in secrets {
        if text.contains(secret.as_str()) {
            *text = text.replace(secret.as_str(), "[redacted]");
        }
    }
}

pub(super) struct GatewayCall {
    pub(super) context: CallContext,
    pub(super) caller: CanonicalCall,
    pub(super) canonical: CanonicalCall,
    pub(super) served: Served,
    pub(super) enforce: bool,
    pub(super) offload: bool,
    pub(super) cli_internal: bool,
    pub(super) intent: Option<String>,
    pub(super) timeout: Option<f64>,
    pub(super) discovery: Option<Arc<gobby_core::family::FamilyContext>>,
    pub(super) break_glass: Option<ExternalRestScope>,
}

pub(super) async fn dispatch(
    tools: Arc<NativeTools>,
    leg: GatewayCall,
    registry: &Arc<Registry>,
    scope: Option<&Scope>,
    call_id: Option<&str>,
    session: Option<(Arc<SessionTable>, Ticket)>,
) -> RestAnswer {
    if leg.break_glass.is_some()
        && (!matches!(leg.served, Served::RestCall | Served::RestPerTool)
            || leg.enforce
            || scope.is_some()
            || call_id.is_some()
            || session.is_some())
    {
        return RestAnswer::plain(REFUSED.reply(&leg.canonical));
    }
    let Some(external) = tools.external_for(&leg.canonical.server).cloned() else {
        return RestAnswer::plain(REFUSED.reply(&leg.canonical));
    };
    let cancel = external.cancel_handle();
    let running = match registry.admit_with(scope, call_id, Some(cancel.clone())) {
        Ok(running) => running,
        Err(refused) => {
            return RestAnswer::plain(refused.payload(&leg.canonical.server, &leg.canonical.tool));
        }
    };
    let budget = leg.context.request_budget.clone();
    let (server, tool) = (leg.canonical.server.clone(), leg.canonical.tool.clone());
    let work = async move {
        let _running = running;
        let result = dispatch_bound(&tools, &external, leg, cancel, session).await;
        if let Some(budget) = budget {
            budget.publish_reply(&result.result, result.form == RestForm::ToolResult);
        }
        result
    };
    intercept::detached(&server, &tool, work)
        .await
        .unwrap_or_else(RestAnswer::plain)
}

async fn dispatch_bound(
    tools: &NativeTools,
    external: &ExternalBackend,
    leg: GatewayCall,
    cancel: ExternalCancel,
    session: Option<(Arc<SessionTable>, Ticket)>,
) -> RestAnswer {
    let context = &leg.context;
    let original = &leg.canonical;
    // As in Python, only the socket's answers carry no suggestion.
    let socket = leg.served == Served::Socket;
    let refusal = |failure: Failure, call: &CanonicalCall| {
        let missing = failure.not_found_in.is_some();
        let mut result = failure.reply(call);
        if missing
            && !socket
            && let Some(target) = tools.table().aliases().target(&call.server)
            && let Some(error) = result["error"].as_str()
        {
            result["error"] = format!("{error}. Did you mean '{target}'?").into();
        }
        result
    };
    let attempt = match external
        .begin(context, original, leg.timeout, leg.break_glass.as_ref())
        .await
    {
        Ok(attempt) => attempt,
        Err(failure) => return RestAnswer::plain(refusal(failure, original)),
    };
    let call = if leg.enforce {
        let policy = &**external.policy();
        let _ = context.policy_not_after.set(
            attempt
                .deadline
                .min(context.policy_deadline(policy.deadline())),
        );
        match intercept::policy_route_where(
            |server, _| tools.external_for(server).is_some(),
            policy,
            context,
            original.clone(),
            false,
        )
        .await
        {
            Ok((call, Target::Native)) => call,
            Ok((call, Target::Proxy)) => return RestAnswer::plain(REFUSED.reply(&call)),
            Err(payload) => return RestAnswer::plain(payload),
        }
    } else {
        original.clone()
    };
    if cancel.cancelled() {
        return RestAnswer::plain(CANCELLED.reply(&call));
    }
    let _effect = match session {
        Some((table, ticket)) => match timeout_at(attempt.deadline, table.fence(&ticket)).await {
            Ok(Ok(effect)) => Some(effect),
            Ok(Err(_)) => return RestAnswer::plain(FENCED.reply(&call)),
            Err(_) => return RestAnswer::plain(PREPARE_TIMEOUT.reply(&call)),
        },
        None => None,
    };
    let argument_bytes = serde_json::to_vec(&call.arguments).map_or(0, |encoded| encoded.len());
    if argument_bytes > REQUEST_MAX_BYTES {
        return RestAnswer {
            form: RestForm::RequestTooLarge,
            result: rest_shapes::request_too_large(&call.server, &call.tool, argument_bytes),
        };
    }
    let deadline = attempt.deadline;
    let value = match external
        .invoke(
            context,
            original,
            &call,
            attempt,
            cancel,
            ArgumentMode::AsSupplied,
        )
        .await
    {
        Ok(value) => value,
        Err(failure) => {
            let connect_failed = failure.connect_failed;
            let mut result = refusal(failure, &call);
            if connect_failed
                && !socket
                && let Some(scope) = context.authorized_scope.get()
                && let Some(suggestions) = super::tool_discovery::remote_suggestions(
                    leg.discovery.as_deref(),
                    scope,
                    &call,
                    deadline,
                )
                .await
            {
                result["fallback_suggestions"] = suggestions;
            }
            return RestAnswer::plain(result);
        }
    };
    let scope = context.authorized_scope.get();
    // Python writes unset fields as null on REST and the socket, and leaves them out elsewhere.
    let full = matches!(
        leg.served,
        Served::RestCall | Served::RestPerTool | Served::Socket
    );
    let mut value = if full {
        value
    } else {
        legacy_tool_result(value)
    };
    if let Some(scope) = scope.filter(|_| !socket) {
        super::tool_discovery::enrich_remote_failure(
            leg.discovery.as_deref(),
            scope,
            &call,
            deadline,
            &mut value,
        )
        .await;
    }
    if full {
        result_defaults::fill(&mut value);
    }
    let result = if leg.break_glass.is_some() {
        if let Some(budget) = &context.request_budget {
            budget.result_known();
        }
        ReplyPreparation::prepare(
            &external.db,
            ReplyPreparation {
                context,
                call: &call,
                project_id: context.project_id.as_deref(),
                session_id: None,
                offload: leg.offload,
                intent: leg.intent.as_deref(),
                result: &value,
                form: ResultForm::CallToolResult,
            },
        )
        .await
        .unwrap_or(value)
    } else {
        completion::finish(
            &**tools.post_dispatch(),
            Finish {
                served: leg.served,
                context,
                caller: &leg.caller,
                fin: &call,
                dispatched_pair: DispatchedPair {
                    session_id: scope.and_then(|scope| scope.session_id()),
                    project_id: scope.and_then(|scope| scope.dispatch_project_id()),
                },
                enforce: leg.enforce,
                offload: leg.offload,
                cli_internal: leg.cli_internal,
                intent: leg.intent.as_deref(),
                form: ResultForm::CallToolResult,
            },
            value,
        )
        .await
    };
    let form = if result.get("content").is_some_and(Value::is_array)
        && result.get("error_code").is_none()
    {
        RestForm::ToolResult
    } else {
        RestForm::Plain
    };
    RestAnswer { result, form }
}

/// Installs the synthetic policy decision for the external gateway fixture.
#[cfg(feature = "mcp-fixture")]
pub fn authorize_fixture_scope(context: &super::dispatch::CallContext) {
    let scope = super::authority::AuthorizedScope::new(
        context.effect_authority.clone().expect("fixture authority"),
        Some(context.session_id.clone()),
        context.project_id.clone(),
        context.project_id.clone(),
    );
    let _ = context.authorized_scope.set(scope);
}

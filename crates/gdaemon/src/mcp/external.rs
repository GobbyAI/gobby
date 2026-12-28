//! External MCP dispatch and lifecycle owned by the gateway.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{Context, bail};
use gobby_ai::llm::TextGenerationService;
use gobby_core::embedding_generation::EmbeddingGenerationState;
use gobby_core::family::ConfigEpoch;
use gobby_core::mcp::{ToolCaller, ToolError};
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction, TransactionError};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::BoxFut;
use gobby_core::tool_results::envelope::ResultForm;
use gobby_runtime::secrets::SecretStore;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::mcp_client::{
    ConnectionStatus, McpErrorCode, McpOp, McpReply, McpRequest, Pool as ClientPool, PoolConfig,
    ServerSpec,
};

use super::authority::{AuthorityClass, DispatchedPair};
use super::cancel::{Registry, Scope};
use super::compat_client::REQUEST_MAX_BYTES;
use super::completion::{self, Finish};
use super::dispatch::{CallContext, CanonicalCall, PreDispatch};
use super::intercept::{self, NativeTools, Target};
use super::oauth::{OAuthTarget, stored_bearer, stored_bearer_in};
use super::preflight::Served;
use super::proxy_backend::{RestAnswer, RestForm, legacy_tool_result};
use super::registry::lifecycle::lock_matching_connection;
use super::registry::spec::{
    ResolvedSpec, SpecError, build_spec_in, build_spec_with_bearer, parse_transport,
};
use super::registry::write::{CachedTool, ToolChanges, replace_tools};
use super::registry::{self, ServerRow};
use super::rest_shapes;
use super::session::{SessionTable, Ticket};

mod connections;
mod lifecycle;
mod repair;

pub(in crate::mcp) use connections::failure_text;
pub(crate) use lifecycle::RegistryEffectContext;
pub(in crate::mcp) use lifecycle::refresh_budget;

const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_OPEN: u8 = 0;
const CALL_CANCELLED: u8 = 1;
const CALL_ANSWERED: u8 = 2;

/// Writes the search vector of one stored external tool, behind the daemon-wide write permit.
pub trait ToolVectors: Send + Sync {
    /// Succeeds only once the vector is stored. Run it to its end: dropping it frees the
    /// permit while its write may still go on.
    fn write(&self, project: Uuid, tool: Uuid) -> BoxFut<'_, anyhow::Result<()>>;
}

/// Optional external backend supplied to the native gateway.
pub struct ExternalBackend {
    db: Arc<Pool>,
    secrets: SecretStore,
    clients: Arc<ClientPool>,
    journal: EmbeddingGenerationState,
    policy: Arc<dyn PreDispatch>,
    config: OnceLock<tokio::sync::watch::Receiver<ConfigEpoch>>,
    description_model: OnceLock<Arc<TextGenerationService>>,
    seen: Mutex<HashMap<(Uuid, String), Uuid>>,
    /// Servers whose last preparation lacked a secret or an authorization.
    unconfigured: Mutex<HashSet<Uuid>>,
}

pub(super) struct Attempt {
    project: Uuid,
    fence: FenceCapture,
    deadline: Instant,
    server: ServerIdentity,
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

#[derive(Debug)]
pub(super) struct Failure {
    code: &'static str,
    message: &'static str,
    auth_command: Option<String>,
    connect_failed: bool,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for Failure {}

impl From<TransactionError> for Failure {
    fn from(_: TransactionError) -> Self {
        FENCED
    }
}

pub(super) const REFUSED: Failure = Failure::new(
    "SERVER_UNAVAILABLE",
    "External MCP server is unavailable in this project",
);
const FENCED: Failure = Failure::new(
    "BACKEND_UNAVAILABLE",
    "External MCP dispatch authority is unavailable",
);
const TIMEOUT: Failure = Failure::new(
    "TIMEOUT",
    "External MCP call timed out. If submitted, its outcome is unknown",
);
const PREPARE_TIMEOUT: Failure =
    Failure::new("TIMEOUT", "External MCP call timed out before submission");
const CANCELLED: Failure = Failure::new("CANCELLED", "External MCP call was cancelled");

impl Failure {
    const fn new(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message,
            auth_command: None,
            connect_failed: false,
        }
    }

    fn authorization_required(row: &ServerRow) -> Self {
        Self {
            auth_command: Some(oauth_command(row)),
            ..Self::new("AUTHORIZATION_REQUIRED", "MCP server needs authorization")
        }
    }

    fn public_message(&self) -> String {
        match &self.auth_command {
            Some(command) => format!("{}; run {command}", self.message),
            None => self.message.to_owned(),
        }
    }

    pub(super) fn reply(self, call: &CanonicalCall) -> Value {
        json!({
            "success": false,
            "error": self.public_message(),
            "error_code": self.code,
            "server_name": call.server,
            "tool_name": call.tool,
            "fallback_suggestions": [],
        })
    }
}

impl From<Failure> for ToolError {
    fn from(failure: Failure) -> Self {
        Self::Failed {
            code: failure.code.into(),
            message: failure.public_message(),
        }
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
            journal: EmbeddingGenerationState::new(Arc::clone(&db)),
            db,
            clients: Arc::new(ClientPool::new(config)),
            policy,
            config: OnceLock::new(),
            description_model: OnceLock::new(),
            seen: Mutex::default(),
            unconfigured: Mutex::default(),
        }
    }

    /// Supplies the configuration stream for native tool and background callers.
    pub(crate) fn bind_config(&self, config: tokio::sync::watch::Receiver<ConfigEpoch>) {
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
    ) -> Result<Attempt, Failure> {
        let project = context
            .project_id
            .as_deref()
            .and_then(|id| id.parse().ok())
            .ok_or(REFUSED)?;
        let authority = context.effect_authority.as_ref().ok_or(REFUSED)?;
        if let ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. } =
            authority.tool_caller()
            && Uuid::parse_str(&project_id).ok() != Some(project)
        {
            return Err(REFUSED);
        }
        let budget = timeout
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .unwrap_or(TOOL_TIMEOUT);
        let deadline = context.policy_deadline(budget.min(Duration::from_secs(u32::MAX.into())));
        let fence = self.capture();
        let row = timeout_at(deadline, self.resolve(project, &call.server))
            .await
            .map_err(|_| PREPARE_TIMEOUT)??;
        Ok(Attempt {
            project,
            fence,
            deadline,
            server: ServerIdentity::from(&row),
        })
    }

    pub(super) async fn invoke(
        &self,
        context: &CallContext,
        original: &CanonicalCall,
        call: &CanonicalCall,
        attempt: Attempt,
        cancel: ExternalCancel,
    ) -> Result<Value, Failure> {
        let scope = context.authorized_scope.get().ok_or(REFUSED)?;
        if context.effect_authority.as_ref() != Some(scope.authority())
            || scope.dispatch_project_id().and_then(|id| id.parse().ok()) != Some(attempt.project)
        {
            return Err(REFUSED);
        }
        let expected = original
            .server
            .eq_ignore_ascii_case(&call.server)
            .then_some(&attempt.server);
        let oauth_operator = matches!(
            scope.authority().class(),
            AuthorityClass::ApiKey | AuthorityClass::Browser
        );
        let (row, resolved) = timeout_at(
            attempt.deadline,
            self.prepare(
                attempt.project,
                &call.server,
                expected,
                &attempt.fence,
                oauth_operator,
            ),
        )
        .await
        .map_err(|_| PREPARE_TIMEOUT)??;
        if !super::intercept::admits_effect(&**self.policy(), context) {
            return Err(FENCED);
        }
        if cancel.cancelled() {
            return Err(CANCELLED);
        }
        if let Some(budget) = &context.request_budget {
            budget.dispatched(&call.server, &call.tool);
        }
        let request = McpRequest {
            call_id: cancel.id.clone(),
            op: McpOp::CallTool,
            server: resolved.spec,
            tool: Some(call.tool.clone()),
            arguments: Some(call.arguments.clone()),
            uri: None,
            timeout_ms: remaining_ms(attempt.deadline),
        };
        self.remember(attempt.project, &call.server, row.id);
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
        Ok(result)
    }

    pub async fn refresh(
        &self,
        project: Uuid,
        server: &str,
        budget: Duration,
    ) -> anyhow::Result<ToolChanges> {
        self.refresh_as(project, server, budget, false).await
    }

    /// `oauth_operator` admits servers that need the operator's stored authorization.
    pub(super) async fn refresh_as(
        &self,
        project: Uuid,
        server: &str,
        budget: Duration,
        oauth_operator: bool,
    ) -> anyhow::Result<ToolChanges> {
        let deadline = Instant::now()
            .checked_add(budget)
            .context("invalid inventory budget")?;
        let fence = self.capture();
        let (row, resolved) = timeout_at(
            deadline,
            self.prepare(project, server, None, &fence, oauth_operator),
        )
        .await??;
        let request = McpRequest {
            call_id: Uuid::new_v4().to_string(),
            op: McpOp::ListTools,
            server: resolved.spec,
            tool: None,
            arguments: None,
            uri: None,
            timeout_ms: remaining_ms(deadline),
        };
        self.remember(project, server, row.id);
        let mut result = self.request(&request, &row, &fence, deadline).await?;
        redact(&mut result, &resolved.redactions);
        let inventory = inventory(result)?;
        fence
            .clone()
            .scope(
                self.db
                    .transaction_finalizing_until(deadline, budget, None, true, async |tx| {
                        if !self
                            .connection_matches(tx, &row, Some(&request.server))
                            .await?
                        {
                            bail!("external MCP server changed during discovery");
                        }
                        fence.with_current_binding(&self.db, || ())?;
                        let changes = replace_tools(tx, &self.journal, row.id, &inventory).await?;
                        fence.with_current_binding(&self.db, || ())?;
                        Ok(changes)
                    }),
            )
            .await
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
            None => Err(REFUSED),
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
                self.note_configuration(row.id, failure.auth_command.is_some());
            })?;
        let spec = build_spec_with_bearer(&self.db, &self.secrets, &row, bearer).await;
        self.note_configuration(
            row.id,
            matches!(
                spec,
                Err(SpecError::NeedsConfiguration { .. } | SpecError::AuthorizationRequired { .. })
            ),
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

fn transport_failure(code: McpErrorCode) -> Failure {
    let connect_failed = matches!(code, McpErrorCode::ConnectFailed);
    let (code, message) = match code {
        McpErrorCode::Timeout => return TIMEOUT,
        McpErrorCode::Cancelled => return CANCELLED,
        McpErrorCode::TransportClosed => (
            "DISPATCH_UNKNOWN",
            "External MCP transport closed. The tool outcome is unknown",
        ),
        McpErrorCode::Unauthorized => (
            "AUTHORIZATION_REQUIRED",
            "External MCP server refused authentication",
        ),
        McpErrorCode::InvalidRequest => ("INVALID_ARGUMENTS", "Invalid external MCP request"),
        McpErrorCode::ServerError => ("SERVER_ERROR", "External MCP server returned an error"),
        McpErrorCode::ResultTooLarge => (
            "RESULT_TOO_LARGE",
            "External MCP tool result exceeded the reply limit",
        ),
        McpErrorCode::ConnectFailed | McpErrorCode::CircuitOpen => (
            "BACKEND_UNAVAILABLE",
            "External MCP server could not be reached",
        ),
    };
    Failure {
        connect_failed,
        ..Failure::new(code, message)
    }
}

fn oauth_command(row: &ServerRow) -> String {
    let name = crate::nodes::agents::repair::shell_quote(&row.name);
    let scope = if row.project_id.to_string() == GLOBAL_PROJECT_ID {
        " --global"
    } else {
        ""
    };
    format!("gobby mcp-proxy auth {name}{scope}")
}

fn oauth_target(row: &ServerRow) -> Result<OAuthTarget, Failure> {
    parse_transport(row).map_err(|_| REFUSED)?;
    OAuthTarget::from_config(row.project_id, row.id, row.url.as_deref().ok_or(REFUSED)?)
        .map_err(|_| REFUSED)
}

#[cfg(test)]
#[test]
fn discovery_fallback_only_accepts_a_confirmed_connection_failure() {
    let call = CanonicalCall {
        server: "fixture-server".into(),
        tool: "fixture-tool".into(),
        arguments: Default::default(),
    };
    let refused = transport_failure(McpErrorCode::ConnectFailed);
    assert!(refused.connect_failed);
    assert_eq!(refused.reply(&call)["error_code"], "BACKEND_UNAVAILABLE");

    for code in [
        McpErrorCode::Timeout,
        McpErrorCode::TransportClosed,
        McpErrorCode::Cancelled,
        McpErrorCode::CircuitOpen,
        McpErrorCode::Unauthorized,
    ] {
        let failure = transport_failure(code);
        assert!(!failure.connect_failed, "{failure:?}");
        assert_eq!(failure.reply(&call)["fallback_suggestions"], json!([]));
    }
    for failure in [FENCED, PREPARE_TIMEOUT] {
        assert!(!failure.connect_failed, "{failure:?}");
    }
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

fn inventory(result: Value) -> anyhow::Result<Vec<CachedTool>> {
    if result
        .get("nextCursor")
        .is_some_and(|cursor| !cursor.is_null())
    {
        bail!("external MCP inventory is incomplete");
    }
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .context("external MCP inventory is invalid")?;
    tools
        .iter()
        .map(|tool| {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .context("external MCP tool has no name")?;
            Ok(CachedTool {
                name: name.into(),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                input_schema: tool.get("inputSchema").cloned(),
            })
        })
        .collect()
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
}

pub(super) async fn dispatch(
    tools: Arc<NativeTools>,
    leg: GatewayCall,
    registry: &Arc<Registry>,
    scope: Option<&Scope>,
    call_id: Option<&str>,
    session: Option<(Arc<SessionTable>, Ticket)>,
) -> RestAnswer {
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
    let attempt = match external.begin(context, original, leg.timeout).await {
        Ok(attempt) => attempt,
        Err(failure) => return RestAnswer::plain(failure.reply(original)),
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
        .invoke(context, original, &call, attempt, cancel)
        .await
    {
        Ok(value) => value,
        Err(failure) => {
            let mut result = failure.reply(&call);
            if failure.connect_failed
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
    let mut value = legacy_tool_result(value);
    if let Some(scope) = scope {
        super::tool_discovery::enrich_remote_failure(
            leg.discovery.as_deref(),
            scope,
            &call,
            deadline,
            &mut value,
        )
        .await;
    }
    let result = completion::finish(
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
    .await;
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

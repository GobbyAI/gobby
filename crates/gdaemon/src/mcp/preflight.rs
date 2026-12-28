//! The preflight client: the policy pass a Native call takes before its dispatch, sent to
//! the worker's `mcp_tool_policy` handler over private HTTP in the live gateway.
//!
//! The dispatcher owns the pass's one deadline (`CallContext::policy_not_after`). The
//! client sends only before that instant and never computes a separate budget. Every reply
//! is decoded strictly. An allow carries the worker generation that handled it and the
//! authorized scope comes from the context's authority and the op's decided pair.

use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value as Json, json};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};

use super::authority::{AuthorizedScope, bound_session};
pub use super::dispatch::PolicyStamp;
use super::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};
use crate::front_door::internal_call::InternalCaller;
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_exchange::{ExchangeClient, ExchangeError, Request};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::periodic::driver::Backoff;

/// How long a policy pass may take before the call answers that policy evaluation is
/// unavailable.
pub const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);

/// The worker op the preflight client invokes.
pub const POLICY_OP: &str = "mcp_tool_policy";

/// How a call reached the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Served {
    /// A `call_tool` on `/mcp`.
    Mcp,
    /// `POST /api/mcp/tools/call`.
    RestCall,
    /// A per-tool REST route.
    RestPerTool,
    /// The WebSocket message `tool_call`. Its answer never names a tool's panic text.
    Socket,
    /// A call daemon-owned execution makes in process.
    InProcess,
}

/// The current worker exchange, as the backend supervisor publishes it: `Some` while a
/// generation is ready, `None` between generations.
pub struct WorkerHandle<C = WorkerLink> {
    current: watch::Receiver<Option<ExchangeClient<C>>>,
    policy_http: Option<InternalCaller>,
}

impl<C> WorkerHandle<C> {
    /// A handle reading the exchange `current` publishes.
    pub fn new(current: watch::Receiver<Option<ExchangeClient<C>>>) -> Self {
        Self {
            current,
            policy_http: None,
        }
    }

    /// Use the private HTTP route for policy while retaining the worker generation watch.
    pub fn with_policy_http(mut self, caller: InternalCaller) -> Self {
        self.policy_http = Some(caller);
        self
    }

    /// The generation of the exchange published now, if any.
    pub fn generation(&self) -> Option<u64> {
        self.current
            .borrow()
            .as_ref()
            .map(ExchangeClient::generation)
    }

    /// Whether the exchange published now serves `generation` and still admits requests.
    fn admits(&self, generation: u64) -> bool {
        self.current
            .borrow()
            .as_ref()
            .is_some_and(|client| client.is_open() && client.generation() == generation)
    }

    /// A receiver of the published exchange that sees every later publish.
    fn published(&self) -> watch::Receiver<Option<ExchangeClient<C>>> {
        self.current.clone()
    }
}

/// One before-phase request to the op.
#[derive(Debug, Clone, PartialEq)]
pub struct BeforeRequest {
    /// The call as the caller made it.
    pub call: CanonicalCall,
    /// The decided session.
    pub session_id: Option<String>,
    /// The decided project.
    pub project_id: Option<String>,
    /// The call's authority in its wire form, when it has one.
    pub authority: Option<Json>,
    /// Whether the call carries the CLI-internal marker.
    pub cli_internal: bool,
    /// Whether the op resolves the decided target and issues a ticket for it.
    pub resolve: bool,
}

/// A call's identity on the op wire: its server, tool and arguments.
fn identity(call: &CanonicalCall) -> Json {
    json!({
        "server_name": call.server,
        "tool_name": call.tool,
        "arguments": call.arguments,
    })
}

/// Sets `key` to `value` on `object` when there is a value; an absent value sends no key.
fn put(object: &mut Json, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        object[key] = json!(value);
    }
}

impl BeforeRequest {
    /// The op's request object.
    pub fn to_wire(&self) -> Json {
        self.before_wire(identity(&self.call))
    }

    fn to_policy_wire(&self) -> Json {
        self.before_wire(json!({}))
    }

    fn before_wire(&self, mut wire: Json) -> Json {
        wire["phase"] = json!("before");
        wire["caller"] = identity(&self.call);
        put(&mut wire, "session_id", self.session_id.as_deref());
        put(&mut wire, "project_id", self.project_id.as_deref());
        if let Some(authority) = &self.authority {
            wire["authority"] = authority.clone();
        }
        wire["cli_internal"] = json!(self.cli_internal);
        wire["resolve"] = json!(self.resolve);
        wire
    }
}

/// What an allowing op decided.
#[derive(Debug, Clone, PartialEq)]
pub struct Allowed {
    pub server_name: String,
    pub tool_name: String,
    pub arguments: Map<String, Json>,
    pub effective_session_id: Option<String>,
    pub project_id: Option<String>,
    pub dispatch_project_id: Option<String>,
    pub ticket: Option<String>,
    pub unresolved: Option<Json>,
}

/// The op's before-phase answer.
#[derive(Debug, Clone, PartialEq)]
pub enum BeforeReply {
    /// Dispatch the decided call.
    Allow(Box<Allowed>),
    /// A policy denial, with Python's payload.
    Deny(Json),
    /// An invalid call, with Python's payload.
    Invalid(Json),
    /// The op refused to evaluate, for this reason.
    Refused(String),
}

/// A field that may be absent or null, else must be a string. `None` means a wrong type.
fn optional_text(reply: &Json, key: &str) -> Option<Option<String>> {
    match reply.get(key) {
        None | Some(Json::Null) => Some(None),
        Some(Json::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    }
}

impl BeforeReply {
    /// The reply `reply` decodes to, or `None` when it fails the strict decode: an unknown
    /// decision, a missing field or a wrong type.
    pub fn decode(reply: &Json) -> Option<BeforeReply> {
        let payload = || reply.get("payload").filter(|payload| payload.is_object());
        match reply.get("decision")?.as_str()? {
            "allow" => {
                // The dispatch project must be stated, even as null.
                reply.get("dispatch_project_id")?;
                let ticket = optional_text(reply, "ticket")?;
                if ticket.as_deref() == Some("") {
                    return None;
                }
                let unresolved = match reply.get("unresolved") {
                    None | Some(Json::Null) => None,
                    Some(object @ Json::Object(_)) => Some(object.clone()),
                    Some(_) => return None,
                };
                Some(BeforeReply::Allow(Box::new(Allowed {
                    server_name: reply.get("server_name")?.as_str()?.to_owned(),
                    tool_name: reply.get("tool_name")?.as_str()?.to_owned(),
                    arguments: reply.get("arguments")?.as_object()?.clone(),
                    effective_session_id: optional_text(reply, "effective_session_id")?,
                    project_id: optional_text(reply, "project_id")?,
                    dispatch_project_id: optional_text(reply, "dispatch_project_id")?,
                    ticket,
                    unresolved,
                })))
            }
            "deny" => payload().cloned().map(BeforeReply::Deny),
            "invalid" => payload().cloned().map(BeforeReply::Invalid),
            "refused" => Some(BeforeReply::Refused(
                reply.get("reason")?.as_str()?.to_owned(),
            )),
            _ => None,
        }
    }
}

/// One after-phase request to the op.
#[derive(Debug, Clone, PartialEq)]
pub struct AfterRequest {
    /// The call as the caller made it.
    pub caller: CanonicalCall,
    /// The call as it was dispatched.
    pub dispatched: CanonicalCall,
    /// The scope the call was authorized and dispatched in.
    pub scope: AuthorizedScope,
    /// Whether the call carries the CLI-internal marker.
    pub cli_internal: bool,
    /// The dispatched result's type.
    pub result_type: String,
    /// The dispatched result.
    pub result: Json,
}

impl AfterRequest {
    /// The op's request object.
    pub fn to_wire(&self) -> Json {
        let mut wire = json!({
            "phase": "after",
            "caller": identity(&self.caller),
            "final": identity(&self.dispatched),
            "authority": self.scope.authority().to_wire(),
            "cli_internal": self.cli_internal,
            "result_type": self.result_type,
            "result": self.result,
        });
        put(&mut wire, "effective_session_id", self.scope.session_id());
        put(&mut wire, "project_id", self.scope.project_id());
        put(
            &mut wire,
            "dispatch_project_id",
            self.scope.dispatch_project_id(),
        );
        wire
    }
}

/// The op's after-phase answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AfterReply {
    pub after_ran: bool,
    pub after_error: Option<String>,
    pub tracked: bool,
    pub refused: Option<String>,
    /// Whether the after phase recorded the call's step completion; an older worker's reply,
    /// which omits it, reads as false.
    pub direct_completion: bool,
}

impl AfterReply {
    /// The reply `reply` decodes to, or `None` when it fails the strict decode.
    pub fn decode(reply: &Json) -> Option<AfterReply> {
        Some(AfterReply {
            after_ran: reply.get("after_ran")?.as_bool()?,
            after_error: optional_text(reply, "after_error")?,
            tracked: reply.get("tracked")?.as_bool()?,
            refused: optional_text(reply, "refused")?,
            direct_completion: match reply.get("direct_completion") {
                None | Some(Json::Null) => false,
                Some(flag) => flag.as_bool()?,
            },
        })
    }
}

/// Why a preflight exchange gave no usable answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightError {
    /// No exchange took the request, or it gave no reply in time.
    Unavailable,
    /// The reply failed the strict decode.
    Refused,
    /// The request exceeds the frame bound, so it was not sent.
    TooLarge,
}

impl From<PreflightError> for PolicyError {
    fn from(error: PreflightError) -> Self {
        match error {
            PreflightError::Refused => PolicyError::Refused,
            PreflightError::Unavailable | PreflightError::TooLarge => PolicyError::Unavailable,
        }
    }
}

/// The private HTTP leg shares the worker protocol's request and operation reply bounds.
const POLICY_REQUEST_MAX: usize = 16 * 1024 * 1024;
const POLICY_REPLY_MAX: usize = 15 * 1024 * 1024;

async fn invoke_http<C>(
    worker: &WorkerHandle<C>,
    caller: &InternalCaller,
    request: Json,
    not_after: Instant,
) -> Result<(Json, u64), PreflightError> {
    let generation = worker.generation().ok_or(PreflightError::Unavailable)?;
    let remaining = not_after.saturating_duration_since(Instant::now());
    let deadline_ms = std::time::SystemTime::now()
        .checked_add(remaining)
        .and_then(|deadline| deadline.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|deadline| u64::try_from(deadline.as_millis()).ok())
        .ok_or(PreflightError::Unavailable)?;
    let bytes = serde_json::to_vec(&json!({
        "generation": generation, "deadline_ms": deadline_ms, "request": request,
    }))
    .map_err(|_| PreflightError::Refused)?;
    if bytes.len() > POLICY_REQUEST_MAX {
        return Err(PreflightError::TooLarge);
    }
    let request_bytes = bytes.len();
    let started = Instant::now();
    if started >= not_after || !worker.admits(generation) {
        return Err(PreflightError::Unavailable);
    }
    let (reply, reply_bytes) = timeout_at(not_after, async {
        let response = caller
            .forward_policy(bytes)
            .await
            .map_err(|_| PreflightError::Unavailable)?;
        if !response.status().is_success() {
            return Err(PreflightError::Unavailable);
        }
        let bytes = axum::body::to_bytes(response.into_body(), POLICY_REPLY_MAX)
            .await
            .map_err(|_| PreflightError::Unavailable)?;
        let reply = serde_json::from_slice(&bytes).map_err(|_| PreflightError::Refused)?;
        Ok::<_, PreflightError>((reply, bytes.len()))
    })
    .await
    .map_err(|_| PreflightError::Unavailable)??;
    if !worker.admits(generation) || Instant::now() >= not_after {
        return Err(PreflightError::Unavailable);
    }
    tracing::debug!(generation, request_bytes, reply_bytes, elapsed = ?started.elapsed(), "worker policy pass");
    Ok((reply, generation))
}

/// Invokes the op with `request` on the exchange published now, to be written only before
/// `not_after`. Answers the reply and the generation of the exchange that carried it.
///
/// A full queue is retried at the busy backoff until `not_after`, as the periodic driver
/// retries one. The wait is fenced: once another generation is published, or none, or the
/// exchange closes its admission, the request is queued nowhere and the call is unavailable.
///
/// Each attempt reads the published generation and queues under one borrow of the watch.
/// A publish takes the watch's write lock, so it lands wholly before an attempt (which then
/// sees it and queues nothing) or wholly after one (whose request was queued while its
/// generation was still the published one). The borrow is released before every await.
async fn invoke<C: WorkerChannel + Send + 'static>(
    worker: &WorkerHandle<C>,
    request: Json,
    not_after: Instant,
) -> Result<(Json, u64), PreflightError> {
    let mut published = worker.published();
    let generation = published
        .borrow_and_update()
        .as_ref()
        .map(ExchangeClient::generation)
        .ok_or(PreflightError::Unavailable)?;
    let params = json!({"request": request});
    let mut backoff = Backoff::new();
    let reply = loop {
        let queued = {
            let current = published.borrow_and_update();
            match current.as_ref() {
                Some(client) if client.generation() == generation => {
                    client.try_request(Request::Invoke {
                        op: POLICY_OP.to_owned(),
                        params: params.clone(),
                        not_after: Some(not_after),
                    })
                }
                _ => return Err(PreflightError::Unavailable),
            }
        };
        match queued {
            Ok(reply) => break reply,
            Err(ExchangeError::Busy) => {}
            Err(_) => return Err(PreflightError::Unavailable),
        }
        let retry_at = (Instant::now() + backoff.next_wait()).min(not_after);
        tokio::select! {
            () = tokio::time::sleep_until(retry_at) => {}
            changed = published.changed() => {
                if changed.is_err() {
                    return Err(PreflightError::Unavailable);
                }
            }
        }
        if Instant::now() >= not_after {
            return Err(PreflightError::Unavailable);
        }
    };
    match reply.await {
        Ok(delivered) => Ok((delivered.reply, generation)),
        Err(ExchangeError::Unsendable(reason)) => {
            tracing::warn!(reason = %reason, "preflight request not sent");
            Err(PreflightError::TooLarge)
        }
        Err(_) => Err(PreflightError::Unavailable),
    }
}

/// Sends `request`'s before phase on the current exchange, to be written only before
/// `not_after`, and answers the decoded reply with the generation that carried it. The
/// caller bounds the wait; this sets no timer of its own.
pub async fn before<C: WorkerChannel + Send + 'static>(
    worker: &WorkerHandle<C>,
    request: &BeforeRequest,
    not_after: Instant,
) -> Result<(BeforeReply, u64), PreflightError> {
    let (reply, generation) = match &worker.policy_http {
        Some(caller) => invoke_http(worker, caller, request.to_policy_wire(), not_after).await?,
        None => invoke(worker, request.to_wire(), not_after).await?,
    };
    let reply = BeforeReply::decode(&reply).ok_or(PreflightError::Refused)?;
    Ok((reply, generation))
}

/// Sends `request`'s after phase on the current exchange under [`PREFLIGHT_TIMEOUT`], one
/// instant bounding both the write and the wait. A request over the frame bound is skipped
/// with no frame, so neither the pass nor the tracker reads that result; the caller keeps
/// its result whatever this answers.
pub async fn after<C: WorkerChannel + Send + 'static>(
    worker: &WorkerHandle<C>,
    request: &AfterRequest,
) -> Result<AfterReply, PreflightError> {
    let not_after = Instant::now() + PREFLIGHT_TIMEOUT;
    let wire = request.to_wire();
    let (reply, _) = match &worker.policy_http {
        Some(caller) => invoke_http(worker, caller, wire, not_after).await?,
        None => timeout_at(not_after, invoke(worker, wire, not_after))
            .await
            .map_err(|_| PreflightError::Unavailable)??,
    };
    AfterReply::decode(&reply).ok_or(PreflightError::Refused)
}

/// The outcome the gateway acts on for the op's `reply` to `request`. A rewrite, or any
/// allow the op resolved, must carry a ticket or an unresolved payload.
pub fn outcome(request: &BeforeRequest, reply: &BeforeReply) -> Result<PolicyOutcome, PolicyError> {
    match reply {
        BeforeReply::Refused(_) => Err(PolicyError::Refused),
        BeforeReply::Deny(payload) | BeforeReply::Invalid(payload) => {
            Ok(PolicyOutcome::Deny(payload.clone()))
        }
        BeforeReply::Allow(allowed) => {
            let call = &request.call;
            let rewrites = allowed.server_name != call.server
                || allowed.tool_name != call.tool
                || allowed.arguments != call.arguments;
            if (request.resolve || rewrites)
                && allowed.ticket.is_none()
                && allowed.unresolved.is_none()
            {
                return Err(PolicyError::Refused);
            }
            if rewrites {
                Ok(PolicyOutcome::Rewrite {
                    server: allowed.server_name.clone(),
                    tool: allowed.tool_name.clone(),
                    arguments: allowed.arguments.clone(),
                })
            } else {
                Ok(PolicyOutcome::Allow)
            }
        }
    }
}

/// Whether a call served as `served` takes the policy pass: always on `/mcp`, never on the
/// socket or in process, and on REST when the wrapper marker is present or the credential is
/// bound to a session.
pub fn pass_runs(served: Served, wrapper_marker: bool, caller: &Caller) -> bool {
    match served {
        Served::Mcp => true,
        Served::Socket | Served::InProcess => false,
        Served::RestCall | Served::RestPerTool => wrapper_marker || bound_session(caller).is_some(),
    }
}

/// The preflight client as the gateway's policy seam.
pub struct Preflight<C = WorkerLink> {
    worker: WorkerHandle<C>,
    resolve: bool,
}

impl<C> Preflight<C> {
    /// The client sending its passes on the exchange `worker` publishes, for calls whose
    /// decided target is dispatched in the gateway.
    pub fn new(worker: WorkerHandle<C>) -> Self {
        Self {
            worker,
            resolve: false,
        }
    }

    /// The client for calls the compatibility endpoint dispatches: the op resolves every
    /// decided target and issues the ticket the endpoint redeems.
    pub fn resolving(worker: WorkerHandle<C>) -> Self {
        Self {
            worker,
            resolve: true,
        }
    }
}

impl<C: WorkerChannel + Send + 'static> PreDispatch for Preflight<C> {
    fn deadline(&self) -> Duration {
        PREFLIGHT_TIMEOUT
    }

    fn before<'a>(
        &'a self,
        ctx: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            // The dispatcher's deadline is the only one; without it nothing is sent.
            let not_after = *ctx.policy_not_after.get().ok_or(PolicyError::Unavailable)?;
            let request = BeforeRequest {
                call: call.clone(),
                // A REST caller with no session is asked about with no session.
                session_id: Some(ctx.session_id.clone()).filter(|session| !session.is_empty()),
                project_id: ctx.project_id.clone(),
                authority: ctx.effect_authority.as_ref().map(|a| a.to_wire()),
                cli_internal: ctx.cli_internal,
                resolve: self.resolve,
            };
            let (reply, generation) = before(&self.worker, &request, not_after).await?;
            let decided = outcome(&request, &reply)?;
            let (ticket, unresolved) = match &reply {
                BeforeReply::Allow(allowed) => {
                    // An allow authorizes only a call carrying an authority.
                    let authority = ctx.effect_authority.clone().ok_or(PolicyError::Refused)?;
                    let scope = AuthorizedScope::new(
                        authority,
                        allowed.effective_session_id.clone(),
                        allowed.project_id.clone(),
                        allowed.dispatch_project_id.clone(),
                    );
                    if ctx.authorized_scope.set(scope).is_err() {
                        return Err(PolicyError::Refused);
                    }
                    (allowed.ticket.clone(), allowed.unresolved.clone())
                }
                _ => (None, None),
            };
            let stamp = PolicyStamp {
                generation,
                ticket,
                unresolved,
            };
            if ctx.policy_stamp.set(stamp).is_err() {
                return Err(PolicyError::Refused);
            }
            Ok(decided)
        })
    }

    /// True only while the exchange that carried the decision is still the one published
    /// and still admits requests.
    fn admits_effect(&self, stamp: &PolicyStamp) -> bool {
        self.worker.admits(stamp.generation)
    }
}

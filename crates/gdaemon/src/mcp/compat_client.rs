//! The gateway's client for Python's loopback compatibility endpoint.
//!
//! Every request goes through the front door's internal caller, so the backend sees only
//! the credential the front door verified on the inbound request. A daemon-owned call goes
//! through the fixed-destination forward with its typed authority.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Response};
use gobby_core::admission::{InternalCall as _, InternalCallError, OutboundRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, timeout_at};

use super::authority::DaemonOwnedAuthority;
use super::call_tool::compatibility_reply_budget;
use crate::front_door::internal_call::InternalCaller;

/// The path prefix of Python's loopback compatibility endpoint.
pub const COMPAT_PREFIX: &str = "/api/internal/mcp-compat";
/// The compatibility endpoint's `tools/call` path.
pub const COMPAT_CALL_PATH: &str = "/api/internal/mcp-compat/tools/call";

/// The inbound caller's markers that reach the endpoint beside its credential, as they
/// reach Python's own routes. None is a credential.
const FORWARDED_MARKERS: [&str; 3] = [
    "x-gobby-cli-internal",
    "x-gobby-runtime-grant",
    "x-gobby-mcp-wrapper-protocol-version",
];

/// The largest request body the gateway sends the endpoint.
pub const REQUEST_MAX_BYTES: usize = 16 * 1024 * 1024;
/// How long a connect to the endpoint may take before the endpoint is unavailable.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The largest `tools/call` reply the gateway reads.
pub const CALL_REPLY_MAX_BYTES: usize = 512 * 1024 * 1024;
/// A reply above this size holds a large-reply permit while it is materialized.
pub const LARGE_REPLY_BYTES: usize = 16 * 1024 * 1024;
/// How many large replies the gateway holds at once.
pub const LARGE_REPLY_PERMITS: usize = 2;

/// Why a compatibility request gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompatError {
    /// The endpoint could not be reached in time, or the request exceeds its bound, and
    /// nothing was sent.
    Unavailable,
    /// A request with no effect got no answer in time.
    Timeout,
    /// The call may have run; its reply was lost.
    DispatchUnknown,
    /// The endpoint refused with this status and body.
    Status(u16, Json),
    /// The reply exceeds its bound.
    TooLarge,
    /// The reply did not decode.
    Decode,
    /// The caller's credential has no outbound form.
    NoOutboundForm,
}

impl CompatError {
    /// The variant's name for a log line, with no status or body.
    fn variant(&self) -> &'static str {
        match self {
            CompatError::Unavailable => "unavailable",
            CompatError::Timeout => "timeout",
            CompatError::DispatchUnknown => "dispatch_unknown",
            CompatError::Status(..) => "status",
            CompatError::TooLarge => "too_large",
            CompatError::Decode => "decode",
            CompatError::NoOutboundForm => "no_outbound_form",
        }
    }

    /// Whether the endpoint answered Python's admission gate's refusal: 503 with the code
    /// `shutdown_in_progress`. The gate refuses before any route runs, so nothing was
    /// dispatched. Any other status or code is not the gate's.
    pub fn is_shutdown_refusal(&self) -> bool {
        matches!(
            self,
            CompatError::Status(503, body)
                if body.get("code").and_then(Json::as_str) == Some("shutdown_in_progress")
        )
    }
}

/// A `tools/context` request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContextReq {
    /// `rest` or `mcp`.
    pub surface: String,
    /// The call's arguments.
    pub arguments: Json,
    /// The REST request body, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Json>,
    /// The session reference the call names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The project the call names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// The caller context the endpoint derived.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ContextReply {
    /// The effective session.
    pub session_id: Option<String>,
    /// The caller's project.
    pub project_id: Option<String>,
    /// The project a dispatch would run in.
    pub dispatch_project_id: Option<String>,
    /// A REST call body's server checks, as Python's call route makes them.
    #[serde(default)]
    pub server_resolution: Option<ServerResolution>,
}

/// The call route's checks of a REST call's server. Staging: these retire when MCP server
/// resolution is native.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ServerResolution {
    /// The name the route dispatches, or `None` when it answers its unknown-server body.
    pub route: Option<String>,
    /// The service's undispatched result when the dispatch project resolves no config.
    pub unresolved: Option<Json>,
}

/// A `tools/list` request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ListReq {
    /// The server to list, or every server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    /// The caller's session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The caller's project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Whether the brief form is asked for.
    pub brief: bool,
}

/// A `tools/schema` request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SchemaReq {
    /// The tool's server.
    pub server_name: String,
    /// The tool.
    pub tool_name: String,
    /// The caller's project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// The session and project a policy pass decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DecidedPair {
    /// The decided session.
    pub session_id: Option<String>,
    /// The decided project.
    pub project_id: Option<String>,
}

/// A `tools/call` request. It has no authority field: only the daemon-owned forward writes
/// one, from its typed argument.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CallReq {
    /// `rest` or `mcp`; a daemon-owned call is always `daemon`.
    pub surface: String,
    /// The tool's server.
    pub server_name: String,
    /// The tool.
    pub tool_name: String,
    /// The call's arguments.
    pub arguments: Json,
    /// The REST request body, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Json>,
    /// The session reference the call names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The project the call names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// The pair a policy pass decided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided: Option<DecidedPair>,
    /// The policy ticket of a prepared call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prepared: Option<PreparedTicket>,
    /// The tool timeout, in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
    /// Whether the call is CLI-internal.
    pub cli_internal: bool,
}

/// A prepared call's policy ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreparedTicket {
    /// The ticket id.
    pub ticket: String,
}

/// A `tools/call` reply. A large reply holds its permit until it is dropped.
#[derive(Debug)]
pub struct CallReply {
    /// The decoded reply.
    pub reply: Json,
    permit: Option<OwnedSemaphorePermit>,
}

impl CallReply {
    /// Whether the reply holds a large-reply permit.
    pub fn holds_large_permit(&self) -> bool {
        self.permit.is_some()
    }
}

/// The client for the compatibility endpoint.
pub struct CompatClient {
    caller: InternalCaller,
    slack: Duration,
    route_deadline: Duration,
    reply_budget_override: Option<Duration>,
    call_reply_max: usize,
    large_reply_bytes: usize,
    large: Arc<Semaphore>,
}

impl CompatClient {
    pub(crate) fn capability_home(&self) -> Option<&std::path::Path> {
        self.caller.capability_home()
    }

    /// A client over `caller` reading `tools/call` replies up to `call_reply_max` bytes,
    /// with `large_reply_permits` large replies at once. Each connect is bounded by
    /// [`CONNECT_TIMEOUT`].
    pub fn new(caller: InternalCaller, call_reply_max: usize, large_reply_permits: usize) -> Self {
        Self {
            caller: caller.with_connect_timeout(CONNECT_TIMEOUT),
            slack: Duration::from_secs(5),
            route_deadline: Duration::from_secs(30),
            reply_budget_override: None,
            call_reply_max,
            large_reply_bytes: LARGE_REPLY_BYTES,
            large: Arc::new(Semaphore::new(large_reply_permits)),
        }
    }

    /// The same client with a reply above `bytes` taking a large-reply permit.
    pub fn with_large_reply_bytes(mut self, bytes: usize) -> Self {
        self.large_reply_bytes = bytes;
        self
    }

    /// The same client with `slack` over the external tool timeout and a separate
    /// `route_deadline` for metadata requests, from send through the last body byte. A tool
    /// call's reply body is bounded by the call's own deadline.
    pub fn with_deadlines(mut self, slack: Duration, route_deadline: Duration) -> Self {
        self.slack = slack;
        self.route_deadline = route_deadline;
        self
    }

    /// Override how long a tool call can wait for response headers, for test fixtures.
    #[doc(hidden)]
    pub fn with_reply_budget(mut self, budget: Duration) -> Self {
        self.reply_budget_override = Some(budget);
        self
    }

    /// The caller context the endpoint derives for the inbound caller.
    pub async fn context(
        &self,
        inbound: &Parts,
        req: ContextReq,
    ) -> Result<ContextReply, CompatError> {
        let query = inbound.uri.query();
        let reply = self.route(inbound, query, "tools/context", &req).await?;
        serde_json::from_value(reply).map_err(|_| CompatError::Decode)
    }

    /// The endpoint's tool list for the inbound caller.
    pub async fn list(&self, inbound: &Parts, req: ListReq) -> Result<Json, CompatError> {
        self.route(inbound, None, "tools/list", &req).await
    }

    /// The endpoint's tool schema for the inbound caller.
    pub async fn schema(&self, inbound: &Parts, req: SchemaReq) -> Result<Json, CompatError> {
        self.route(inbound, None, "tools/schema", &req).await
    }

    /// One tool call for the inbound caller. It is sent at most once: once it may have been
    /// sent, a lost reply or an elapsed deadline is [`CompatError::DispatchUnknown`].
    pub async fn call(&self, inbound: &Parts, req: CallReq) -> Result<CallReply, CompatError> {
        let deadline = self.reply_deadline(&req);
        let outbound = outbound(inbound, inbound.uri.query(), COMPAT_CALL_PATH, &req)?;
        self.call_exchange(&req, deadline, self.caller.forward(inbound, outbound))
            .await
    }

    /// One daemon-owned tool call under `authority`, through the fixed-destination
    /// forward. Its surface is always `daemon`, and it carries no policy pair or ticket.
    pub async fn call_daemon_owned(
        &self,
        authority: &DaemonOwnedAuthority,
        req: CallReq,
    ) -> Result<CallReply, CompatError> {
        let deadline = self.reply_deadline(&req);
        let req = CallReq {
            surface: "daemon".to_owned(),
            decided: None,
            prepared: None,
            ..req
        };
        let body = serde_json::to_value(&req).map_err(|_| CompatError::Decode)?;
        // The forward adds `,"authority":` and the authority's wire object to the body.
        let call = serde_json::to_vec(&body).map_err(|_| CompatError::Decode)?;
        let wire = serde_json::to_vec(&authority.to_wire()).map_err(|_| CompatError::Decode)?;
        within_request_bound(call.len() + ",\"authority\":".len() + wire.len())?;
        drop(call);
        self.call_exchange(
            &req,
            deadline,
            self.caller.forward_daemon_owned(authority, body),
        )
        .await
    }

    /// One tool call's exchange. A failed exchange logs one warning that names the server,
    /// the tool, the error's variant, a refusal's status and the elapsed time, and nothing
    /// from the arguments or the reply.
    async fn call_exchange<F>(
        &self,
        req: &CallReq,
        deadline: Instant,
        send: F,
    ) -> Result<CallReply, CompatError>
    where
        F: Future<Output = Result<Response<Body>, InternalCallError>>,
    {
        let start = Instant::now();
        let outcome = self.exchange(Effect::Call, deadline, send).await;
        if let Err(error) = &outcome {
            let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            let (server_name, tool_name) = (&req.server_name, &req.tool_name);
            match error {
                CompatError::Status(status, _) => tracing::warn!(
                    target: "gobby.mcp",
                    server_name = ?server_name,
                    tool_name = ?tool_name,
                    error = error.variant(),
                    status = *status,
                    elapsed_ms,
                    "MCP compat call failed"
                ),
                _ => tracing::warn!(
                    target: "gobby.mcp",
                    server_name = ?server_name,
                    tool_name = ?tool_name,
                    error = error.variant(),
                    elapsed_ms,
                    "MCP compat call failed"
                ),
            }
        }
        outcome
    }

    /// One request with no effect to `route` carrying `query`, answered with its decoded reply.
    async fn route<T: Serialize>(
        &self,
        inbound: &Parts,
        query: Option<&str>,
        route: &str,
        req: &T,
    ) -> Result<Json, CompatError> {
        let deadline = Instant::now() + self.route_deadline;
        let outbound = outbound(inbound, query, &format!("{COMPAT_PREFIX}/{route}"), req)?;
        let reply = self
            .exchange(
                Effect::None,
                deadline,
                self.caller.forward(inbound, outbound),
            )
            .await?;
        Ok(reply.reply)
    }

    /// The budget for an independent Compare observation.
    pub(super) fn call_deadline(&self, timeout: Option<f64>) -> Instant {
        Instant::now() + self.observation_budget(timeout)
    }

    fn observation_budget(&self, timeout: Option<f64>) -> Duration {
        timeout
            .and_then(|seconds| Duration::try_from_secs_f64(seconds.max(0.0)).ok())
            .unwrap_or(self.route_deadline)
            .saturating_add(self.slack)
    }

    fn reply_deadline(&self, request: &CallReq) -> Instant {
        // Python resolves the target and uses request.timeout only for external execution.
        // The transport also has to allow a built-in tool to finish and return its reply.
        let reply_budget = self
            .reply_budget_override
            .unwrap_or_else(|| compatibility_reply_budget(&request.tool_name, &request.arguments));
        Instant::now() + reply_budget.max(self.observation_budget(request.timeout))
    }

    /// Sends one request through `send` and reads its reply by `deadline`.
    ///
    /// The reply's length is bounded from its head before any body byte is read: a reply
    /// with no `Content-Length`, or one above the route's bound, is too large. A call reply
    /// above the large-reply size waits for a permit and holds it while it lives.
    async fn exchange<F>(
        &self,
        effect: Effect,
        deadline: Instant,
        send: F,
    ) -> Result<CallReply, CompatError>
    where
        F: Future<Output = Result<Response<Body>, InternalCallError>>,
    {
        let elapsed = |_| effect.elapsed();
        let response = timeout_at(deadline, send)
            .await
            .map_err(elapsed)?
            .map_err(|error| effect.unsent_or_lost(error))?;
        let body_deadline = deadline;
        let bound = match effect {
            Effect::Call => self.call_reply_max,
            Effect::None => LARGE_REPLY_BYTES,
        };
        let length = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|length| *length <= bound)
            .ok_or(CompatError::TooLarge)?;
        let permit = if matches!(effect, Effect::Call) && length > self.large_reply_bytes {
            let permit = timeout_at(body_deadline, Arc::clone(&self.large).acquire_owned())
                .await
                .map_err(elapsed)?
                .map_err(|_| effect.elapsed())?;
            Some(permit)
        } else {
            None
        };
        let status = response.status();
        let bytes = timeout_at(
            body_deadline,
            axum::body::to_bytes(response.into_body(), length),
        )
        .await
        .map_err(elapsed)?
        .map_err(|_| CompatError::Decode)?;
        if bytes.len() != length {
            return Err(CompatError::Decode);
        }
        if !status.is_success() {
            let body = serde_json::from_slice(&bytes).unwrap_or(Json::Null);
            return Err(CompatError::Status(status.as_u16(), body));
        }
        let reply = serde_json::from_slice(&bytes).map_err(|_| CompatError::Decode)?;
        Ok(CallReply { reply, permit })
    }
}

/// Whether a request may have had an effect once it was sent.
#[derive(Clone, Copy)]
enum Effect {
    /// Context, list and schema: safe to report as a timeout.
    None,
    /// A tool call: once sent, it may have run.
    Call,
}

impl Effect {
    /// The error for a deadline that elapsed.
    fn elapsed(self) -> CompatError {
        match self {
            Effect::None => CompatError::Timeout,
            Effect::Call => CompatError::DispatchUnknown,
        }
    }

    /// The error for a forward that gave no response.
    fn unsent_or_lost(self, error: InternalCallError) -> CompatError {
        match error {
            InternalCallError::Unbound
            | InternalCallError::ConfinedUnsupported
            | InternalCallError::DaemonOwnedUnsupported => CompatError::NoOutboundForm,
            InternalCallError::Unavailable => CompatError::Unavailable,
            InternalCallError::BadGateway(_) => match self {
                Effect::None => CompatError::Unavailable,
                Effect::Call => CompatError::DispatchUnknown,
            },
        }
    }
}

/// Refuses a request body of `bytes` above [`REQUEST_MAX_BYTES`] before anything is sent.
fn within_request_bound(bytes: usize) -> Result<(), CompatError> {
    if bytes > REQUEST_MAX_BYTES {
        return Err(CompatError::Unavailable);
    }
    Ok(())
}

/// The outbound `POST` of `req` to `path`, carrying the inbound caller's forwardable
/// markers and `query`: the inbound query on the context request and both call forms, which
/// Python's REST scope reads. The internal caller adds the verified credential and the proof.
fn outbound<T: Serialize>(
    inbound: &Parts,
    query: Option<&str>,
    path: &str,
    req: &T,
) -> Result<OutboundRequest, CompatError> {
    let body = serde_json::to_vec(req).map_err(|_| CompatError::Decode)?;
    within_request_bound(body.len())?;
    let mut headers = HeaderMap::new();
    for name in FORWARDED_MARKERS {
        for value in inbound.headers.get_all(name) {
            headers.append(name, value.clone());
        }
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Ok(OutboundRequest {
        method: Method::POST,
        path: path.to_owned(),
        query: query.map(str::to_owned),
        headers,
        body: Body::from(body),
    })
}

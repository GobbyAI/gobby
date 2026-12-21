//! The REST tool routes on the native mount: claim rows on the gateway surface, answered
//! through the call entry.
//!
//! The rows claim `GET /api/mcp/tools`, `POST /api/mcp/tools/call`,
//! `POST /api/mcp/tools/schema`, `GET /api/mcp/{server}/tools` and
//! `POST /api/mcp/{server}/tools/{tool}`. Any request the native runtime cannot serve
//! relays whole. A list route answers Python's own list, fetched by relaying the request
//! whole, with the Native entries it concerns overlaid (R17). A call is served in this order:
//!
//! 0. A caller class with no outbound form relays whole, as does a body only Python reads
//!    as Python does: one that is not a JSON object, or that names a server by id.
//! 1. The route's own checks: the inbound bound, Python's refusals, a stale wrapper's
//!    wait-tool result, and the outbound bound.
//! 2. Whether the policy pass runs: for a wrapper or a session-bound credential. Then a
//!    call whose id the caller's cancel namespace (its verified bound session) already
//!    tombstoned answers `CANCELLED`, before any context request; the same check runs again
//!    once the context is resolved, before the call entry.
//! 3. The caller context from the endpoint, on every Native or Compare call and on a Proxy
//!    call whose pass runs. Python's refusal of it answers verbatim, and a pass with no
//!    caller session relays whole. A Native or Compare call with no pass takes the context's
//!    pair as its scope; a Proxy call with no pass takes the pair the endpoint dispatched in.
//! 4. The call entry: the pass, the cancel step, the dispatch and completion.
//! 5. Python's REST shape of the result, and the call counters.

use std::sync::Arc;

use axum::body::Body;
use axum::http::header::CONTENT_LENGTH;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, response};
use bytes::Bytes;
use gobby_core::admission::{self, Admission, Refusal};
use gobby_core::config::exact_key_default;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use serde_json::{Map, Value, json};

use super::authority::{AuthorizedScope, EffectAuthority};
use super::cancel::{CALL_ID_HEADER, CallEntry, Refused, Registry, RestEntryCall, Scope, Upstream};
use super::compare;
use super::compat_client::{
    CallReq, CompatClient, CompatError, ContextReply, ContextReq, REQUEST_MAX_BYTES,
};
use super::confined_lists;
use super::dispatch::{CallContext, CanonicalCall};
use super::intercept::NativeTools;
use super::preflight::{self, Served};
use super::proxy_backend::{RestForm, error_answer};
use super::py_text::writes_an_integer_held_as_float;
use super::rest_shapes::{self, Counter};
use super::rest_timing::{self, RelayTiming};
use super::routing::{Backend, BackendTable};
use super::runtime::NativeRuntime;
use super::surface::{Read, read_capped_to, resend};
use crate::front_door::request_path::{self, DecodedPath};
use crate::front_door::{FrontDoorState, proxy};

/// `GET /api/mcp/tools`.
pub const TOOLS_PATH: &str = "/api/mcp/tools";
/// `POST /api/mcp/tools/call`.
pub const CALL_PATH: &str = "/api/mcp/tools/call";
/// `POST /api/mcp/tools/schema`.
pub const SCHEMA_PATH: &str = "/api/mcp/tools/schema";
/// `GET /api/mcp/{server_name}/tools`.
pub const SERVER_TOOLS_TEMPLATE: &str = "/api/mcp/{}/tools";
/// `POST /api/mcp/{server_name}/tools/{tool_name}`.
pub const PER_TOOL_TEMPLATE: &str = "/api/mcp/{}/tools/{}";

/// The header a wrapper marks its calls with, carrying its protocol version.
const WRAPPER_HEADER: &str = "x-gobby-mcp-wrapper-protocol-version";
/// The header a CLI marks its internal calls with.
const CLI_INTERNAL_HEADER: &str = "x-gobby-cli-internal";

/// The config key Python's REST call routes read a call's tool timeout from.
const TOOL_TIMEOUT_KEY: &str = "mcp_client_proxy.tool_timeout";
/// Python's tool timeout when none is configured (`MCP_CALL_TIMEOUT`), in seconds.
const FALLBACK_TOOL_TIMEOUT: f64 = 30.0;

/// The tool timeout Python's REST call routes give a call (`_mcp_call_timeout`): the stored
/// value, else the contract default, when it is a positive number, and 30 s otherwise.
async fn tool_timeout(pool: &Pool) -> f64 {
    let stored = match pool.get().await {
        Ok(client) => client
            .query_opt(
                "SELECT value FROM config_store WHERE key = $1",
                &[&TOOL_TIMEOUT_KEY],
            )
            .await
            .ok()
            .flatten()
            .and_then(|row| row.try_get::<_, String>(0).ok()),
        Err(_) => None,
    };
    stored
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .or_else(|| exact_key_default(TOOL_TIMEOUT_KEY).cloned())
        .and_then(|value| value.as_f64())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .unwrap_or(FALLBACK_TOOL_TIMEOUT)
}

/// A REST row: after the refusal gate and authentication, from any peer.
const fn row(method: Option<Method>, path: PathMatch, kind: Kind) -> RouteClaim {
    RouteClaim {
        method,
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind,
    }
}

/// The five REST rows, each path's upgrade-only row first.
pub static REST_CLAIMS: &[RouteClaim] = &[
    row(None, PathMatch::Exact(TOOLS_PATH), Kind::UpgradeOnly),
    row(Some(Method::GET), PathMatch::Exact(TOOLS_PATH), Kind::Any),
    row(None, PathMatch::Exact(CALL_PATH), Kind::UpgradeOnly),
    row(Some(Method::POST), PathMatch::Exact(CALL_PATH), Kind::Any),
    row(None, PathMatch::Exact(SCHEMA_PATH), Kind::UpgradeOnly),
    row(Some(Method::POST), PathMatch::Exact(SCHEMA_PATH), Kind::Any),
    row(
        None,
        PathMatch::Template(SERVER_TOOLS_TEMPLATE),
        Kind::UpgradeOnly,
    ),
    row(
        Some(Method::GET),
        PathMatch::Template(SERVER_TOOLS_TEMPLATE),
        Kind::Any,
    ),
    row(
        None,
        PathMatch::Template(PER_TOOL_TEMPLATE),
        Kind::UpgradeOnly,
    ),
    row(
        Some(Method::POST),
        PathMatch::Template(PER_TOOL_TEMPLATE),
        Kind::Any,
    ),
];

/// Whether a request that is not an upgrade is one a REST row claims.
pub(super) fn claims(request: &Request<Body>) -> bool {
    let path = request_path::of(request);
    REST_CLAIMS
        .iter()
        .any(|claim| claim.kind == Kind::Any && claim.matches(request.method(), &path, false))
}

/// What the native runtime serves a REST call with.
struct Ready<'a> {
    tools: &'a Arc<NativeTools>,
    cancel: &'a Arc<Registry>,
    pool: &'a Arc<Pool>,
    client: &'a CompatClient,
}

impl<'a> Ready<'a> {
    /// The runtime's tools, cancel registry, serve pool and endpoint client, when it has
    /// them all.
    fn of(runtime: &'a NativeRuntime) -> Option<Self> {
        let tools = runtime.tools()?;
        Some(Self {
            tools,
            cancel: runtime.cancel()?,
            pool: runtime.metrics_pool.as_ref()?,
            client: tools.proxy()?.client(),
        })
    }
}

/// What a route made of one request.
enum Outcome {
    Answer(Response<Body>),
    /// Context resolution failed before any tool call could be counted.
    ContextUnavailable(Response<Body>),
    Relay,
    /// Relay whole, and compare Python's answer with this one under the schema ledger.
    Compare(Value),
}

/// Answers one request a REST row claimed: the rows claim a list route only by `GET` and
/// every other route only by `POST`. Apart from a confined caller's, every request relays
/// whole when the native runtime cannot serve it.
pub(super) async fn serve(state: &FrontDoorState, request: Request<Body>) -> Response<Body> {
    let start = tokio::time::Instant::now();
    // A confined caller reaches only the lists (the surface's browser scope), and no
    // Python serves it, so its list is answered natively and never relayed. Every other
    // row is a write it holds no authority for: it gets Python's class B refusal before
    // the body is read or anything is dispatched or relayed.
    if confined_lists::is_confined(&request) {
        if request.method() == Method::GET {
            return confined_lists::serve(state, request).await;
        }
        return Refusal::new(StatusCode::FORBIDDEN, Some("browser_authority_refused"))
            .into_response();
    }
    let runtime = state.context.extension::<NativeRuntime>();
    let Some(ready) = runtime.as_deref().and_then(Ready::of) else {
        return proxy::forward(state, request).await;
    };
    let path = request_path::of(&request).into_owned();
    if request.method() == Method::GET {
        return list(state, &ready, request, &path).await;
    }
    let (parts, body) = request.into_parts();
    let (bytes, trailers) = match read_capped_to(body, REQUEST_MAX_BYTES).await {
        Read::Whole { bytes, trailers } => (bytes, trailers),
        Read::TooLarge => return rest_shapes::body_too_large(),
        Read::Broken(body) => {
            return proxy::forward(state, Request::from_parts(parts, body)).await;
        }
    };
    let timing = (path != SCHEMA_PATH).then(|| RelayTiming::new(start, &path, &bytes));
    let outcome = if path == SCHEMA_PATH {
        schema(state, &ready, &parts, &bytes).await
    } else {
        call(state, &ready, &parts, &bytes, &path, start).await
    };
    let resent = Request::from_parts(parts, resend(bytes, trailers));
    match outcome {
        Outcome::Answer(response) | Outcome::ContextUnavailable(response) => {
            rest_timing::finish(timing, response, false)
        }
        Outcome::Relay => rest_timing::finish(timing, proxy::forward(state, resent).await, true),
        Outcome::Compare(native) => {
            let response = proxy::forward(state, resent).await;
            let Some(compare) = &ready.tools.compare else {
                return response;
            };
            let (response, answer) = match read_answer(state, response).await {
                Ok((head, bytes, trailers, answer)) => {
                    let response = Response::from_parts(head, resend(bytes, trailers));
                    (response, Some(answer))
                }
                Err(response) => (*response, None),
            };
            compare.detach(move |compare| {
                compare.record(&compare::REST_SCHEMA, Some(&native), answer.as_ref());
            });
            response
        }
    }
}

/// Serves a list route (R17): Python's own answer, fetched by relaying the request whole so
/// Python reads its scope and session selectors as it always does, with the Native entries
/// it concerns overlaid. Under enforcement, a server listed by its Native entries alone is
/// recorded for the caller's session, asked for only then, as Python records a server it lists
/// (`execution.py:278-282`). Each Compare entry the listing concerns is compared by name with
/// Python's list, which answers as it stands, off the reply path; every entry of a server
/// Python does not know is missing from it. Python's answer stands for:
/// - a listing with no Native entry, or one asking for metrics;
/// - a caller with no outbound form;
/// - any answer that is not the list or not-found shape.
async fn list(
    state: &FrontDoorState,
    ready: &Ready<'_>,
    request: Request<Body>,
    path: &str,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let per_server = path != TOOLS_PATH;
    let (native, compared) = match listed_server(&parts, path) {
        Some(server) => (
            rest_shapes::native_entries(ready.tools, server.clone()),
            ready
                .tools
                .compare
                .as_ref()
                .map(|compare| {
                    (
                        compare,
                        rest_shapes::compare_servers(ready.tools, server.as_deref()),
                    )
                })
                .filter(|(_, servers)| !servers.is_empty()),
        ),
        None => (Vec::new(), None),
    };
    let (Ok(wrapper), Admission::Admitted(caller)) =
        (wrapper_version(&parts), admission::of(&parts))
    else {
        return proxy::forward(state, Request::from_parts(parts, body)).await;
    };
    if (native.is_empty() && compared.is_none())
        || EffectAuthority::from_verified(&parts, ready.pool)
            .await
            .is_err()
    {
        return proxy::forward(state, Request::from_parts(parts, body)).await;
    }
    // Only a server listed by its Native entries alone needs the caller's session.
    let enforced = (per_server
        && preflight::pass_runs(Served::RestCall, wrapper.is_some(), caller))
    .then(|| parts.clone());
    let response = proxy::forward(state, Request::from_parts(parts, body)).await;
    let (head, bytes, trailers, answer) = match read_answer(state, response).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let status = head.status.as_u16();
    let answer = Arc::new(answer);
    if let Some((compare, servers)) = compared {
        let listed = status == 200 && answer.get("success") == Some(&Value::Bool(true));
        // A server Python no longer knows lists none of its Compare entries.
        let unknown = per_server
            && servers
                .iter()
                .all(|server| rest_shapes::unknown_server(status, &answer, server));
        if listed || unknown {
            let (tools, answer) = (Arc::clone(ready.tools), Arc::clone(&answer));
            compare.detach(move |compare| {
                for server in &servers {
                    let (listed, ledger) = if per_server {
                        (answer.get("tools"), &compare::REST_LIST_SERVER)
                    } else {
                        (
                            answer.get("tools").and_then(|tools| tools.get(server)),
                            &compare::REST_LIST,
                        )
                    };
                    let listed = listed.and_then(Value::as_array).map(Vec::as_slice);
                    compare.listed(&tools, server, listed, ledger);
                }
            });
        }
    }
    if native.is_empty() {
        return Response::from_parts(head, resend(bytes, trailers));
    }
    let overlaid = match &native[..] {
        [(server, entries)] if per_server => {
            rest_shapes::overlay_server(status, &answer, server, entries)
                .map(|(listed, alone)| (listed, alone.then_some(server)))
        }
        _ => rest_shapes::overlay_all(status, &answer, &native).map(|listed| (listed, None)),
    };
    let Some((listed, observed)) = overlaid else {
        return Response::from_parts(head, resend(bytes, trailers));
    };
    if let (Some(server), Some(parts)) = (observed, enforced) {
        let empty = json!({});
        let session =
            match resolve_context(state, ready.client, &parts, empty.clone(), &empty).await {
                Ok(reply) => reply.session_id,
                Err(NoContext::Refused(answer) | NoContext::Unavailable(answer)) => return *answer,
            };
        if let (Some(session), Some(leases)) = (session, ready.tools.leases()) {
            leases.observe_server(&session, server).await;
        }
    }
    rest_shapes::ok(&listed)
}

/// The query texts FastAPI reads as a false flag, in any ASCII case.
const FALSE_FLAGS: [&str; 6] = ["0", "off", "f", "false", "n", "no"];

/// The server a list route concerns, `Some(None)` for every one. None for a listing that
/// asks for metrics, which only Python composes, or whose metrics flag Python refuses.
fn listed_server(parts: &Parts, path: &str) -> Option<Option<String>> {
    if path == TOOLS_PATH {
        // The last value stands, as Starlette reads a repeated parameter.
        let metrics = query_pairs(parts)
            .into_iter()
            .rfind(|(name, _)| name == "include_metrics");
        if metrics.is_some_and(|(_, flag)| {
            !FALSE_FLAGS
                .iter()
                .any(|text| flag.eq_ignore_ascii_case(text))
        }) {
            return None;
        }
        return Some(query_param(parts, "server_filter"));
    }
    // The server-list row's template claimed exactly these five segments.
    let segments: Vec<&str> = path.split('/').collect();
    let ["", "api", "mcp", server, "tools"] = segments[..] else {
        return None;
    };
    Some(Some(server.to_owned()))
}

/// Python's answer read whole, when it is JSON of a known length within the outbound bound
/// that serde_json keeps as written: its head, bytes, trailers and value. Any other answer
/// as it stands.
async fn read_answer(
    state: &FrontDoorState,
    response: Response<Body>,
) -> Result<(response::Parts, Bytes, Option<HeaderMap>, Value), Box<Response<Body>>> {
    let length = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    if !length.is_some_and(|length| length <= REQUEST_MAX_BYTES) {
        return Err(Box::new(response));
    }
    let (head, body) = response.into_parts();
    match read_capped_to(body, REQUEST_MAX_BYTES).await {
        Read::Whole { bytes, trailers } => match serde_json::from_slice(&bytes) {
            Ok(answer) if !writes_an_integer_held_as_float(&bytes) => {
                Ok((head, bytes, trailers, answer))
            }
            _ => Err(Box::new(Response::from_parts(
                head,
                resend(bytes, trailers),
            ))),
        },
        Read::Broken(body) => Err(Box::new(Response::from_parts(head, body))),
        // The framing holds the body to its declared length, within the bound.
        Read::TooLarge => Err(Box::new(state.backend_unavailable())),
    }
}

/// The body as a JSON object, or `None` when only Python reads it as Python does: text
/// that is not an object, or an integer serde_json holds as a float.
fn object(bytes: &Bytes) -> Option<Map<String, Value>> {
    if writes_an_integer_held_as_float(bytes) {
        return None;
    }
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(body)) => Some(body),
        _ => None,
    }
}

/// Python's truth value of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(entries) => !entries.is_empty(),
    }
}

/// The wrapper's protocol version: `Ok(None)` with no marker, and `Err` for a marker that
/// is not text, which only Python reads.
fn wrapper_version(parts: &Parts) -> Result<Option<&str>, ()> {
    match parts.headers.get(WRAPPER_HEADER) {
        None => Ok(None),
        Some(value) => value.to_str().map(Some).map_err(|_| ()),
    }
}

/// The request's query as Starlette parses it, through `parse_qsl(keep_blank_values=True)`:
/// pairs split on `&`, `+` read as a space and percent escapes decoded as `unquote` decodes
/// them, in names and values alike.
fn query_pairs(parts: &Parts) -> Vec<(String, String)> {
    let unquote = |text: &str| {
        DecodedPath::decode(&text.replace('+', " "))
            .as_str()
            .to_owned()
    };
    parts
        .uri
        .query()
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (unquote(key), unquote(value))
        })
        .collect()
}

/// Query parameter `name` as a route's optional text parameter reads it: the last value
/// standing, absent when empty.
fn query_param(parts: &Parts, name: &str) -> Option<String> {
    query_pairs(parts)
        .into_iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value)
        .next_back()
        .filter(|value| !value.is_empty())
}

/// One call a REST route serves.
struct RestCall {
    server: String,
    /// The server name the caller gave, before the route resolved it.
    caller_server: String,
    tool: String,
    arguments: Map<String, Value>,
    offload: bool,
    intent: Option<String>,
}

impl RestCall {
    /// The backend the call selects: its alias target's on the per-tool route, which
    /// resolves aliases, and exactly as named on the call route, which takes none.
    fn backend(&self, table: &BackendTable, per_tool: bool) -> Backend {
        if per_tool {
            table.resolved_backend(&self.server, &self.tool)
        } else {
            table.backend(&self.server, &self.tool)
        }
    }
}

/// The call `POST /api/mcp/tools/call` names, the error of Python's 400 for one it refuses,
/// or `None` for one only Python serves: a server named by id, a name that is not text, or
/// arguments that are not an object.
fn read_call(body: &Map<String, Value>) -> Result<Option<RestCall>, &'static str> {
    let offload = match body.get("offload") {
        None => true,
        Some(Value::Bool(offload)) => *offload,
        Some(_) => return Err("offload must be a boolean"),
    };
    let field = |name: &str| body.get(name).filter(|value| truthy(value));
    let (server, server_id, tool) = (field("server_name"), field("server_id"), field("tool_name"));
    if (server.is_none() && server_id.is_none()) || tool.is_none() {
        return Err("Required fields: server_name or server_id, and tool_name");
    }
    let (Some(Value::String(server)), None, Some(Value::String(tool))) = (server, server_id, tool)
    else {
        return Ok(None);
    };
    let arguments = match body.get("arguments") {
        None => Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => return Ok(None),
    };
    let intent = match body.get("intent") {
        Some(Value::String(intent)) if !intent.is_empty() => Some(intent.clone()),
        _ => None,
    };
    Ok(Some(RestCall {
        server: server.clone(),
        caller_server: server.clone(),
        tool: tool.clone(),
        arguments,
        offload,
        intent,
    }))
}

/// Why a REST request got no caller context.
enum NoContext {
    /// Python refused the caller, answered verbatim.
    Refused(Box<Response<Body>>),
    /// The endpoint gave no usable answer in time: the front door's typed unavailable.
    Unavailable(Box<Response<Body>>),
}

/// A hold inside context resolution, for tests: awaited after the endpoint's context reply
/// arrives and before it is read, so a request parked there has asked for its context once
/// and holds no pair yet. A test installs it in the family context; production installs
/// none.
pub trait ContextBarrier: Send + Sync {
    /// Resolves when the request may read its context reply.
    fn hold_context(&self) -> BoxFut<'_, ()>;
}

/// The caller context the endpoint derives for a REST request with `arguments` and `body`.
/// A context that times out or arrives malformed never relays the call: the call would
/// then run under Python's route without the gateway's pass and fence. Nothing in a route
/// runs until this resolves, the [`ContextBarrier`] included.
async fn resolve_context(
    state: &FrontDoorState,
    client: &CompatClient,
    parts: &Parts,
    arguments: Value,
    body: &Value,
) -> Result<ContextReply, NoContext> {
    let request = ContextReq {
        surface: "rest".to_owned(),
        arguments,
        body: Some(body.clone()),
        session_id: None,
        project_id: None,
    };
    let reply = client.context(parts, request).await;
    if let Some(barrier) = state.context.extension::<Arc<dyn ContextBarrier>>() {
        barrier.hold_context().await;
    }
    match reply {
        Ok(reply) => Ok(reply),
        // The admission gate refused before any route ran: the gateway answers its own copy.
        Err(error) if error.is_shutdown_refusal() => Err(NoContext::Refused(Box::new(
            rest_shapes::shutdown_in_progress(),
        ))),
        Err(CompatError::Status(status, refusal)) if status < 500 => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            Err(NoContext::Refused(Box::new(rest_shapes::answer(
                status, &refusal,
            ))))
        }
        Err(_) => Err(NoContext::Unavailable(Box::new(
            state.backend_unavailable(),
        ))),
    }
}

/// The endpoint request a call would send undecided, encoded.
fn outbound(call: &RestCall, body: &Value, cli_internal: bool, timeout: Option<f64>) -> String {
    let request = CallReq {
        surface: "rest".to_owned(),
        server_name: call.server.clone(),
        tool_name: call.tool.clone(),
        arguments: Value::Object(call.arguments.clone()),
        body: Some(body.clone()),
        session_id: None,
        project_id: None,
        decided: None,
        prepared: None,
        timeout,
        cli_internal,
    };
    serde_json::to_string(&request).unwrap_or_default()
}

/// Serves `POST /api/mcp/tools/call` or the per-tool route at `path`.
async fn call(
    state: &FrontDoorState,
    ready: &Ready<'_>,
    parts: &Parts,
    bytes: &Bytes,
    path: &str,
    start: tokio::time::Instant,
) -> Outcome {
    let (Some(body), Ok(wrapper)) = (object(bytes), wrapper_version(parts)) else {
        return Outcome::Relay;
    };
    let Admission::Admitted(caller) = admission::of(parts) else {
        return Outcome::Relay;
    };
    let cli_internal = wrapper.is_none()
        && parts
            .headers
            .get(CLI_INTERNAL_HEADER)
            .is_some_and(|value| value.as_bytes() == b"1");
    let per_tool = path != CALL_PATH;
    let read = if per_tool {
        // The per-tool row's template claimed exactly these six segments.
        let segments: Vec<&str> = path.split('/').collect();
        let ["", "api", "mcp", server, "tools", tool] = segments[..] else {
            return Outcome::Relay;
        };
        Some(RestCall {
            server: super::resolve::routed(ready.tools.table(), server, tool),
            caller_server: server.to_owned(),
            tool: tool.to_owned(),
            arguments: body.clone(),
            offload: !cli_internal,
            intent: query_param(parts, "intent"),
        })
    } else {
        match read_call(&body) {
            Ok(read) => read,
            Err(error) => {
                rest_shapes::count(&state.context, Counter::Total);
                return Outcome::Answer(rest_shapes::refused(StatusCode::BAD_REQUEST, error));
            }
        }
    };
    let Some(rest) = read else {
        return Outcome::Relay;
    };
    if wrapper.is_some()
        && let Some(stale) = rest_shapes::stale_wrapper(&rest.tool, wrapper)
    {
        rest_shapes::count(&state.context, Counter::Total);
        return Outcome::Answer(rest_shapes::ok(&stale));
    }
    let body = Value::Object(body);
    let served = if per_tool {
        Served::RestPerTool
    } else {
        Served::RestCall
    };
    let pass_runs = preflight::pass_runs(served, wrapper.is_some(), caller);
    let scope = Scope::of(parts.extensions.get::<Admission>());
    let call_id = parts.headers.get(CALL_ID_HEADER).map(HeaderValue::to_str);
    let Ok(call_id) = call_id.transpose() else {
        if EffectAuthority::from_verified(parts, ready.pool)
            .await
            .is_err()
        {
            return Outcome::Relay;
        }
        rest_shapes::count(&state.context, Counter::Total);
        return Outcome::Answer(rest_shapes::refused(
            StatusCode::BAD_REQUEST,
            "Invalid x-gobby-call-id header",
        ));
    };
    let ordinary = wrapper.is_some() && rest_shapes::ordinary_wrapper_tool(&rest.tool);
    let budget = call_id
        .and_then(|id| {
            super::request_budget::RequestBudget::new(id, start, ordinary, &rest.server, &rest.tool)
        })
        .map(Arc::new);
    let identity = budget
        .as_ref()
        .and_then(|budget| budget.deadline())
        .map(|deadline| (deadline, rest.server.clone(), rest.tool.clone()));
    let run = dispatch_call(
        state,
        ready,
        CallRequest {
            rest,
            parts,
            body,
            served,
            pass_runs,
            cli_internal,
            scope: scope.as_ref(),
            call_id,
            budget: budget.clone(),
        },
    );
    let outcome = if let (Some(budget), Some((deadline, server, tool))) = (&budget, identity) {
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(deadline) => {
                Outcome::Answer(budget.reply_at_deadline(ready.cancel, scope.as_ref().zip(call_id), &server, &tool))
            }
            outcome = run => outcome,
        }
    } else {
        run.await
    };
    match &outcome {
        Outcome::Answer(response) => {
            super::request_budget::account_reply(&state.context, response, budget.as_deref())
        }
        Outcome::ContextUnavailable(_) => {
            if let Some(budget) = &budget {
                budget.report("context_unavailable", false);
            }
        }
        Outcome::Relay | Outcome::Compare(_) => {
            if let Some(budget) = &budget {
                budget.report("relayed", false);
            }
        }
    }
    outcome
}

struct CallRequest<'a> {
    rest: RestCall,
    parts: &'a Parts,
    body: Value,
    served: Served,
    pass_runs: bool,
    cli_internal: bool,
    scope: Option<&'a Scope>,
    call_id: Option<&'a str>,
    budget: Option<Arc<super::request_budget::RequestBudget>>,
}

async fn dispatch_call(
    state: &FrontDoorState,
    ready: &Ready<'_>,
    request: CallRequest<'_>,
) -> Outcome {
    let CallRequest {
        mut rest,
        parts,
        body,
        served,
        pass_runs,
        cli_internal,
        scope,
        call_id,
        budget,
    } = request;
    let Ok(authority) = EffectAuthority::from_verified(parts, ready.pool).await else {
        return Outcome::Relay;
    };
    let per_tool = matches!(served, Served::RestPerTool);
    let backend = rest.backend(ready.tools.table(), per_tool);
    let native = backend == Backend::Native;
    // A Native call is bounded by its own handler; a Proxy call by Python's tool timeout,
    // which a Native call the policy may rewrite to a Proxy target carries as well.
    let proxy_timeout = if native && !pass_runs {
        None
    } else {
        Some(tool_timeout(ready.pool).await)
    };
    let timeout = proxy_timeout.filter(|_| !native);
    // The undecided request is checked before any context request or op frame; a decided
    // one is checked again by the Proxy backend before it is sent.
    let encoded = outbound(&rest, &body, cli_internal, timeout);
    if encoded.len() > REQUEST_MAX_BYTES {
        let answer =
            rest_shapes::request_too_large(&rest.server, &rest.tool, encoded.chars().count());
        return Outcome::Answer(super::request_budget::tag_reply(&answer));
    }
    drop(encoded);
    // The caller's cancel namespace, its verified bound session, and the call's own id. A
    // live tombstone for the id answers before any context request, and again once the
    // context is resolved and before the pass; the call entry's admit stays authoritative.
    if tombstoned(ready.cancel, scope, call_id) {
        return cancelled(&rest.server, &rest.tool);
    }
    // A Native registry server is the gateway's own, which Python's checks never cover. For
    // any other, the call route asks even for an unmarked Proxy call, for Python's server
    // checks alone (staging); the name they resolve, maybe a Native entry, is classified anew.
    let checked = !per_tool && ready.tools.registry().tools(&rest.server).next().is_none();
    // A Native or Compare call takes its caller context from the endpoint, pass or not.
    let contextual = backend != Backend::Proxy || pass_runs;
    let reply = if contextual || checked {
        let arguments = Value::Object(rest.arguments.clone());
        match resolve_context(state, ready.client, parts, arguments, &body).await {
            Ok(reply) => Some(reply),
            // A failed verdict-only ask leaves the call as it stands without one.
            Err(_) if !contextual => None,
            Err(NoContext::Refused(refusal)) => {
                return Outcome::Answer(*refusal);
            }
            Err(NoContext::Unavailable(unavailable)) => {
                return Outcome::ContextUnavailable(*unavailable);
            }
        }
    } else {
        None
    };
    if let Some(reply) = reply.as_ref().filter(|_| checked)
        && let Some(answer) =
            rest_shapes::server_checks(reply.server_resolution.as_ref(), &mut rest.server)
    {
        return Outcome::Answer(answer);
    }
    let backend = rest.backend(ready.tools.table(), per_tool);
    let mut context = if let Some(reply) = reply.filter(|_| backend != Backend::Proxy || pass_runs)
    {
        // An unbound pass-running call is never dispatched natively: Python answers it. A
        // Proxy call goes to the endpoint, behind which Python dispatches it anyway.
        if pass_runs && reply.session_id.is_none() && backend != Backend::Proxy {
            return Outcome::Relay;
        }
        let context = CallContext::new(
            reply.session_id.clone().unwrap_or_default(),
            reply.project_id.clone(),
        )
        .with_authority(authority.clone())
        .with_cli_internal(cli_internal);
        if !pass_runs {
            let scope = AuthorizedScope::new(
                authority,
                reply.session_id,
                reply.project_id,
                reply.dispatch_project_id,
            );
            // A context built here has no scope before this one write.
            let _ = context.authorized_scope.set(scope);
        }
        context
    } else {
        CallContext::new(String::new(), None)
            .with_authority(authority)
            .with_cli_internal(cli_internal)
    };
    // A cancel that landed while the context was resolved: the last point before the pass.
    if let Some(budget) = &budget {
        budget.context_done();
    }
    context.request_budget = budget;
    if tombstoned(ready.cancel, scope, call_id) {
        return cancelled(&rest.server, &rest.tool);
    }
    let entry = CallEntry::new(
        Arc::clone(ready.tools),
        Arc::clone(ready.cancel),
        Arc::new(NoUpstream),
    )
    .with_metrics_pool(Arc::clone(ready.pool));
    let answer = entry
        .call_rest(RestEntryCall {
            inbound: parts,
            scope,
            call_id,
            context,
            served,
            pass_runs,
            offload: rest.offload,
            cli_internal,
            intent: rest.intent.as_deref(),
            timeout: proxy_timeout,
            body: &body,
            call: CanonicalCall {
                server: rest.server,
                tool: rest.tool,
                arguments: rest.arguments,
            },
            caller_server: rest.caller_server,
        })
        .await;
    let shaped = match answer.form {
        RestForm::BackendUnavailable => return Outcome::Answer(state.backend_unavailable()),
        RestForm::RequestTooLarge => {
            return Outcome::Answer(super::request_budget::tag_reply(&answer.result));
        }
        RestForm::InternalError => return Outcome::Answer(rest_shapes::internal_error()),
        RestForm::ShutdownRefusal => return Outcome::Answer(rest_shapes::shutdown_in_progress()),
        RestForm::DeadlineElapsed => {
            return Outcome::Answer(super::request_budget::tag_deadline(&answer.result));
        }
        RestForm::ToolResult => rest_shapes::shape(answer.result, true),
        RestForm::Plain | RestForm::Answered => rest_shapes::shape(answer.result, false),
    };
    Outcome::Answer(super::request_budget::tag_reply(&shaped))
}

/// Whether `scope` holds a live tombstone for `call_id`, read without registering or
/// consuming anything. A call with no namespace or no id has none.
fn tombstoned(registry: &Registry, scope: Option<&Scope>, call_id: Option<&str>) -> bool {
    call_id.is_some_and(|call_id| registry.is_tombstoned(scope, call_id))
}

/// The answer to a call to `server:tool` whose id its namespace already cancelled, as the
/// call entry's admit answers it, with nothing sent.
fn cancelled(server: &str, tool: &str) -> Outcome {
    let payload = Refused::Cancelled.payload(server, tool);
    Outcome::Answer(super::request_budget::tag_reply(&rest_shapes::shape(
        payload, false,
    )))
}

/// Serves `POST /api/mcp/tools/schema` for a Native tool named as written, with Python's
/// shape and the schema lease under enforcement. A Compare tool, by any name Python resolves
/// to it, relays whole, and Python's answer, which writes its own lease, is compared with
/// the registered definition in that shape. Every other lookup relays whole.
async fn schema(
    state: &FrontDoorState,
    ready: &Ready<'_>,
    parts: &Parts,
    bytes: &Bytes,
) -> Outcome {
    if EffectAuthority::from_verified(parts, ready.pool)
        .await
        .is_err()
    {
        return Outcome::Relay;
    }
    let (Some(body), Ok(wrapper)) = (object(bytes), wrapper_version(parts)) else {
        return Outcome::Relay;
    };
    let Admission::Admitted(caller) = admission::of(parts) else {
        return Outcome::Relay;
    };
    let (Some(Value::String(server)), Some(Value::String(tool))) =
        (body.get("server_name"), body.get("tool_name"))
    else {
        return Outcome::Relay;
    };
    // Python refuses an empty name before it reads either one.
    if body.get("server_id").is_some_and(truthy) || server.is_empty() || tool.is_empty() {
        return Outcome::Relay;
    }
    let (named_server, named_tool) = rest_shapes::schema_ref(server, tool);
    let backend = ready.tools.table().backend(named_server, named_tool);
    let Some(registered) = ready.tools.registry().tool(named_server, named_tool) else {
        return Outcome::Relay;
    };
    match backend {
        Backend::Compare => {
            return Outcome::Compare(rest_shapes::described(registered, named_server));
        }
        Backend::Native if (named_server, named_tool) == (server.as_str(), tool.as_str()) => {}
        Backend::Native | Backend::Proxy => return Outcome::Relay,
    }
    let whole = Value::Object(body.clone());
    let reply = match resolve_context(state, ready.client, parts, whole.clone(), &whole).await {
        Ok(reply) => reply,
        Err(NoContext::Refused(answer) | NoContext::Unavailable(answer)) => {
            return Outcome::Answer(*answer);
        }
    };
    let enforced = preflight::pass_runs(Served::RestCall, wrapper.is_some(), caller);
    if enforced && let (Some(session), Some(leases)) = (&reply.session_id, ready.tools.leases()) {
        leases.record(session, server, tool).await;
    }
    Outcome::Answer(rest_shapes::ok(&rest_shapes::described(registered, server)))
}

/// The call entry's upstream leg on REST, which sends nothing: a REST call that is not
/// Native goes through the Proxy backend.
struct NoUpstream;

impl Upstream for NoUpstream {
    fn send<'a>(
        &'a self,
        _inbound: &'a Parts,
        _context: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        Box::pin(async move { error_answer(call, &CompatError::Unavailable) })
    }
}

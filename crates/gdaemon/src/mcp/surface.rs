//! The gateway surface: whether the front door mounts the native `/mcp` claim rows.
//!
//! The explicit [`GatewayMount::Proxy`] registers nothing, so every `/mcp` and cancel
//! request takes the fallback. The compiled default, [`GatewayMount::Native`], registers exact
//! rows for `GET`, `POST` and `DELETE /mcp` and for `POST /api/mcp/tools/cancel`, all after
//! the refusal gate and authentication, on the backend door only. OPTIONS and every other
//! method on `/mcp` are left to the fallback.
//!
//! Each path also has an upgrade-only row, which wins over its other rows. The front door
//! carries a refused admission on an upgrade to that row, and the surface passes an upgrade
//! on to the fallback's splice, so it answers as it does without the mount. There are two
//! exceptions, since Python could serve either as a plain request: a `GET` on the template
//! list that the native answer owns (see [`template_list`]), and on `/mcp` a refused
//! admission or a request that [`foreign_session`] answers (see [`refused_upgrade`]).
//! On a request that is not an upgrade the front door answers a refused or unauthenticated
//! admission before the surface runs, so the surface sees only admitted requests. It gives
//! four answers of its own: the cancel route's (see [`cancel`]), the MCP SDK's 413 for a
//! `/mcp` body above 4 MiB, for an API key or a class A cookie, whose refusals the front
//! door adjudicates, the answer to a `call_tool` that meets every interception
//! condition of the family context's [`NativeRuntime`] (see [`super::intercept`]), and the
//! answer of [`foreign_session`]. Every other request is relayed whole through the proxy,
//! as the fallback relays it.
//!
//! When the family context holds a [`NativeRuntime`] with a [`SessionTable`], every `/mcp`
//! relay also keeps that table: an
//! `initialize` from an API key or a class A cookie is teed for its result, the owner's
//! DELETE is tracked, requests in a session are counted on its entry, and a relayed 404
//! drops the entry. The relayed answers themselves are unchanged.
//!
//! A CORS preflight is decided before any claim phase. The front door answers one itself
//! when a claim row would serve the method it asks about, so a preflight for a claimed
//! method on `/mcp` is the front door's own answer on the native mount.

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::body::{Body, HttpBody as _};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE, SERVER};
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use bytes::Bytes;
use gobby_core::admission::{Admission, BrowserScope, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::body::Frame;
use serde_json::{Value, json};

use super::cancel::{Registry, Scope};
use super::confined_lists::GatewayScope;
use super::intercept::{Interception, intercept};
use super::registry::template_list;
use super::rest;
use super::runtime::NativeRuntime;
use super::session::{
    DeleteAnswer, DeleteToken, OwnerKey, PendingInitialize, RequestGuard, SESSION_HEADER,
    SessionTable, StreamGuard, session_not_found,
};
use crate::front_door::{FrontDoorState, proxy, request_path, ws};

/// The `/mcp` endpoint, matched exactly as Python registers it.
pub(crate) const MCP_PATH: &str = "/mcp";

/// The cancel route, which only the native mount claims.
const CANCEL_PATH: &str = "/api/mcp/tools/cancel";

/// The header a wrapper call carries its terminal context in (Python's
/// `TERMINAL_CONTEXT_HEADER`, session_context.py:30).
const TERMINAL_CONTEXT_HEADER: &str = "x-gobby-terminal-context";

/// The MCP SDK's request body cap.
pub const BODY_CAP: usize = 4 * 1024 * 1024;

/// The SDK's answer to a body above [`BODY_CAP`].
const TOO_LARGE: &str = "Request body too large";

/// A row of the native mount: an exact path, after the refusal gate and authentication,
/// from any peer.
const fn row(method: Option<Method>, path: &'static str, kind: Kind) -> RouteClaim {
    RouteClaim {
        method,
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind,
    }
}

/// The native mount's rows. Each path's upgrade-only row comes first, so it wins the tie
/// with that path's other rows: a refused admission on an upgrade is then carried to the
/// splice, as the WebSocket surface carries it without the mount. `/mcp` is claimed only
/// for the methods the SDK serves, so OPTIONS and every other method take the fallback.
static GATEWAY_CLAIMS: &[RouteClaim] = &[
    super::worker_ingress::CLAIM,
    row(None, MCP_PATH, Kind::UpgradeOnly),
    row(Some(Method::GET), MCP_PATH, Kind::Any),
    row(Some(Method::POST), MCP_PATH, Kind::Any),
    row(Some(Method::DELETE), MCP_PATH, Kind::Any),
    row(Some(Method::POST), CANCEL_PATH, Kind::UpgradeOnly),
    row(Some(Method::POST), CANCEL_PATH, Kind::Any),
];

/// Which `/mcp` mount a front door is built with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GatewayMount {
    /// No gateway claim row is registered.
    Proxy,
    /// The compiled default registers the native gateway's claim rows.
    #[default]
    Native,
}

/// How the registered gateway serves streamable HTTP transport sessions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum McpTransport {
    /// The Python worker owns the transport.
    #[default]
    Proxy,
    /// The Rust front door owns the transport.
    Native,
}

mod native;

impl GatewayMount {
    /// The route families a routing table is built from under this mount: `base`, with the
    /// gateway surface appended for the native mount.
    pub fn families(
        self,
        base: &[&'static dyn RouteFamily<FrontDoorState>],
    ) -> Vec<&'static dyn RouteFamily<FrontDoorState>> {
        let mut families = base.to_vec();
        if self == GatewayMount::Native {
            families.push(&GatewaySurface);
            families.push(&super::tool_discovery::DiscoverySurface);
        }
        families
    }
}

/// The native mount's surface. It has no table path (empty prefixes and an empty router),
/// so only its claim rows reach it, and it is Native by default so the claim runner
/// consults those rows.
pub struct GatewaySurface;

impl RouteFamily<FrontDoorState> for GatewaySurface {
    fn name(&self) -> &'static str {
        "mcp_gateway"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }
    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }
    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }
    fn websocket(&self, state: &FrontDoorState) -> gobby_core::family::websocket::WsFamilyPorts {
        super::ws_call::ToolCallWs::ports(&state.context)
    }
    /// The `/mcp` and cancel rows, the REST rows, then the templates rows.
    fn route_claims(&self) -> &'static [RouteClaim] {
        static CLAIMS: OnceLock<Vec<RouteClaim>> = OnceLock::new();
        CLAIMS.get_or_init(|| {
            GATEWAY_CLAIMS
                .iter()
                .chain(rest::REST_CLAIMS)
                .chain(template_list::CLAIMS)
                .cloned()
                .collect()
        })
    }
    /// A confined browser caller is served GET on the two tool lists and on the template
    /// list, which relays, and nothing else.
    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&GatewayScope)
    }
    /// The WebSocket listener door serves upgrades only; the gateway claims nothing there.
    fn claim_enabled(&self, state: &FrontDoorState) -> bool {
        !state.ws_listener
    }
    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            if request.uri().path() == super::worker_ingress::PATH {
                return Err(super::worker_ingress::serve(state, peer, request).await);
            }
            // An upgrade is passed on to the fallback's splice, with its raw target
            // restored, exactly as the WebSocket surface passes it on. A bound template
            // listing and some `/mcp` upgrades are refused instead: Python could serve
            // either as a plain request.
            if ws::is_upgrade(request.headers()) && !native::selected(state, &request) {
                let refusal = template_list::refused_upgrade(state, &request)
                    .or_else(|| refused_upgrade(state, &request));
                return refusal.map_or(Ok(request), Err);
            }
            Err(serve(state, request).await)
        })
    }
}

/// The answer to an upgrade on `/mcp` that is not passed on: the front door's own refusal
/// for a refused admission, whether or not its session has an entry, and otherwise the
/// answer of [`foreign_session`]. `None` for every other upgrade.
fn refused_upgrade(state: &FrontDoorState, request: &Request<Body>) -> Option<Response<Body>> {
    if request_path::of(request) != MCP_PATH {
        return None;
    }
    if let Some(Admission::Rejected(refusal)) = request.extensions().get() {
        return Some(refusal.clone().into_response());
    }
    let runtime = state.context.extension::<NativeRuntime>()?;
    foreign_session(runtime.sessions()?, request)
}

/// Python's answer to a session it does not know, for a request in a session with an entry
/// in any state that a user other than the caller's opened, or whose caller names no user.
/// `None` when the session has no entry. It counts nothing on the entry.
fn foreign_session(table: &SessionTable, request: &Request<Body>) -> Option<Response<Body>> {
    let entry = table.entry(session_id(request.headers())?)?;
    let owner = match &entry.owner {
        OwnerKey::ApiKey { user_id, .. } | OwnerKey::Browser { user_id, .. } => user_id,
    };
    let user = match request.extensions().get() {
        Some(Admission::Admitted(caller)) => caller_user(caller),
        // The front door refuses every request on this path that it does not admit, so none
        // comes here; one that did would be refused and never passed on.
        Some(Admission::Unauthenticated | Admission::Rejected(_)) | None => None,
    };
    if user == Some(owner.as_str()) {
        return None;
    }
    let mut response = session_not_found();
    // Python's own answer names its server.
    response
        .headers_mut()
        .insert(SERVER, HeaderValue::from_static("uvicorn"));
    Some(response)
}

/// The user `caller` acts as, for a caller that names one. Every variant is named, so a new
/// one needs a decision here.
fn caller_user(caller: &Caller) -> Option<&str> {
    match caller {
        Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => Some(user_id),
        Caller::BrowserConfined(confinement) => Some(&confinement.user_id),
        Caller::BreakGlass
        | Caller::Agent(_)
        | Caller::AgentRenewal(_)
        | Caller::RuntimeGrant(_)
        | Caller::Internal { .. }
        | Caller::DaemonOwned { .. } => None,
    }
}

/// The session a request names, read as Python reads it: the first header's value.
fn session_id(headers: &HeaderMap) -> Option<&str> {
    headers.get(SESSION_HEADER)?.to_str().ok()
}

/// Answers one claimed request that is not an upgrade. The cancel route is answered
/// natively (see [`cancel`]). On `/mcp`, an API key or class A cookie gets the size check
/// first. A `/mcp` request that meets every interception condition is served natively (see
/// [`intercept`]), and any other is relayed. With a session table in the family context,
/// the relay also keeps that table and refuses some requests in a session (see [`relay`]).
async fn serve(state: &FrontDoorState, request: Request<Body>) -> Response<Body> {
    if request_path::of(&request) == CANCEL_PATH {
        return cancel(state, request).await;
    }
    if template_list::claims(&request) {
        return template_list::serve(state, request).await;
    }
    if rest::claims(&request) {
        return rest::serve(state, request).await;
    }
    if request_path::of(&request) != MCP_PATH {
        return proxy::forward(state, request).await;
    }
    let request = if size_checked(request.extensions().get()) {
        match within_cap(request).await {
            Ok(request) => request,
            Err(response) => return *response,
        }
    } else {
        request
    };
    let runtime = state.context.extension::<NativeRuntime>();
    if native::selected(state, &request) {
        return native::serve(state, runtime.as_deref(), request).await;
    }
    let request = match runtime.as_deref() {
        Some(runtime) => match intercept(runtime, request).await {
            Interception::Native(response) => return response,
            Interception::Relay(request) => request,
        },
        None => request,
    };
    match runtime.as_deref().and_then(NativeRuntime::sessions) {
        Some(table) => relay(state, table, request).await,
        None => proxy::forward(state, request).await,
    }
}

/// Answers `POST /api/mcp/tools/cancel {call_id}`, a native route with no Python
/// counterpart. A caller with no bound session has no cancel namespace and gets Python's
/// answer to a wrapper call whose caller session does not resolve, a 409 given before the
/// family context is read, so it holds with or without a native runtime. A caller with a
/// bound session has `call_id` cancelled in that namespace (see [`Registry::cancel`]), or a
/// 422 for a body that names no call id, a 400 for a body that breaks in transit and the
/// SDK's 413 above [`BODY_CAP`]. Only a caller with a bound session and no native runtime
/// in the family context is relayed.
async fn cancel(state: &FrontDoorState, request: Request<Body>) -> Response<Body> {
    let Some(scope) = Scope::of(request.extensions().get::<Admission>()) else {
        return session_required(request.headers());
    };
    let runtime = state.context.extension::<NativeRuntime>();
    let Some(registry) = runtime.as_deref().and_then(NativeRuntime::cancel) else {
        return proxy::forward(state, request).await;
    };
    match read_capped(request.into_body()).await {
        Read::Whole { bytes, .. } => cancelled(registry, &scope, &bytes),
        Read::TooLarge => too_large(),
        Read::Broken(_) => json_answer(
            StatusCode::BAD_REQUEST,
            r#"{"detail":"There was an error parsing the body"}"#.to_owned(),
        ),
    }
}

/// The answer to a cancel in `scope` with `body`: `{"cancelled": <bool>}`, or a 422 when
/// the body names no call id.
fn cancelled(registry: &Registry, scope: &Scope, body: &[u8]) -> Response<Body> {
    let call_id = serde_json::from_slice::<Value>(body).ok().and_then(|body| {
        body.get("call_id")
            .and_then(Value::as_str)
            .filter(|call_id| !call_id.is_empty())
            .map(str::to_owned)
    });
    match call_id {
        Some(call_id) => json_answer(
            StatusCode::OK,
            json!({"cancelled": registry.cancel(scope, &call_id)}).to_string(),
        ),
        None => json_answer(
            StatusCode::UNPROCESSABLE_ENTITY,
            r#"{"detail":"call_id is required"}"#.to_owned(),
        ),
    }
}

/// Python's 409 for a wrapper call whose caller session does not resolve, as FastAPI
/// renders the HTTPException raised at request_context.py:49-58. `terminal_context_seen`
/// is whether the request carries the terminal context header (request_context.py:77-78,
/// :159).
pub(super) fn session_required(headers: &HeaderMap) -> Response<Body> {
    let seen = headers.contains_key(TERMINAL_CONTEXT_HEADER);
    json_answer(
        StatusCode::CONFLICT,
        format!(
            "{{\"detail\":{{\"success\":false,\"error_code\":\"SESSION_REQUIRED\",\
             \"error\":\"Wrapper caller session could not be resolved\",\
             \"terminal_context_seen\":{seen}}}}}"
        ),
    )
}

/// A JSON answer with `status` and `body`.
fn json_answer(status: StatusCode, body: String) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// Relays one `/mcp` request whole while keeping the session table:
/// - an `initialize` from an API key or a class A cookie is teed for its result;
/// - the owner's DELETE is tracked and settled on Python's answer;
/// - a GET stream, or any other request in a session, is counted on its entry while its
///   answer is open;
/// - a 404 for a session drops its entry, only while the entry is still the one the
///   request was counted on.
///
/// Every relayed answer reaches the client unchanged. A request [`foreign_session`] answers
/// is not relayed and leaves its entry as it was.
async fn relay(
    state: &FrontDoorState,
    table: &Arc<SessionTable>,
    request: Request<Body>,
) -> Response<Body> {
    if let Some(refusal) = foreign_session(table, &request) {
        return refusal;
    }
    let owner = OwnerKey::of(request.extensions());
    let session = session_id(request.headers()).map(str::to_owned);
    let method = request.method().clone();
    let (response, incarnation) = match (method, session.as_deref(), owner) {
        (Method::POST, None, Some(owner)) => (initialize(state, table, owner, request).await, None),
        (Method::DELETE, Some(session), Some(owner)) => {
            delete(state, table, session, &owner, request).await
        }
        (Method::GET, Some(session), _) => {
            let guard = table.stream(session);
            let incarnation = guard.as_ref().map(StreamGuard::incarnation);
            (
                hold(proxy::forward(state, request).await, guard),
                incarnation,
            )
        }
        (_, Some(session), _) => {
            let guard = table.request(session);
            let incarnation = guard.as_ref().map(RequestGuard::incarnation);
            (
                hold(proxy::forward(state, request).await, guard),
                incarnation,
            )
        }
        _ => (proxy::forward(state, request).await, None),
    };
    if let Some(session) = &session
        && response.status() == StatusCode::NOT_FOUND
    {
        table.relayed_not_found(session, incarnation);
    }
    response
}

/// Relays a POST with no session from `owner`. When its body is an `initialize` request,
/// the backend watch is snapshotted immediately before it is forwarded, and its answer is
/// teed for the correlated result.
async fn initialize(
    state: &FrontDoorState,
    table: &Arc<SessionTable>,
    owner: OwnerKey,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let (bytes, body) = match read_capped(body).await {
        Read::Whole { bytes, trailers } => (bytes.clone(), resend(bytes, trailers)),
        Read::TooLarge => return too_large(),
        Read::Broken(body) => {
            return proxy::forward(state, Request::from_parts(parts, body)).await;
        }
    };
    let request_id = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(|message| message.get("method").and_then(Value::as_str) == Some("initialize"))
        .and_then(|message| message.get("id").cloned());
    let Some(request_id) = request_id else {
        return proxy::forward(state, Request::from_parts(parts, body)).await;
    };
    let pending = PendingInitialize {
        request_id,
        owner,
        snapshot: table.snapshot(),
    };
    let response = proxy::forward(state, Request::from_parts(parts, body)).await;
    table.tee_initialize(pending, response)
}

/// Relays a DELETE in `session` from `owner`, tracked when `owner` opened the session.
/// Returns the answer and the incarnation of the entry the DELETE was counted on.
async fn delete(
    state: &FrontDoorState,
    table: &Arc<SessionTable>,
    session: &str,
    owner: &OwnerKey,
    request: Request<Body>,
) -> (Response<Body>, Option<u64>) {
    // Tracked or not, the DELETE counts in flight until its answer is dropped.
    let guard = table.request(session);
    let incarnation = guard.as_ref().map(RequestGuard::incarnation);
    let Some(token) = table.begin_delete(session, owner) else {
        return (
            hold(proxy::forward(state, request).await, guard),
            incarnation,
        );
    };
    let pending = PendingDelete {
        table: Arc::clone(table),
        token: Some(token),
    };
    let response = match proxy::try_forward(state, request).await {
        Ok(response) => {
            pending.settle(DeleteAnswer::Status(response.status()));
            hold(response, guard)
        }
        Err(error) => {
            pending.settle(DeleteAnswer::Failed);
            error.into_response(state)
        }
    };
    (response, incarnation)
}

/// A tracked DELETE not yet settled. Dropped unsettled, as when the client goes away
/// before Python answers, it settles as having no answer.
struct PendingDelete {
    table: Arc<SessionTable>,
    token: Option<DeleteToken>,
}

impl PendingDelete {
    fn settle(mut self, answer: DeleteAnswer) {
        if let Some(token) = self.token.take() {
            self.table.settle_delete(token, answer);
        }
    }
}

impl Drop for PendingDelete {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            self.table.settle_delete(token, DeleteAnswer::Failed);
        }
    }
}

/// `response` unchanged, holding `guard` until its body is dropped.
fn hold<G: Send + 'static>(response: Response<Body>, guard: Option<G>) -> Response<Body> {
    let Some(guard) = guard else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let body = body.map_frame(move |frame| {
        let _held = &guard;
        frame
    });
    Response::from_parts(parts, Body::new(body))
}

/// Whether the admission is one whose oversize body the SDK refuses before Python's own
/// middleware could answer: an API key or a class A cookie.
fn size_checked(admission: Option<&Admission>) -> bool {
    matches!(
        admission,
        Some(Admission::Admitted(
            Caller::ApiKey { .. } | Caller::Browser { .. }
        ))
    )
}

/// The request unchanged when its body is within [`BODY_CAP`], or the SDK's 413.
///
/// A declared length above the cap is refused unread. A declared length within it passes
/// untouched, since the transport holds the body to that length. A body of unknown length
/// is read up to the cap and sent on as a stream, so its framing stays as it arrived.
async fn within_cap(request: Request<Body>) -> Result<Request<Body>, Box<Response<Body>>> {
    match declared_length(request.headers()) {
        Some(Declared::Over) => return Err(Box::new(too_large())),
        Some(Declared::Within) => return Ok(request),
        None => {}
    }
    let (parts, body) = request.into_parts();
    if let Some(len) = body.size_hint().exact() {
        // A body whose length the transport knows without a header, such as an empty one.
        if len > BODY_CAP as u64 {
            return Err(Box::new(too_large()));
        }
        return Ok(Request::from_parts(parts, body));
    }
    match read_capped(body).await {
        Read::Whole { bytes, trailers } => Ok(Request::from_parts(parts, resend(bytes, trailers))),
        Read::TooLarge => Err(Box::new(too_large())),
        Read::Broken(body) => Ok(Request::from_parts(parts, body)),
    }
}

/// A body read up to a cap.
pub(super) enum Read {
    /// The whole body and its trailers.
    Whole {
        bytes: Bytes,
        trailers: Option<HeaderMap>,
    },
    /// The body passed the cap.
    TooLarge,
    /// The client's body broke before it ended: a body that meets the same failure, so the
    /// relay fails as the fallback would have while streaming it.
    Broken(Body),
}

/// A body read up to [`BODY_CAP`].
pub(super) async fn read_capped(body: Body) -> Read {
    read_capped_to(body, BODY_CAP).await
}

/// A body read up to `cap` bytes.
pub(super) async fn read_capped_to(body: Body, cap: usize) -> Read {
    match Limited::new(body, cap).collect().await {
        Ok(collected) => {
            let trailers = collected.trailers().cloned();
            Read::Whole {
                bytes: collected.to_bytes(),
                trailers,
            }
        }
        Err(error) if error.is::<http_body_util::LengthLimitError>() => Read::TooLarge,
        Err(error) => {
            let frames = [Err::<Frame<Bytes>, _>(axum::Error::new(error))];
            Read::Broken(Body::new(StreamBody::new(futures_util::stream::iter(
                frames,
            ))))
        }
    }
}

/// A body of `bytes` and `trailers` sent on as a stream, so its framing stays as it
/// arrived.
pub(super) fn resend(bytes: Bytes, trailers: Option<HeaderMap>) -> Body {
    let mut frames = vec![Ok::<_, axum::Error>(Frame::data(bytes))];
    if let Some(trailers) = trailers {
        frames.push(Ok(Frame::trailers(trailers)));
    }
    Body::new(StreamBody::new(futures_util::stream::iter(frames)))
}

/// What a request's `content-length` declares about the cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Declared {
    Over,
    Within,
}

/// The declared length against the cap, read as the SDK reads it: a value that is not an
/// integer declares nothing, and the body is counted instead.
fn declared_length(headers: &HeaderMap) -> Option<Declared> {
    let value = headers.get(CONTENT_LENGTH)?.to_str().ok()?.trim();
    let digits = value.strip_prefix('+').unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // Digits too many for a u64 are still an integer, and far above the cap.
    let over = digits
        .parse::<u64>()
        .map_or(true, |len| len > BODY_CAP as u64);
    Some(if over {
        Declared::Over
    } else {
        Declared::Within
    })
}

/// The SDK's 413: the status and its text body, with no content type. The front door adds
/// its CORS decoration, as for every answer it makes.
pub(super) fn too_large() -> Response<Body> {
    let mut response = Response::new(Body::from(TOO_LARGE));
    *response.status_mut() = StatusCode::PAYLOAD_TOO_LARGE;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(length: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, length.parse().expect("a header value"));
        headers
    }

    #[test]
    fn a_declared_length_is_read_as_the_sdk_reads_it() {
        let cap = BODY_CAP.to_string();
        let over = (BODY_CAP + 1).to_string();
        let cases = [
            (cap.as_str(), Some(Declared::Within)),
            (over.as_str(), Some(Declared::Over)),
            ("0", Some(Declared::Within)),
            ("+12", Some(Declared::Within)),
            ("99999999999999999999999", Some(Declared::Over)),
            ("-1", None),
            ("ten", None),
            ("", None),
        ];
        let observed: Vec<_> = cases
            .iter()
            .map(|(value, _)| (*value, declared_length(&headers(value))))
            .collect();
        let expected: Vec<_> = cases.iter().map(|(value, want)| (*value, *want)).collect();
        assert_eq!(observed, expected);
        assert_eq!(declared_length(&HeaderMap::new()), None);
    }

    /// The status, content type and body of `response`.
    async fn parts(response: Response<Body>) -> (u16, Option<String>, String) {
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("an answer body")
            .to_bytes();
        (
            status,
            content_type,
            String::from_utf8_lossy(&body).into_owned(),
        )
    }

    /// A scoped cancel answers for its own namespace: an unknown id is tombstoned there
    /// and answers true, a Running id and a Completed id answer false and stay admitted
    /// as they were, and a body naming no call id is refused with nothing changed.
    #[tokio::test]
    async fn a_scoped_cancel_answers_for_its_own_namespace() {
        let registry = Arc::new(Registry::new());
        let (own, other) = (Scope::new("session-a"), Scope::new("session-b"));
        let running = registry.admit(Some(&own), Some("running"));
        registry.admit(Some(&own), Some("done")).map(drop).ok();
        let json = Some("application/json".to_owned());
        let answer = |body: &str| (200, json.clone(), body.to_owned());
        let refused = (
            422,
            json.clone(),
            r#"{"detail":"call_id is required"}"#.to_owned(),
        );
        let bodies: [&[u8]; 7] = [
            br#"{"call_id":"unknown"}"#,
            br#"{"call_id":"running"}"#,
            br#"{"call_id":"done"}"#,
            br#"{"call_id":""}"#,
            br#"{"call_id":7}"#,
            br#"{}"#,
            b"not json",
        ];
        let mut observed = Vec::new();
        for body in bodies {
            observed.push(parts(cancelled(&registry, &own, body)).await);
        }
        let held = (registry.held(&own), registry.held(&other));
        let tombstones = (
            registry.is_tombstoned(Some(&own), "unknown"),
            registry.is_tombstoned(Some(&other), "unknown"),
        );
        drop(running);
        assert_eq!(
            (observed, held, tombstones),
            (
                vec![
                    answer(r#"{"cancelled":true}"#),
                    answer(r#"{"cancelled":false}"#),
                    answer(r#"{"cancelled":false}"#),
                    refused.clone(),
                    refused.clone(),
                    refused.clone(),
                    refused,
                ],
                (2, 0),
                (true, false),
            )
        );
    }

    /// The 409 a caller with no bound session gets, which names whether the request
    /// carried the terminal context header.
    #[tokio::test]
    async fn an_unbound_cancel_answers_pythons_409_session_required() {
        let mut with_context = HeaderMap::new();
        with_context.insert(TERMINAL_CONTEXT_HEADER, HeaderValue::from_static("{}"));
        let unseen = r#"{"detail":{"success":false,"error_code":"SESSION_REQUIRED","error":"Wrapper caller session could not be resolved","terminal_context_seen":false}}"#;
        let seen = r#"{"detail":{"success":false,"error_code":"SESSION_REQUIRED","error":"Wrapper caller session could not be resolved","terminal_context_seen":true}}"#;
        let json = Some("application/json".to_owned());
        assert_eq!(
            (
                parts(session_required(&HeaderMap::new())).await,
                parts(session_required(&with_context)).await,
            ),
            (
                (409, json.clone(), unseen.to_owned()),
                (409, json, seen.to_owned())
            )
        );
    }
}

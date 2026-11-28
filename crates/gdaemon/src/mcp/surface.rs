//! The gateway surface: whether the front door mounts the native `/mcp` claim rows.
//!
//! The compiled default, [`GatewayMount::Proxy`], registers nothing, so every `/mcp` and
//! cancel request takes the unchanged fallback. [`GatewayMount::Native`] registers exact
//! rows for `GET`, `POST` and `DELETE /mcp` and for `POST /api/mcp/tools/cancel`, all after
//! the refusal gate and authentication, on the backend door only. OPTIONS and every other
//! method on `/mcp` are left to the fallback.
//!
//! Each path also has an upgrade-only row, which wins over its other rows. The front door
//! carries a refused admission on an upgrade to that row, and the surface passes every
//! upgrade on to the fallback's splice, so an upgrade answers as it does without the mount.
//! On a request that is not an upgrade the front door answers a refused or unauthenticated
//! admission before the surface runs, so the surface sees only admitted requests. It gives
//! two answers of its own: the MCP SDK's 413 for a `/mcp` body above 4 MiB, for an API key
//! or a class A cookie, whose refusals the front door adjudicates, and the answer to a
//! `call_tool` that meets every interception condition of the family context's
//! [`NativeRuntime`] (see [`super::intercept`]). Every other request is relayed whole
//! through the proxy, as the fallback relays it.
//!
//! When the family context holds a [`NativeRuntime`] with a [`SessionTable`], every `/mcp`
//! relay also keeps that table: an
//! `initialize` from an API key or a class A cookie is teed for its result, the owner's
//! DELETE is tracked, requests in a session are counted on its entry, and a relayed 404
//! drops the entry. The answers themselves are unchanged.
//!
//! A CORS preflight is decided before any claim phase. The front door answers one itself
//! when a claim row would serve the method it asks about, so a preflight for a claimed
//! method on `/mcp` is the front door's own answer on the native mount.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, HttpBody as _};
use axum::http::header::CONTENT_LENGTH;
use axum::http::{HeaderMap, Method, Request, Response, StatusCode};
use bytes::Bytes;
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::body::Frame;
use serde_json::Value;

use super::intercept::{Interception, intercept};
use super::runtime::NativeRuntime;
use super::session::{
    DeleteAnswer, DeleteToken, OwnerKey, PendingInitialize, SESSION_HEADER, SessionTable,
};
use crate::front_door::{FrontDoorState, proxy, request_path, ws};

/// The `/mcp` endpoint, matched exactly as Python registers it.
const MCP_PATH: &str = "/mcp";

/// The cancel route, which only the native mount claims.
const CANCEL_PATH: &str = "/api/mcp/tools/cancel";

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
    /// The compiled default: no gateway claim row is registered.
    #[default]
    Proxy,
    /// The native gateway's claim rows are registered.
    Native,
}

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
    fn route_claims(&self) -> &'static [RouteClaim] {
        GATEWAY_CLAIMS
    }
    /// The WebSocket listener door serves upgrades only; the gateway claims nothing there.
    fn claim_enabled(&self, state: &FrontDoorState) -> bool {
        !state.ws_listener
    }
    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            // An upgrade is passed on, admitted or not, to the fallback's splice, with its
            // raw target restored, exactly as the WebSocket surface passes it on.
            if ws::is_upgrade(request.headers()) {
                return Ok(request);
            }
            Err(serve(state, request).await)
        })
    }
}

/// Answers one claimed request that is not an upgrade: the cancel route and every caller
/// the front door does not adjudicate are relayed, and an API key or class A cookie gets
/// the size check before its relay. A `/mcp` request that meets every interception
/// condition is served natively (see [`intercept`]). With a session table in the family
/// context, a `/mcp` relay also keeps that table (see [`relay`]).
async fn serve(state: &FrontDoorState, request: Request<Body>) -> Response<Body> {
    if request_path::of(&request) != MCP_PATH {
        return proxy::forward(state, request).await;
    }
    let request = if size_checked(request.extensions().get()) {
        match within_cap(request).await {
            Ok(request) => request,
            Err(response) => return response,
        }
    } else {
        request
    };
    let runtime = state.context.extension::<NativeRuntime>();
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

/// Relays one `/mcp` request whole while keeping the session table:
/// - an `initialize` from an API key or a class A cookie is teed for its result;
/// - the owner's DELETE is tracked and settled on Python's answer;
/// - a GET stream, or any other request in a session, is counted on its entry while its
///   answer is open;
/// - a 404 for a session drops its entry.
///
/// Every answer reaches the client unchanged.
async fn relay(
    state: &FrontDoorState,
    table: &Arc<SessionTable>,
    request: Request<Body>,
) -> Response<Body> {
    let owner = OwnerKey::of(request.extensions());
    let session = request
        .headers()
        .get(SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let method = request.method().clone();
    let response = match (method, session.as_deref(), owner) {
        (Method::POST, None, Some(owner)) => initialize(state, table, owner, request).await,
        (Method::DELETE, Some(session), Some(owner)) => {
            delete(state, table, session, &owner, request).await
        }
        (Method::GET, Some(session), _) => {
            let guard = table.stream(session);
            hold(proxy::forward(state, request).await, guard)
        }
        (_, Some(session), _) => {
            let guard = table.request(session);
            hold(proxy::forward(state, request).await, guard)
        }
        _ => proxy::forward(state, request).await,
    };
    if let Some(session) = &session
        && response.status() == StatusCode::NOT_FOUND
    {
        table.relayed_not_found(session);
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
async fn delete(
    state: &FrontDoorState,
    table: &Arc<SessionTable>,
    session: &str,
    owner: &OwnerKey,
    request: Request<Body>,
) -> Response<Body> {
    // Tracked or not, the DELETE counts in flight until its answer is dropped.
    let guard = table.request(session);
    let Some(token) = table.begin_delete(session, owner) else {
        return hold(proxy::forward(state, request).await, guard);
    };
    let pending = PendingDelete {
        table: Arc::clone(table),
        token: Some(token),
    };
    match proxy::try_forward(state, request).await {
        Ok(response) => {
            pending.settle(DeleteAnswer::Status(response.status()));
            hold(response, guard)
        }
        Err(error) => {
            pending.settle(DeleteAnswer::Failed);
            error.into_response(state)
        }
    }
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
async fn within_cap(request: Request<Body>) -> Result<Request<Body>, Response<Body>> {
    match declared_length(request.headers()) {
        Some(Declared::Over) => return Err(too_large()),
        Some(Declared::Within) => return Ok(request),
        None => {}
    }
    let (parts, body) = request.into_parts();
    if let Some(len) = body.size_hint().exact() {
        // A body whose length the transport knows without a header, such as an empty one.
        if len > BODY_CAP as u64 {
            return Err(too_large());
        }
        return Ok(Request::from_parts(parts, body));
    }
    match read_capped(body).await {
        Read::Whole { bytes, trailers } => Ok(Request::from_parts(parts, resend(bytes, trailers))),
        Read::TooLarge => Err(too_large()),
        Read::Broken(body) => Ok(Request::from_parts(parts, body)),
    }
}

/// A body read up to [`BODY_CAP`].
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

pub(super) async fn read_capped(body: Body) -> Read {
    match Limited::new(body, BODY_CAP).collect().await {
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
}

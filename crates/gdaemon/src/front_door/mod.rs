//! `gdaemon serve` front door: owns the public ports and proxies to the Python
//! backend on `127.0.0.1:<port + 100>`.

pub mod auth;
pub mod challenge;
pub mod claims;
pub mod compare;
pub mod health;
pub mod proxy;
pub mod registry;
pub mod relay;
pub mod routes;
pub mod surfaces;
#[cfg(unix)]
pub mod terminal_api;
pub mod tls;
pub mod waivers;
pub mod ws;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{CONNECTION, HeaderName, HeaderValue, UPGRADE};
use axum::http::{HeaderMap, Request, Response, StatusCode};
use gobby_core::family::FamilyContext;

use health::BackendState;
use proxy::ProxyClient;
use routes::RouteTable;

use crate::websocket::broker::BroadcastBroker;
use crate::websocket::transport::NativeWs;

/// Shared state for one listener: its backend target and the proxy client.
#[derive(Clone)]
pub struct FrontDoorState {
    pub native: crate::nodes::NativeRoutes,
    #[cfg(unix)]
    pub runtime: Option<Arc<crate::state::RuntimeState>>,
    pub target: SocketAddr,
    pub backend_state: BackendState,
    pub client: ProxyClient,
    pub auth: Arc<auth::AuthState>,
    /// Where Compare-mode families record outcomes; `None` records nothing.
    pub compare_log: Option<Arc<compare::CompareLog>>,
    /// The native WebSocket transport, shared by every listener of one daemon.
    pub native_ws: NativeWs,
    /// True on the WebSocket-port listener, whose upgrades are the direct entry.
    pub ws_listener: bool,
    /// The process's family context, which claim handlers read.
    pub context: Arc<FamilyContext>,
}

impl FrontDoorState {
    pub fn new(
        target: SocketAddr,
        backend_state: BackendState,
        auth: Arc<auth::AuthState>,
    ) -> Self {
        Self {
            native: crate::nodes::NativeRoutes::default(),
            #[cfg(unix)]
            runtime: None,
            target,
            backend_state,
            client: proxy::client(),
            auth,
            compare_log: None,
            native_ws: NativeWs::new(BroadcastBroker::default(), String::new(), None, target),
            ws_listener: false,
            context: Arc::new(FamilyContext::unconfigured()),
        }
    }

    /// The supervisor's current wait reason for the backend, reported beside its state when
    /// the supervisor is waiting. Read from the runtime so the listener state stays small.
    pub fn backend_wait(&self) -> Option<String> {
        #[cfg(unix)]
        {
            self.runtime
                .as_ref()
                .and_then(|runtime| runtime.backend_wait.borrow().clone())
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// A listener's request handler: upgrades are spliced, everything else is routed.
#[derive(Clone)]
pub struct FrontDoor {
    door: Door,
}

#[derive(Clone)]
enum Door {
    Backend {
        state: FrontDoorState,
        table: Arc<RouteTable>,
    },
    #[cfg(unix)]
    Node {
        node: Arc<crate::state::NodeServices>,
        ws_listener: bool,
    },
}

impl FrontDoor {
    pub fn new(state: FrontDoorState, table: RouteTable) -> Self {
        Self {
            door: Door::Backend {
                state,
                table: Arc::new(table),
            },
        }
    }

    #[cfg(unix)]
    pub fn node(node: Arc<crate::state::NodeServices>, ws_listener: bool) -> Self {
        Self {
            door: Door::Node { node, ws_listener },
        }
    }

    /// Serve one request from `peer`, the address the connection was accepted
    /// from; `https` says whether it arrived over TLS.
    pub async fn handle(
        &self,
        mut request: Request<Body>,
        peer: SocketAddr,
        https: bool,
    ) -> Response<Body> {
        observe_peer(request.headers_mut(), peer, https);
        // The loopback compat endpoint is reachable only from gdaemon's own client, never
        // through either door, so it answers before claims, relays or the backend see it.
        if is_internal_compat_path(request.uri().path()) {
            return empty_not_found();
        }
        let (backend_state, table) = match &self.door {
            Door::Backend { state, table } => (state, table),
            #[cfg(unix)]
            Door::Node { node, ws_listener } => {
                if crate::nodes::internal_api::is_route(request.uri().path()) {
                    return crate::nodes::internal_api::not_found();
                }
                if request.method() == axum::http::Method::POST
                    && request.uri().path() == "/api/hooks/execute"
                {
                    return crate::nodes::hooks::ingress::execute(
                        node.clone(),
                        node.hook_ledger.clone(),
                        request,
                    )
                    .await;
                }
                if request.method() == axum::http::Method::POST
                    && request.uri().path() == "/api/runtime/handshake/challenge"
                {
                    request = match challenge::answer(&node.bootstrap_path, request).await {
                        Ok(request) => request,
                        Err(response) => return *response,
                    };
                }
                return if ws::is_upgrade(request.headers()) {
                    node.relay.splice(request, *ws_listener).await
                } else {
                    node.relay.forward(request).await
                };
            }
        };
        let mut state = backend_state.clone();
        let request = match claims::run_claims(table, &mut state, peer, request).await {
            claims::Flow::Answer(response) => return response,
            claims::Flow::Continue(request) => request,
        };
        if ws::is_upgrade(request.headers()) {
            ws::splice(&state, request).await
        } else if state.ws_listener {
            upgrade_required()
        } else {
            table.dispatch(&state, request).await
        }
    }
}

/// The Python backend's loopback-only compat endpoint prefix.
const INTERNAL_COMPAT_PREFIX: &str = "/api/internal/mcp-compat";

/// True for the compat prefix or any path under it, judged on the percent-decoded,
/// dot-segment-normalized path, so an encoded or `..` spelling cannot reach the backend.
fn is_internal_compat_path(path: &str) -> bool {
    let path = normalized_path(path);
    path.strip_prefix(INTERNAL_COMPAT_PREFIX.as_bytes())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
}

/// `path` with every `%XX` octet decoded once, empty segments dropped and `.` and `..`
/// segments removed (RFC 3986 section 5.2.4). Used only to classify a path.
fn normalized_path(path: &str) -> Vec<u8> {
    let raw = path.as_bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        let hex = |offset: usize| {
            raw.get(index + offset)
                .and_then(|byte| char::from(*byte).to_digit(16))
        };
        match (raw[index], hex(1), hex(2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push((high * 16 + low) as u8);
                index += 3;
            }
            (byte, _, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    let mut segments: Vec<&[u8]> = Vec::new();
    for segment in decoded.split(|byte| *byte == b'/') {
        match segment {
            b"" | b"." => {}
            b".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    let mut normalized = Vec::with_capacity(decoded.len());
    for segment in segments {
        normalized.push(b'/');
        normalized.extend_from_slice(segment);
    }
    normalized
}

fn empty_not_found() -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_FOUND;
    response
}

/// Browser WebSocket entry: `/ws` and anything under `/ws/`.
fn is_browser_ws(path: &str) -> bool {
    path == "/ws" || path.starts_with("/ws/")
}

/// The WebSocket listener serves upgrades only; a plain request names the upgrade it needs.
fn upgrade_required() -> Response<Body> {
    let mut response = Response::new(Body::from("WebSocket upgrade required"));
    *response.status_mut() = StatusCode::UPGRADE_REQUIRED;
    response
        .headers_mut()
        .insert(UPGRADE, HeaderValue::from_static("websocket"));
    response
}

/// The socket peer port gdaemon observed for a request. Set only by `observe_peer`.
pub const PEER_PORT_HEADER: &str = "x-gobby-peer-port";

/// Client-supplied forwarding headers. Each is dropped before any route or
/// splice sees the request, so the backend only learns the observed peer.
const FORWARDING_HEADERS: [&str; 6] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "x-real-ip",
    PEER_PORT_HEADER,
];

/// Replace every forwarding header with the transport's own view: the peer's
/// IP in `X-Forwarded-For` and the scheme in `X-Forwarded-Proto`. A client
/// `Connection` token naming a forwarding header, an identity header or the
/// front-door proof is dropped from it, in any letter case, or the downstream
/// hop-by-hop strip would delete the observed values and what authentication
/// writes. Client-supplied identity headers are dropped too, so only
/// authentication writes them; the front-door proof stays for the checks that run
/// before authentication, which removes a client's value.
fn observe_peer(headers: &mut HeaderMap, peer: SocketAddr, https: bool) {
    for name in FORWARDING_HEADERS {
        headers.remove(name);
    }
    gobby_core::family::strip_identity_entry_headers(headers);
    let nominations: Vec<String> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|token| {
            !token.is_empty()
                && !FORWARDING_HEADERS
                    .into_iter()
                    .chain(auth::authenticated_headers())
                    .chain(auth::INBOUND_STRIPPED_ONLY)
                    .any(|n| token.eq_ignore_ascii_case(n))
        })
        .map(str::to_owned)
        .collect();
    headers.remove(CONNECTION);
    if let Ok(value) = HeaderValue::try_from(nominations.join(", "))
        && !nominations.is_empty()
    {
        headers.insert(CONNECTION, value);
    }
    if let Ok(value) = HeaderValue::try_from(peer.ip().to_canonical().to_string()) {
        headers.insert(HeaderName::from_static("x-forwarded-for"), value);
    }
    let scheme = if https { "https" } else { "http" };
    headers.insert(
        HeaderName::from_static("x-forwarded-proto"),
        HeaderValue::from_static(scheme),
    );
    // The accepted socket's own port, which the backend cannot see behind uvicorn's proxy
    // rewrite. Trusted only with the front-door secret, which the backend verifies.
    headers.insert(
        HeaderName::from_static(PEER_PORT_HEADER),
        HeaderValue::from(peer.port()),
    );
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

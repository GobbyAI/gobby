//! `gdaemon serve` front door: owns the public ports and proxies to the Python
//! backend on `127.0.0.1:<port + 100>`.

pub mod admission;
pub mod auth;
pub mod browser_testing;
pub mod challenge;
#[cfg(unix)]
mod checkout_reads;
pub mod claims;
pub mod compare;
pub mod cors;
pub(crate) mod files_owner;
pub mod health;
pub mod hook_execution;
pub mod hook_runtime;
pub mod internal_call;
mod nodehub;
pub(crate) mod peer_identity;
pub mod pre_proof;
pub mod proxy;
pub mod registry;
pub mod relay;
pub mod request_path;
pub mod routes;
pub mod sessions;
pub mod surfaces;
#[cfg(any(unix, windows))]
pub mod terminal_api;
pub mod tls;
pub mod waivers;
pub mod worker_admission;
pub mod ws;

#[cfg(test)]
#[path = "worker_admission/tests.rs"]
mod worker_admission_tests;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{CONNECTION, HeaderName, HeaderValue, ORIGIN, UPGRADE};
use axum::http::{HeaderMap, Request, Response, StatusCode};
use gobby_core::family::FamilyContext;
#[cfg(any(unix, windows))]
use gobby_projects::files_owner::AttachmentRoute;

use health::BackendState;
use proxy::ProxyClient;
use routes::RouteTable;

use crate::websocket::broker::BroadcastBroker;
use crate::websocket::lifetime::changes_credentials;
use crate::websocket::transport::NativeWs;

/// Shared state for one listener: its backend target and the proxy client.
#[derive(Clone)]
pub struct FrontDoorState {
    pub native: crate::nodes::NativeRoutes,
    #[cfg(any(unix, windows))]
    pub runtime: Option<Arc<crate::state::RuntimeState>>,
    pub admission: Option<worker_admission::AdmissionHandle>,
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
    /// Who decides class B cookies at the native serving points.
    pub browser_testing: admission::browser::BrowserTesting,
    /// The CORS policy for preflights the front door owns and the responses it makes.
    pub cors: Arc<cors::CorsPolicy>,
    /// How long a body a handler dropped unread may take to arrive and be discarded before
    /// its connection closes.
    pub body_drain: std::time::Duration,
    /// The class A `gobby_session` verifier; without one a class A cookie is refused as a
    /// lookup that cannot be made.
    pub session_cookies: Option<Arc<admission::cookie::SessionCookieVerifier>>,
    /// The Gobby home holding the `break_glass` credential; without one break-glass never
    /// admits.
    pub credential_home: Option<Arc<std::path::Path>>,
    /// The hub state agent bearers are admitted against; without one, or without a
    /// credential home to read the signing key from, every agent bearer is refused.
    pub agent_authority: Option<Arc<dyn admission::agent::AgentAuthority>>,
}

impl FrontDoorState {
    pub fn new(
        target: SocketAddr,
        backend_state: BackendState,
        auth: Arc<auth::AuthState>,
    ) -> Self {
        Self {
            native: crate::nodes::NativeRoutes::default(),
            #[cfg(any(unix, windows))]
            runtime: None,
            admission: None,
            target,
            backend_state,
            client: proxy::client(),
            auth,
            compare_log: None,
            native_ws: NativeWs::new(BroadcastBroker::default(), String::new(), None, target),
            ws_listener: false,
            context: Arc::new(FamilyContext::unconfigured()),
            browser_testing: admission::browser::BrowserTesting::Python,
            cors: Arc::new(cors::CorsPolicy::default()),
            body_drain: crate::serve::drain::DEFAULT_BODY_DRAIN,
            session_cookies: None,
            credential_home: None,
            agent_authority: None,
        }
    }

    /// Sets who owns class B cookies, with the registry and liveness check the native owner
    /// decides them by. `new` keeps the compiled default, `BrowserTestingOwner::Python`;
    /// the native owner is a test-only configuration until the cutover that ends Python
    /// serving switches it.
    pub fn with_browser_testing(
        self,
        owner: admission::browser::BrowserTestingOwner,
        registry: Arc<admission::browser::BrowserTestingRegistry>,
        liveness: Arc<dyn admission::browser::CapabilityLiveness>,
    ) -> Self {
        use admission::browser::{BrowserTesting, BrowserTestingOwner};
        let browser_testing = match owner {
            BrowserTestingOwner::Python => BrowserTesting::Python,
            BrowserTestingOwner::Native => BrowserTesting::Native { registry, liveness },
        };
        Self {
            browser_testing,
            ..self
        }
    }

    /// Sets the CORS policy the front door answers preflights and decorates its own
    /// responses with. `new` keeps the policy of Python's default configuration.
    pub fn with_cors(self, policy: cors::CorsPolicy) -> Self {
        Self {
            cors: Arc::new(policy),
            ..self
        }
    }

    /// Sets the class A `gobby_session` verifier admission reads cookies through.
    pub fn with_session_cookies(
        self,
        verifier: Arc<admission::cookie::SessionCookieVerifier>,
    ) -> Self {
        Self {
            session_cookies: Some(verifier),
            ..self
        }
    }

    /// Sets the Gobby home whose `break_glass` credential admission compares the
    /// break-glass header against. Without one, break-glass never admits.
    pub fn with_credential_home(self, home: std::path::PathBuf) -> Self {
        Self {
            credential_home: Some(Arc::from(home)),
            ..self
        }
    }

    /// Sets the hub state agent bearers are admitted against: the liveness of the
    /// capability behind a token and the session references its identity headers name.
    /// The signing key is read from the credential home.
    pub fn with_agent_authority(
        self,
        authority: Arc<dyn admission::agent::AgentAuthority>,
    ) -> Self {
        Self {
            agent_authority: Some(authority),
            ..self
        }
    }

    /// The supervisor's current wait reason for the backend, reported beside its state when
    /// the supervisor is waiting. Read from the runtime so the listener state stays small.
    pub fn backend_wait(&self) -> Option<String> {
        #[cfg(any(unix, windows))]
        {
            self.runtime
                .as_ref()
                .and_then(|runtime| runtime.backend_wait.borrow().clone())
        }
        #[cfg(not(any(unix, windows)))]
        {
            None
        }
    }
}

impl FrontDoorState {
    async fn report_health(
        &self,
        response: Response<Body>,
        periodic: Option<&crate::periodic::owners::PeriodicHealth>,
    ) -> Response<Body> {
        health::with_admission_report(
            response,
            self.admission.as_ref(),
            self.context.degraded(),
            periodic,
        )
        .await
    }

    pub(crate) fn backend_unavailable(&self) -> Response<Body> {
        health::unavailable_with_admission(
            self.target,
            self.backend_state,
            self.backend_wait().as_deref(),
            self.admission
                .as_ref()
                .map(worker_admission::AdmissionHandle::snapshot),
        )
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
        state: Arc<FrontDoorState>,
        table: Arc<RouteTable>,
    },
    #[cfg(any(unix, windows))]
    Node {
        node: Arc<crate::state::NodeServices>,
        ws_listener: bool,
    },
}

impl FrontDoor {
    pub fn new(mut state: FrontDoorState, table: RouteTable) -> Self {
        state.native_ws = state.native_ws.with_terminal(table.terminal());
        Self {
            door: Door::Backend {
                state: Arc::new(state),
                table: Arc::new(table),
            },
        }
    }

    /// The bound on draining a body a handler dropped unread: the backend door's start
    /// epoch value, and the default on a node door.
    pub fn body_drain(&self) -> std::time::Duration {
        match &self.door {
            Door::Backend { state, .. } => state.body_drain,
            #[cfg(any(unix, windows))]
            Door::Node { .. } => crate::serve::drain::DEFAULT_BODY_DRAIN,
        }
    }

    #[cfg(any(unix, windows))]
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
        nodehub::remember_checkout_header(&mut request);
        observe_peer(request.headers_mut(), peer, https);
        // The loopback compat endpoint is reachable only from gdaemon's own client, never
        // through either door, so it answers before claims, relays or the backend see it.
        if is_internal_compat_path(request.uri().path()) {
            return empty_not_found();
        }
        let (backend_state, table) = match &self.door {
            Door::Backend { state, table } => (&**state, table),
            #[cfg(any(unix, windows))]
            Door::Node { node, ws_listener } => {
                // The node's own arms read the decoded path; the relay keeps the raw one.
                let decoded = request_path::DecodedPath::decode(request.uri().path());
                let path = decoded.as_str();
                let post = request.method() == axum::http::Method::POST;
                let internal = crate::nodes::internal_api::is_route(path);
                // The node answers hub-only admission and checkout registration locally.
                let hub_only = path == gobby_core::admission::NODE_ADMISSION_PATH
                    || nodehub::is_checkout(request.method(), path);
                let hook = post && path == "/api/hooks/execute";
                let challenge = post && path == "/api/runtime/handshake/challenge";
                if !decoded.round_trips() && (internal || hub_only || hook || challenge) {
                    return request_path::refused();
                }
                if internal || hub_only {
                    return crate::nodes::internal_api::not_found();
                }
                if hook {
                    // The ingress forwards to the hub's own hook route, so it sends the
                    // decoded path.
                    return crate::nodes::hooks::ingress::execute(
                        node.clone(),
                        node.hook_ledger.clone(),
                        request_path::for_native(request),
                    )
                    .await;
                }
                if challenge {
                    request = match challenge::answer(&node.bootstrap_path, request).await {
                        Ok(request) => request,
                        Err(response) => return *response,
                    };
                }
                // This startup flag records that the Projects family was selected Native.
                #[cfg(unix)]
                if node.serves_attachments
                    && request.method() == axum::http::Method::GET
                    && !ws::is_upgrade(request.headers())
                    && let Some(operation) = gobby_projects::node_admission::checkout_read(path)
                {
                    if !decoded.round_trips() {
                        return request_path::refused();
                    }
                    return checkout_reads::serve(
                        node.clone(),
                        operation,
                        request_path::for_native(request),
                    )
                    .await;
                }
                return if ws::is_upgrade(request.headers()) {
                    node.relay.splice(request, *ws_listener).await
                } else if node.serves_chat_history
                    && decoded.round_trips()
                    && let Some(delete) = gobby_chat::CHAT.node_history_delete(peer.ip(), &request)
                    && let Some(owner) =
                        files_owner::VerifiedHistoryOwner::verify(&node.relay, request.headers())
                            .await
                {
                    delete.forward(&owner).await
                } else if node.serves_attachments
                    && let Some(route) = AttachmentRoute::of(request.method(), path)
                {
                    gobby_projects::files_owner::relay(&node.relay, route, request).await
                } else {
                    node.relay.forward(request).await
                };
            }
        };
        request
            .extensions_mut()
            .insert(browser_testing::ObservedPeer(peer));
        let upgrade = ws::is_upgrade(request.headers());
        let origin = request.headers().get(ORIGIN).cloned();
        // Every match below reads the path as Python decodes it. One that does not decode
        // unambiguously is refused where a native claim or route would take it.
        let mut refused = false;
        if request.uri().path().contains('%') {
            let decoded = request_path::DecodedPath::decode(request.uri().path());
            refused = !decoded.round_trips()
                && table.native_path(backend_state, request.method(), decoded.as_str(), upgrade);
            request.extensions_mut().insert(decoded);
        }
        // A preflight is decided before the claim phases and authentication, as Python's
        // outermost CORS layer decides it. One a native family owns is answered here, also
        // before the refusal gate, and so is every plain preflight in the no-worker form,
        // which has no Python to answer it. Any other is forwarded to Python
        // unauthenticated, but still meets the refusal gate's 503 and the upgrade-only
        // listener's 426.
        let preflight = cors::is_preflight(request.method(), request.headers());
        let no_worker = !backend_state.client.forwards() && !upgrade && !backend_state.ws_listener;
        if !refused
            && preflight
            && (no_worker
                || table.preflight_owned(
                    backend_state,
                    cors::requested_method(request.headers()).as_ref(),
                    &request_path::of(&request),
                    upgrade,
                ))
        {
            return backend_state.cors.preflight(request.headers());
        }
        let mut response = if refused {
            request_path::refused()
        } else if preflight && !upgrade {
            claims::forward_preflight(backend_state, request).await
        } else {
            let credentials = changes_credentials(request.method(), &request_path::of(&request));
            // The request keeps the serve pool's write fence as it stands now, so a lease
            // reacquired while it runs never lends it the new epoch.
            let served = serve_backend(backend_state, table, peer, request);
            let response = match backend_state.context.serve_pool() {
                Some(pool) => pool.capture_fence().scope(served).await,
                None => served.await,
            };
            // Answered here or by Python, the change is made: open sockets prove theirs now.
            if credentials && response.status().is_success() {
                backend_state.native_ws.recheck_credentials();
            }
            response
        };
        // CORS skips WebSocket upgrades, as Starlette's does.
        if !upgrade && response.extensions().get::<proxy::FromBackend>().is_none() {
            backend_state.cors.decorate(origin.as_ref(), &mut response);
        }
        response
    }
}

/// Runs the claim phases for one backend-door request, then splices an upgrade, answers
/// the upgrade-only listener's plain request, or dispatches through the routing table.
async fn serve_backend(
    backend_state: &FrontDoorState,
    table: &RouteTable,
    peer: SocketAddr,
    mut request: Request<Body>,
) -> Response<Body> {
    if let Some(response) = table.hook_shutdown_refusal(backend_state, &request) {
        return response;
    }
    crate::mcp::tool_discovery::mark_gateway_request(table, &backend_state.context, &mut request);
    let mut state = backend_state.clone();
    let health_path = !state.ws_listener
        && !ws::is_upgrade(request.headers())
        && request.method() == axum::http::Method::GET
        && request_path::of(&request) == "/api/health";
    let periodic = health_path
        .then(|| {
            state
                .context
                .extension::<crate::periodic::owners::PeriodicHealth>()
        })
        .flatten();
    let health_request = health_path && (state.admission.is_some() || periodic.is_some());
    if health_request {
        request
            .headers_mut()
            .remove(axum::http::header::ACCEPT_ENCODING);
    }
    let mut request = match claims::run_claims(table, &mut state, peer, request).await {
        claims::Flow::Answer(response) if health_request => {
            return state.report_health(response, periodic.as_deref()).await;
        }
        claims::Flow::Answer(response) => return response,
        claims::Flow::Continue(request) => request,
    };
    // An upgrade no claim answered splices to the worker; with no worker it answers 404.
    // A worker may serve an upgrade request it does not upgrade as a plain one, so the
    // forward screen holds here too.
    if ws::is_upgrade(request.headers()) {
        table.mark_screen(&mut request);
        if let Some(refusal) = routes::screen_refusal(&mut request).await {
            refusal
        } else if state.client.forwards() {
            ws::splice(&state, request).await
        } else {
            health::not_found(&request)
        }
    } else if state.ws_listener {
        upgrade_required()
    } else if health_request {
        let response = table.dispatch(&state, request).await;
        state.report_health(response, periodic.as_deref()).await
    } else {
        table.dispatch(&state, request).await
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

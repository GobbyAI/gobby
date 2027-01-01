//! The routing table: which route families gdaemon serves natively, which it proxies,
//! and which it compares.
//!
//! A [`RouteFamily`] claims path prefixes and supplies an `axum::Router` over the
//! shared [`FrontDoorState`]. Families are composed statically in [`FAMILIES`]; the
//! bootstrap `front_door.routes` map picks a [`RouteBackend`] per family, read once at
//! start, and a family absent from it takes its `default_backend`. Paths no family
//! claims, requests a family's `claims` declines, and every upgrade stay on the hyper
//! proxy in the worker form; the no-worker form answers them Python's 404.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use axum::response::IntoResponse;
use axum::{Json, Router};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::websocket::WsFamilyPorts;
use gobby_core::route_family::{Credential, ForwardScreen, Gate, PathMatch, RouteClaim};
use gobby_terminals::family::{RouteLatch, RouteModeError, WsRoutes};
use gobby_terminals::ws::{TerminalHandle, TerminalWs};
use serde_json::json;
use tower_service::Service;

use crate::websocket::registry::WsRegistry;

use super::FrontDoorState;
use super::browser_testing::{self, Step};
use super::proxy;
use super::registry::surfaces;
use super::{admission, claims, cors, request_path};

mod compare_leg;

use compare_leg::compare;

pub use gobby_core::route_family::RouteFamily;

pub use super::registry::FAMILIES;

mod terminal_inventory;

/// The lifecycle is native; terminal upgrades retain the existing proxy transport.
pub(super) struct TerminalFamily;

impl RouteFamily<FrontDoorState> for TerminalFamily {
    fn name(&self) -> &'static str {
        "terminal_ws"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/terminals"]
    }
    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }
    fn router(&self) -> Router<FrontDoorState> {
        terminal_inventory::router()
    }
    fn claims(&self, parts: &Parts) -> bool {
        let path = parts.uri.path();
        match path {
            "/api/terminals" => parts.method == Method::GET,
            terminal_inventory::RESET_WAKES_PATH => parts.method == Method::POST,
            _ => {
                matches!(parts.method, Method::GET | Method::PATCH)
                    && path
                        .strip_prefix("/api/terminals/")
                        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
            }
        }
    }
    fn websocket(&self, state: &FrontDoorState) -> WsFamilyPorts {
        TerminalWs::ports(Arc::clone(&state.context))
    }
}

/// The terminal route mode bootstrap selects, latched once per process. Native is
/// refused until this family claims the terminal WS routes.
pub fn terminal_route_latch(
    routes: &BTreeMap<String, RouteBackend>,
) -> Result<RouteLatch, RouteModeError> {
    let ws = if TerminalFamily.prefixes().is_empty() {
        WsRoutes::Unregistered
    } else {
        WsRoutes::Registered
    };
    RouteLatch::new(terminal_host_route(routes), ws)
}

pub(crate) fn terminal_host_route(routes: &BTreeMap<String, RouteBackend>) -> RouteBackend {
    host_route_for_family(routes, &TerminalFamily)
}

fn host_route_for_family(
    routes: &BTreeMap<String, RouteBackend>,
    family: &dyn RouteFamily<FrontDoorState>,
) -> RouteBackend {
    // Activating the front door must not transfer ownership of the terminal host.
    routes
        .get(family.name())
        .copied()
        .unwrap_or(RouteBackend::Proxy)
}

/// A claim row together with the family that declared it.
type ClaimRow = (
    &'static dyn RouteFamily<FrontDoorState>,
    &'static RouteClaim,
);

struct Entry {
    family: &'static dyn RouteFamily<FrontDoorState>,
    backend: RouteBackend,
    router: Router,
}

impl Entry {
    fn new(
        family: &'static dyn RouteFamily<FrontDoorState>,
        backend: RouteBackend,
        state: &FrontDoorState,
    ) -> Self {
        Self {
            family,
            backend,
            router: family
                .router()
                .fallback(proxy_fallback)
                .with_state(state.clone()),
        }
    }
}

/// Exact rows beat template rows, which beat segment rows, which beat raw prefixes, which
/// beat rows that match every path.
fn specificity(path: PathMatch) -> u8 {
    match path {
        PathMatch::Exact(_) => 4,
        PathMatch::Template(_) => 3,
        PathMatch::Segment(_) => 2,
        PathMatch::RawPrefix(_) => 1,
        PathMatch::Any | PathMatch::AnyExcept(_) => 0,
    }
}

/// The routing table for one listener.
pub struct RouteTable {
    entries: Vec<Entry>,
    websocket: Arc<WsRegistry>,
    terminal: Option<Arc<TerminalHandle>>,
}

impl RouteTable {
    /// The lease slot whose stamp Python's terminal events take, while Python owns the host.
    pub(super) fn terminal(&self) -> Option<Arc<TerminalHandle>> {
        self.terminal.clone()
    }

    /// WebSocket ports for the selected family entries.
    pub fn websocket(&self) -> &Arc<WsRegistry> {
        &self.websocket
    }

    pub fn new(
        families: &[&'static dyn RouteFamily<FrontDoorState>],
        routes: &BTreeMap<String, RouteBackend>,
        state: &FrontDoorState,
    ) -> Self {
        let selected = families.iter().map(|&family| {
            let backend = routes
                .get(family.name())
                .copied()
                .unwrap_or_else(|| family.default_backend());
            Entry::new(family, backend, state)
        });
        // The surfaces are pinned Native: no routes-map value changes their answers.
        let native_surfaces = surfaces()
            .into_iter()
            .map(|family| Entry::new(family, RouteBackend::Native, state));
        let entries: Vec<_> = selected.chain(native_surfaces).collect();
        let websocket = Arc::new(WsRegistry::new(
            entries
                .iter()
                .filter(|entry| entry.backend == RouteBackend::Native)
                .map(|entry| (entry.family.name(), entry.family.websocket(state))),
        ));
        // No lease is bound here once gdaemon owns the host itself.
        let terminal = (terminal_host_route(routes) == RouteBackend::Proxy
            && entries.iter().any(|entry| {
                entry.backend == RouteBackend::Native
                    && entry.family.name() == gobby_terminals::FAMILY_NAME
            }))
        .then(|| state.context.extension::<TerminalHandle>())
        .flatten();
        Self {
            entries,
            websocket,
            terminal,
        }
    }

    /// Answer live Native hook requests during a committed admission gap, before auth.
    pub(super) fn hook_shutdown_refusal(
        &self,
        state: &FrontDoorState,
        request: &Request,
    ) -> Option<Response<Body>> {
        (!state.ws_listener
            && super::worker_admission::hook_shutdown_gap(
                state.admission.as_ref(),
                request.method(),
                request.uri().path(),
                request.headers(),
            )
            && self.lookup(request.uri().path()).is_some_and(|entry| {
                entry.backend == RouteBackend::Native
                    && entry.family.name() == gobby_ingress::family::HOOKS_FAMILY
            }))
        .then(crate::admin_lifecycle::bodies::shutdown_in_progress)
    }

    /// Serve one non-upgrade request.
    pub async fn dispatch(&self, state: &FrontDoorState, mut request: Request) -> Response<Body> {
        self.mark_screen(&mut request);
        let entry = self.lookup(&request_path::of(&request));
        // A preflight the front door did not answer itself is Python's to answer, never
        // the native router's or the class B decision's. The door forwards those before
        // dispatch, and this keeps the rule for any other caller of `dispatch`.
        if entry.is_none_or(|entry| entry.backend != RouteBackend::Compare)
            && cors::is_preflight(request.method(), request.headers())
        {
            return proxy::forward(state, request).await;
        }
        // The class B step runs before any forward, so under the native owner a failing
        // candidate is refused even where no entry, or a Proxy entry, would proxy it.
        // Under the Python owner the step declines a candidate it does not refuse itself,
        // and a declined one is forwarded.
        let mut request = match browser_testing::step(state, request).await {
            Step::Proceed(request) => request,
            Step::Decline(request) => return unclaimed(state, request, false).await,
            Step::Answer(response) => return response,
        };
        let Some(entry) = entry.filter(|entry| entry.backend != RouteBackend::Proxy) else {
            return unclaimed(state, request, entry.is_some()).await;
        };
        if let Some(refusal) = self.hook_shutdown_refusal(state, &request) {
            return refusal;
        }
        let Ok(open) = super::worker_admission::hooks_admission(
            state,
            entry.family.name(),
            request.method(),
            request.uri().path(),
            request.headers(),
        ) else {
            return state.backend_unavailable();
        };
        if entry.backend == RouteBackend::Native
            && let Some(open) = open
        {
            request.extensions_mut().insert(open);
        }
        // The family reads the admission in `claims()`. A claimed refusal is answered and
        // the handler never runs; a request the family does not claim reaches the proxy
        // unchanged, since the proxy forwards no extension. The family and its router see
        // the decoded path; a forward from either sends the raw target. A confined caller
        // the family's browser scope does not serve on this route is refused like any
        // other refused admission.
        let native_runtime =
            entry.backend == RouteBackend::Native && entry.family.name() == "runtime";
        let config_patch = native_runtime
            && request.method() == Method::PATCH
            && request.uri().path() == gobby_runtime::PUBLIC_CONFIG_VALUES_PATH;
        let mut request = request_path::for_native(request);
        if config_patch {
            request
                .extensions_mut()
                .insert(gobby_runtime::NativeConfigPatch);
        }
        let refusal = match admission::attach(state, &mut request).await {
            None => admission::scope_refusal(
                entry.family.browser_scope(),
                request.method(),
                &request_path::of(&request),
                request.extensions(),
            ),
            refusal => refusal,
        };
        if refusal.is_none()
            && entry.backend == RouteBackend::Native
            && entry.family.name() == gobby_ingress::family::HOOKS_FAMILY
            && request.method() == Method::POST
            && request.uri().path() == "/api/hooks/execute"
        {
            use crate::hold_open_interactions::IngressAuthority;
            use gobby_ingress::adapter_execution::InteractionAuthority;

            let authority = match &state.admission {
                Some(handle) => Some(IngressAuthority::Worker(
                    super::worker_admission::LegFence::capture(handle),
                )),
                None if !state.client.forwards() => {
                    gobby_core::postgres_pool::FenceCapture::current().map(IngressAuthority::Native)
                }
                None => None,
            };
            request.extensions_mut().remove::<InteractionAuthority>();
            if let Some(authority) = authority {
                request
                    .extensions_mut()
                    .insert(InteractionAuthority::new(authority));
            }
        }
        let (parts, body) = request.into_parts();
        // Compare can claim an admitted operator after decoding the path. Native PATCH
        // requires the exact raw route, so an alias keeps its existing fallback.
        let native_patch_alias = native_runtime
            && !config_patch
            && parts.method == Method::PATCH
            && parts.uri.path() == gobby_runtime::PUBLIC_CONFIG_VALUES_PATH;
        let claimed = !native_patch_alias && entry.family.claims(&parts);
        let request = Request::from_parts(parts, body);
        match (entry.backend, claimed, refusal) {
            (RouteBackend::Native, true, Some(refusal)) => refusal.into_response(),
            (RouteBackend::Native, true, None) => call(&entry.router, request).await,
            (RouteBackend::Native, false, Some(refusal)) if config_patch => refusal.into_response(),
            (RouteBackend::Compare, true, refusal) => {
                let mut request = request;
                match screen_refusal(&mut request).await {
                    Some(answer) => answer,
                    None => compare(entry, state, request, refusal).await,
                }
            }
            _ => unclaimed(state, request, false).await,
        }
    }

    /// The family whose claim row answers this request, if any. Only Native entries are
    /// consulted, and fallback families yield to a route-table entry. The most specific
    /// matching row wins, then the lower `start_rank`, then the earlier entry.
    pub fn claim_owner(&self, method: &Method, path: &str, upgrade: bool) -> Option<&'static str> {
        self.best_claim(self.lookup(path).is_some(), |_, claim| {
            claim.matches(method, path, upgrade)
        })
        .map(|(family, _)| family.name())
    }

    /// The family and row that answer this request in one claim phase, if any. A row
    /// qualifies when its gate and credential are the phase's, it matches the request,
    /// and its family's `claim_enabled` holds for `state`. Among Native families, a
    /// fallback family yields to any route-table entry for the path. The most specific
    /// qualifying row wins, with ties in start order.
    pub fn claimant(
        &self,
        state: &FrontDoorState,
        method: &Method,
        path: &str,
        upgrade: bool,
        gate: Gate,
        credential: Credential,
    ) -> Option<ClaimRow> {
        self.claimant_for_phase(
            state,
            method,
            path,
            upgrade,
            (gate, credential),
            self.lookup(path).is_some(),
        )
    }

    fn claimant_for_phase(
        &self,
        state: &FrontDoorState,
        method: &Method,
        path: &str,
        upgrade: bool,
        (gate, credential): (Gate, Credential),
        has_entry: bool,
    ) -> Option<ClaimRow> {
        self.best_claim(has_entry, |family, claim| {
            claim.gate == gate
                && claim.credential == credential
                && claim.matches(method, path, upgrade)
                && family.claim_enabled(state)
        })
    }

    /// Whether the front door answers a CORS preflight for `method` on `path` itself: a
    /// winning claim family owns the preflight in a claim phase, or the path's Native or
    /// Compare route-table family owns it. A fallback family yields to any route-table
    /// entry for the path.
    ///
    /// With an unparseable requested method (`None`), only a row that matches every method
    /// can win. If its family declines or no row wins, Python answers the preflight.
    pub fn preflight_owned(
        &self,
        state: &FrontDoorState,
        method: Option<&Method>,
        path: &str,
        upgrade: bool,
    ) -> bool {
        let entry = self.lookup(path);
        let has_entry = entry.is_some();
        let Some(method) = method else {
            // The row names no method, so the method `matches` is given is never compared.
            return self
                .best_claim(has_entry, |family, claim| {
                    claim.method.is_none()
                        && claim.matches(&Method::OPTIONS, path, upgrade)
                        && family.claim_enabled(state)
                })
                .is_some_and(|(family, _)| family.claim_preflight(state, None, path));
        };
        claims::PHASES.into_iter().any(|phase| {
            self.claimant_for_phase(state, method, path, upgrade, phase, has_entry)
                .is_some_and(|(family, _)| family.claim_preflight(state, Some(method), path))
        }) || entry.is_some_and(|entry| {
            entry.backend != RouteBackend::Proxy && entry.family.preflight_owned(method, path)
        })
    }

    /// Whether a native serving point would take this request: a claim row of any phase
    /// that names a path and does not yield to a route-table entry, or a Native entry.
    /// A path that does not decode unambiguously is refused there rather than served
    /// on a guess.
    pub fn native_path(
        &self,
        state: &FrontDoorState,
        method: &Method,
        path: &str,
        upgrade: bool,
    ) -> bool {
        let entry = self.lookup(path);
        self.best_claim(entry.is_some(), |family, claim| {
            claim.path.names_path()
                && claim.matches(method, path, upgrade)
                && family.claim_enabled(state)
        })
        .is_some()
            || entry.is_some_and(|entry| entry.backend == RouteBackend::Native)
    }

    /// The most specific row that `accepts`, among Native entries. At equal specificity
    /// the lower `start_rank` wins, and an equal rank keeps the earlier entry, so ties go
    /// to start order.
    fn best_claim(
        &self,
        has_entry: bool,
        accepts: impl Fn(&'static dyn RouteFamily<FrontDoorState>, &RouteClaim) -> bool,
    ) -> Option<ClaimRow> {
        let mut best: Option<((u8, Reverse<u8>), ClaimRow)> = None;
        for entry in self
            .entries
            .iter()
            .filter(|entry| entry.backend == RouteBackend::Native)
        {
            let family = entry.family;
            if has_entry && family.claims_yield_to_route_table() {
                continue;
            }
            for claim in family.route_claims() {
                if !accepts(family, claim) {
                    continue;
                }
                let key = (specificity(claim.path), Reverse(family.start_rank()));
                if best.is_none_or(|(best_key, _)| key > best_key) {
                    best = Some((key, (family, claim)));
                }
            }
        }
        best.map(|(_, row)| row)
    }

    /// The longest claimed prefix wins.
    fn lookup(&self, path: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .filter_map(|entry| {
                entry
                    .family
                    .prefixes()
                    .iter()
                    .filter(|prefix| claims(prefix, path))
                    .map(|prefix| prefix.len())
                    .max()
                    .map(|len| (len, entry))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, entry)| entry)
    }

    /// Marks `request` with the forward screen of the family that owns its decoded path,
    /// whatever that family's backend, so every later forward checks it.
    pub fn mark_screen(&self, request: &mut Request) {
        let screen = {
            let path = request_path::of(request);
            self.lookup(&path)
                .and_then(|entry| entry.family.forward_screen(request.method(), &path))
        };
        if let Some(screen) = screen {
            request.extensions_mut().insert(Screen(screen));
        }
    }
}

/// The bound on a body read to screen it: axum's default extractor limit, which the native
/// handlers apply.
const SCREEN_LIMIT: usize = 2 * 1024 * 1024;

/// The family's check a marked request passes before any forward.
#[derive(Clone, Copy)]
struct Screen(ForwardScreen);

/// The answer to a marked request that must not be forwarded: the screen's refusal, or a
/// fixed 413 for a body over [`SCREEN_LIMIT`] or one whose read fails or runs out of time,
/// since it cannot be inspected. The body read is restored in place, so a request that passes
/// is forwarded with every byte.
pub async fn screen_refusal(request: &mut Request) -> Option<Response<Body>> {
    let Screen(screen) = *request.extensions().get::<Screen>()?;
    match admission::signed_body::read_bounded(request.body_mut(), SCREEN_LIMIT).await {
        Some(bytes) => screen(&bytes),
        None => Some(
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"detail": "Request body too large"})),
            )
                .into_response(),
        ),
    }
}

/// Names in `routes` that ask for a native or compare backend gdaemon does not
/// implement; those requests are proxied. The parser accepts unknown names because
/// Stage 2 leaves introduce families.
pub fn unimplemented_families(
    families: &[&dyn RouteFamily<FrontDoorState>],
    routes: &BTreeMap<String, RouteBackend>,
) -> Vec<String> {
    routes
        .iter()
        .filter(|(name, backend)| {
            **backend != RouteBackend::Proxy && !families.iter().any(|f| f.name() == *name)
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn claims(prefix: &str, path: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

async fn proxy_fallback(State(state): State<FrontDoorState>, request: Request) -> Response<Body> {
    unclaimed(&state, request, false).await
}

/// A request no route claims, or one a Proxy row claims (`matched`): the worker form proxies it.
/// The no-worker form first refuses a presented credential admission refuses, as Python's
/// middleware does before routing, then answers Python's 404, or the forward's 503 if `matched`.
async fn unclaimed(state: &FrontDoorState, mut request: Request, matched: bool) -> Response<Body> {
    if request
        .extensions()
        .get::<gobby_runtime::NativeConfigPatch>()
        .is_some()
    {
        return gobby_core::admission::Refusal::new(
            axum::http::StatusCode::FORBIDDEN,
            Some("route_not_permitted"),
        )
        .into_response();
    }
    if let Some(refusal) = screen_refusal(&mut request).await {
        return refusal;
    }
    if state.client.forwards() {
        proxy::forward(state, request).await
    } else if let Some(refusal) = admission::presented_refusal(state, &mut request).await {
        refusal.into_response()
    } else if matched {
        proxy::forward(state, request).await
    } else {
        super::health::not_found(&request)
    }
}

async fn call(router: &Router, request: Request) -> Response<Body> {
    let result: Result<Response<Body>, Infallible> = router.clone().call(request).await;
    match result {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::http::{HeaderValue, StatusCode};
    use http_body_util::BodyExt;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    use super::*;
    use crate::front_door::health::{BackendState, SERVED_BY_HEADER};

    const PYTHON_HEALTH: &str = r#"{"status":"healthy","from":"python"}"#;

    /// A backend that answers every request with Python's health body and counts hits.
    async fn python_stub() -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
        let addr = listener.local_addr().expect("stub addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let counter = counter.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |_request| {
                        counter.fetch_add(1, Ordering::SeqCst);
                        async { Ok::<_, Infallible>(Response::new(Body::from(PYTHON_HEALTH))) }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (addr, hits)
    }

    fn table(backend: RouteBackend, state: &FrontDoorState) -> RouteTable {
        let routes = BTreeMap::from([("health".to_owned(), backend)]);
        RouteTable::new(FAMILIES, &routes, state)
    }

    async fn get(table: &RouteTable, state: &FrontDoorState, path: &str) -> Response<Body> {
        let request = Request::get(path).body(Body::empty()).expect("request");
        table.dispatch(state, request).await
    }

    async fn body_text(response: Response<Body>) -> String {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        String::from_utf8(bytes.to_vec()).expect("utf8")
    }

    #[tokio::test]
    async fn health_family_honors_proxy_native_and_compare() {
        let (addr, hits) = python_stub().await;
        let state = FrontDoorState::new(
            addr,
            BackendState::Down,
            Arc::new(
                super::super::auth::AuthState::new("test-secret".into(), None, Default::default())
                    .expect("auth"),
            ),
        );

        let proxied = get(&table(RouteBackend::Proxy, &state), &state, "/api/health").await;
        assert_eq!(proxied.headers().get(SERVED_BY_HEADER), None);
        assert_eq!(body_text(proxied).await, PYTHON_HEALTH);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let native = get(&table(RouteBackend::Native, &state), &state, "/api/health").await;
        assert_eq!(
            native.headers().get(SERVED_BY_HEADER),
            Some(&HeaderValue::from_static("gdaemon"))
        );
        assert_eq!(body_text(native).await, PYTHON_HEALTH);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // Compare runs the native handler and the proxy, and returns the proxied leg.
        let compared = get(&table(RouteBackend::Compare, &state), &state, "/api/health").await;
        assert_eq!(compared.headers().get(SERVED_BY_HEADER), None);
        assert_eq!(body_text(compared).await, PYTHON_HEALTH);
        assert_eq!(hits.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn native_health_returns_typed_503_while_backend_refuses() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let refused = listener.local_addr().expect("addr");
        drop(listener);
        let state = FrontDoorState::new(
            refused,
            BackendState::Down,
            Arc::new(
                super::super::auth::AuthState::new("test-secret".into(), None, Default::default())
                    .expect("auth"),
            ),
        );

        let response = get(&table(RouteBackend::Native, &state), &state, "/api/health").await;

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get("retry-after").unwrap(), "1");
        let body: serde_json::Value =
            serde_json::from_str(&body_text(response).await).expect("json body");
        assert_eq!(body["backend"]["state"], "down");
        assert_eq!(body["backend"]["target"], refused.to_string());
    }

    #[tokio::test]
    async fn unclaimed_methods_and_paths_under_a_native_family_are_proxied() {
        let (addr, hits) = python_stub().await;
        let state = FrontDoorState::new(
            addr,
            BackendState::Down,
            Arc::new(
                super::super::auth::AuthState::new("test-secret".into(), None, Default::default())
                    .expect("auth"),
            ),
        );
        let table = table(RouteBackend::Native, &state);

        let deeper = get(&table, &state, "/api/health/details").await;
        assert_eq!(deeper.headers().get(SERVED_BY_HEADER), None);
        let other = get(&table, &state, "/api/healthz").await;
        assert_eq!(other.headers().get(SERVED_BY_HEADER), None);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn prefixes_match_whole_segments() {
        assert!(claims("/api/health", "/api/health"));
        assert!(claims("/api/health", "/api/health/deep"));
        assert!(!claims("/api/health", "/api/healthz"));
    }

    #[test]
    fn terminal_host_default_is_independent_of_native_front_door() {
        let family = NativeByDefaultFamily;
        let routes = BTreeMap::new();
        assert_eq!(family.default_backend(), RouteBackend::Native);
        assert_eq!(host_route_for_family(&routes, &family), RouteBackend::Proxy);

        for explicit in [
            RouteBackend::Proxy,
            RouteBackend::Compare,
            RouteBackend::Native,
        ] {
            let routes = BTreeMap::from([(family.name().to_owned(), explicit)]);
            assert_eq!(host_route_for_family(&routes, &family), explicit);
        }
    }

    #[test]
    fn terminal_ws_defaults_to_native_with_a_proxy_host() -> Result<(), RouteModeError> {
        let routes = BTreeMap::new();
        assert_eq!(terminal_host_route(&routes), RouteBackend::Proxy);
        assert_eq!(
            terminal_route_latch(&routes)?.mode(),
            gobby_terminals::family::SupervisorMode::Observer
        );
        assert_eq!(TerminalFamily.default_backend(), RouteBackend::Native);
        Ok(())
    }

    #[test]
    fn reports_native_routes_for_families_gdaemon_lacks() {
        let routes = BTreeMap::from([
            ("health".to_owned(), RouteBackend::Native),
            ("unregistered_fixture".to_owned(), RouteBackend::Compare),
            ("terminal_ws".to_owned(), RouteBackend::Proxy),
        ]);
        assert_eq!(
            unimplemented_families(FAMILIES, &routes),
            vec!["unregistered_fixture"]
        );
    }

    fn state_for(addr: SocketAddr) -> FrontDoorState {
        FrontDoorState::new(
            addr,
            BackendState::Down,
            Arc::new(
                super::super::auth::AuthState::new("test-secret".into(), None, Default::default())
                    .expect("auth"),
            ),
        )
    }

    /// Serves `/claimed` natively, but claims only requests that carry `x-claim`. The
    /// fixture paths are outside the protected prefixes, so a request with no credential
    /// is admitted as unauthenticated and the native handler answers it.
    struct HeaderClaimFamily;

    static HEADER_CLAIM_NATIVE_HITS: AtomicUsize = AtomicUsize::new(0);

    impl RouteFamily<FrontDoorState> for HeaderClaimFamily {
        fn name(&self) -> &'static str {
            "header_claim"
        }
        fn prefixes(&self) -> &'static [&'static str] {
            &["/claimed"]
        }
        fn router(&self) -> Router<FrontDoorState> {
            Router::new().route(
                "/claimed",
                axum::routing::get(|| async {
                    HEADER_CLAIM_NATIVE_HITS.fetch_add(1, Ordering::SeqCst);
                    ([(SERVED_BY_HEADER, "gdaemon")], "native")
                }),
            )
        }
        fn claims(&self, parts: &axum::http::request::Parts) -> bool {
            parts.headers.contains_key("x-claim")
        }
    }

    /// Native unless `front_door.routes` names it.
    struct NativeByDefaultFamily;

    impl RouteFamily<FrontDoorState> for NativeByDefaultFamily {
        fn name(&self) -> &'static str {
            "native_by_default"
        }
        fn prefixes(&self) -> &'static [&'static str] {
            &["/defaulted"]
        }
        fn router(&self) -> Router<FrontDoorState> {
            Router::new().route(
                "/defaulted",
                axum::routing::get(|| async { ([(SERVED_BY_HEADER, "gdaemon")], "native") }),
            )
        }
        fn default_backend(&self) -> RouteBackend {
            RouteBackend::Native
        }
    }

    #[tokio::test]
    async fn unclaimed_requests_are_proxied_under_every_backend() {
        let (addr, hits) = python_stub().await;
        let state = state_for(addr);
        let families: &[&'static dyn RouteFamily<FrontDoorState>] = &[&HeaderClaimFamily];

        for backend in [
            RouteBackend::Proxy,
            RouteBackend::Native,
            RouteBackend::Compare,
        ] {
            let routes = BTreeMap::from([("header_claim".to_owned(), backend)]);
            let table = RouteTable::new(families, &routes, &state);
            let before = hits.load(Ordering::SeqCst);

            let unclaimed = get(&table, &state, "/claimed").await;

            assert_eq!(
                unclaimed.headers().get(SERVED_BY_HEADER),
                None,
                "{backend:?}"
            );
            assert_eq!(body_text(unclaimed).await, PYTHON_HEALTH, "{backend:?}");
            assert_eq!(hits.load(Ordering::SeqCst), before + 1, "{backend:?}");
        }
        assert_eq!(HEADER_CLAIM_NATIVE_HITS.load(Ordering::SeqCst), 0);

        // The same family serves the requests it does claim.
        let routes = BTreeMap::from([("header_claim".to_owned(), RouteBackend::Native)]);
        let table = RouteTable::new(families, &routes, &state);
        let request = Request::get("/claimed")
            .header("x-claim", "1")
            .body(Body::empty())
            .expect("request");
        let claimed = table.dispatch(&state, request).await;
        assert_eq!(
            claimed.headers().get(SERVED_BY_HEADER),
            Some(&HeaderValue::from_static("gdaemon"))
        );
        assert_eq!(HEADER_CLAIM_NATIVE_HITS.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn absent_route_takes_the_family_default() {
        let (addr, hits) = python_stub().await;
        let state = state_for(addr);
        let families: &[&'static dyn RouteFamily<FrontDoorState>] = &[&NativeByDefaultFamily];

        let absent = RouteTable::new(families, &BTreeMap::new(), &state);
        let defaulted = get(&absent, &state, "/defaulted").await;
        assert_eq!(
            defaulted.headers().get(SERVED_BY_HEADER),
            Some(&HeaderValue::from_static("gdaemon"))
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let routes = BTreeMap::from([("native_by_default".to_owned(), RouteBackend::Proxy)]);
        let overridden = RouteTable::new(families, &routes, &state);
        let proxied = get(&overridden, &state, "/defaulted").await;
        assert_eq!(proxied.headers().get(SERVED_BY_HEADER), None);
        assert_eq!(body_text(proxied).await, PYTHON_HEALTH);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // The terminal default is paired with the host-mode assertion above.
        for family in FAMILIES {
            let expected = match family.name() {
                "admin_lifecycle" | "hooks" | "mcp-bridge" | "mcp-operations" | "mcp-registry"
                | "memory" | "rules" | "startup_progress" | "tasks" | "webhooks" => {
                    RouteBackend::Native
                }
                "terminal_ws" => continue,
                _ => RouteBackend::Proxy,
            };
            assert_eq!(family.default_backend(), expected, "{}", family.name());
        }
    }
}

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
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::response::Parts as ResponseParts;
use axum::http::{HeaderMap, Method, Response, StatusCode};
use bytes::Bytes;
use futures_util::FutureExt;
use gobby_core::admission::{Admission, Refusal, SignedOperation};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::websocket::WsFamilyPorts;
use gobby_core::route_family::{Credential, Gate, PathMatch, ProxiedCheck, RouteClaim};
use gobby_terminals::family::{RouteLatch, RouteModeError, WsRoutes};
use gobby_terminals::ws::TerminalWs;
use http_body_util::BodyExt;
use serde_json::Value;
use tower_service::Service;

use crate::websocket::registry::WsRegistry;

use super::FrontDoorState;
use super::browser_testing::{self, Step};
use super::compare::{self, NativeFailure, Outcome, Record};
use super::internal_call::VerifiedCredential;
use super::proxy::{self, ForwardError};
use super::registry::surfaces;
use super::{admission, claims, cors, request_path};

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
    fn router(&self) -> Router<FrontDoorState> {
        terminal_inventory::router()
    }
    fn claims(&self, parts: &Parts) -> bool {
        let path = parts.uri.path();
        parts.method == Method::GET
            && (path == "/api/terminals"
                || path
                    .strip_prefix("/api/terminals/")
                    .is_some_and(|id| !id.is_empty() && !id.contains('/')))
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
    RouteLatch::new(terminal_route(routes), ws)
}

pub fn terminal_route(routes: &BTreeMap<String, RouteBackend>) -> RouteBackend {
    routes
        .get(TerminalFamily.name())
        .copied()
        .unwrap_or_else(|| TerminalFamily.default_backend())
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
}

impl RouteTable {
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
        Self { entries, websocket }
    }

    /// Serve one non-upgrade request.
    pub async fn dispatch(&self, state: &FrontDoorState, request: Request) -> Response<Body> {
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
        // Under the Python owner the step declines every candidate, which is forwarded.
        let request = match browser_testing::step(state, request).await {
            Step::Proceed(request) => request,
            Step::Decline(request) => return unclaimed(state, request, false).await,
            Step::Answer(response) => return response,
        };
        let Some(entry) = entry.filter(|entry| entry.backend != RouteBackend::Proxy) else {
            return unclaimed(state, request, entry.is_some()).await;
        };
        // The family reads the admission in `claims()`. A claimed refusal is answered and
        // the handler never runs; a request the family does not claim reaches the proxy
        // unchanged, since the proxy forwards no extension. The family and its router see
        // the decoded path; a forward from either sends the raw target. A confined caller
        // the family's browser scope does not serve on this route is refused like any
        // other refused admission.
        let mut request = request_path::for_native(request);
        let refusal = match admission::attach(state, &mut request).await {
            None => admission::scope_refusal(
                entry.family.browser_scope(),
                request.method(),
                &request_path::of(&request),
                request.extensions(),
            ),
            refusal => refusal,
        };
        let (parts, body) = request.into_parts();
        let claimed = entry.family.claims(&parts);
        let request = Request::from_parts(parts, body);
        match (entry.backend, claimed, refusal) {
            (RouteBackend::Native, true, Some(refusal)) => refusal.into_response(),
            (RouteBackend::Native, true, None) => call(&entry.router, request).await,
            (RouteBackend::Compare, true, refusal) => compare(entry, state, request, refusal).await,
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

/// Compare mode for a claimed request; the caller always receives the proxied
/// response and every outcome is recorded. GET and HEAD run both legs and compare
/// them. Any other method proxies once and runs the family's `check_proxied`, so a
/// write never runs twice. Only this mode buffers bodies.
///
/// The admission reaches the native leg only. A GET or HEAD whose admission was refused
/// runs no native leg: its observed native answer is the rendered `refusal`. A write is
/// proxied once whatever its admission. Only an admitted GET or HEAD with no refusal
/// reaches the family's read-point probe (`compare::paired`).
async fn compare(
    entry: &Entry,
    state: &FrontDoorState,
    request: Request,
    refusal: Option<Refusal>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let body = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) => {
            let mut response = Response::new(Body::from(format!("request body: {error}")));
            *response.status_mut() = StatusCode::BAD_REQUEST;
            return response;
        }
    };
    let mut proxied_request = copy_request(&parts, body.clone());
    if let Some(raw) = request_path::raw_target(&parts.extensions) {
        *proxied_request.uri_mut() = raw.clone();
    }

    if parts.method == Method::GET || parts.method == Method::HEAD {
        let mut native_request = copy_request(&parts, body);
        if let Some(admission) = parts.extensions.get::<Admission>() {
            native_request.extensions_mut().insert(admission.clone());
        }
        if let Some(credential) = parts.extensions.get::<VerifiedCredential>() {
            native_request.extensions_mut().insert(credential.clone());
        }
        if let Some(operation) = parts.extensions.get::<SignedOperation>() {
            native_request.extensions_mut().insert(*operation);
        }
        // Only an admitted caller with no scope refusal reaches the read-point probe.
        let admitted = matches!(gobby_core::admission::of(&parts), Admission::Admitted(_));
        let probe = (admitted && refusal.is_none()).then_some((entry.family, &parts));
        let legs = async {
            tokio::join!(
                native_leg(&entry.router, native_request, refusal),
                proxied_leg(state, proxied_request)
            )
        };
        let (pair, (proxied_parts, proxied_body)) =
            match compare::paired(probe, legs, difference).await {
                Ok(paired) => paired,
                Err(error) => return unanswered(entry, state, &parts, error).await,
            };
        let proxied_status = Some(proxied_parts.status);
        record(
            entry,
            state,
            &parts,
            pair.outcome,
            pair.native_status,
            proxied_status,
            pair.detail,
        )
        .await;
        return Response::from_parts(proxied_parts, Body::from(proxied_body));
    }

    // Any other method may write: proxy once and let the family check Python's
    // answer against the request bytes.
    let (proxied_parts, proxied_body) = match proxied_leg(state, proxied_request).await {
        Ok(proxied) => proxied,
        Err(error) => return unanswered(entry, state, &parts, error).await,
    };
    let check = entry
        .family
        .check_proxied(&parts, &body, proxied_parts.status, &proxied_body)
        .await;
    let (outcome, detail) = match check {
        ProxiedCheck::Skipped => (Outcome::Skipped, None),
        ProxiedCheck::Verified => (Outcome::Verified, None),
        ProxiedCheck::Mismatch(detail) => (Outcome::Mismatch, Some(detail)),
    };
    let proxied_status = Some(proxied_parts.status);
    record(entry, state, &parts, outcome, None, proxied_status, detail).await;
    Response::from_parts(proxied_parts, Body::from(proxied_body))
}

/// A request with `parts`' method, URI, version and headers over `body`.
fn copy_request(parts: &Parts, body: Bytes) -> Request {
    let mut request = Request::new(Body::from(body));
    *request.method_mut() = parts.method.clone();
    *request.uri_mut() = parts.uri.clone();
    *request.version_mut() = parts.version;
    *request.headers_mut() = parts.headers.clone();
    request
}

/// Runs the native leg to a collected body, or renders `refusal` in its place. A panic
/// stays inside this leg, so the caller still receives the proxied response.
async fn native_leg(
    router: &Router,
    request: Request,
    refusal: Option<Refusal>,
) -> Result<(ResponseParts, Bytes), NativeFailure> {
    let leg = async {
        let response = match refusal {
            Some(refusal) => refusal.into_response(),
            None => call(router, request).await,
        };
        let (parts, body) = response.into_parts();
        match body.collect().await {
            Ok(collected) => Ok((parts, collected.to_bytes())),
            Err(_) => Err(NativeFailure::Body(parts.status)),
        }
    };
    AssertUnwindSafe(leg)
        .catch_unwind()
        .await
        .unwrap_or(Err(NativeFailure::Panic))
}

/// Forwards to Python and collects its answer.
async fn proxied_leg(
    state: &FrontDoorState,
    request: Request,
) -> Result<(ResponseParts, Bytes), ForwardError> {
    let (parts, body) = proxy::try_forward(state, request).await?.into_parts();
    let body = body
        .collect()
        .await
        .map_err(|error| ForwardError::BadGateway(error.into()))?;
    Ok((parts, body.to_bytes()))
}

/// Python gave no answer to compare: record `skipped` and return the response
/// `proxy::forward` builds for the same failure.
async fn unanswered(
    entry: &Entry,
    state: &FrontDoorState,
    parts: &Parts,
    error: ForwardError,
) -> Response<Body> {
    let detail = match error {
        ForwardError::Unavailable => "backend_unavailable",
        ForwardError::BadGateway(_) => "bad_gateway",
    };
    record(
        entry,
        state,
        parts,
        Outcome::Skipped,
        None,
        None,
        Some(detail.to_owned()),
    )
    .await;
    error.into_response(state)
}

/// The first way the native response differs from the proxied one: `status`,
/// `header:<name>`, the first differing JSON pointer when both bodies are JSON, or
/// `bytes`. `None` when they match.
fn difference(
    native: &ResponseParts,
    native_body: &[u8],
    proxied: &ResponseParts,
    proxied_body: &[u8],
) -> Option<String> {
    if native.status != proxied.status {
        return Some("status".to_owned());
    }
    for name in [CONTENT_TYPE, CACHE_CONTROL] {
        if !native
            .headers
            .get_all(&name)
            .iter()
            .eq(proxied.headers.get_all(&name))
        {
            return Some(format!("header:{name}"));
        }
    }
    if is_json(&proxied.headers)
        && let (Ok(native), Ok(proxied)) = (
            serde_json::from_slice::<Value>(native_body),
            serde_json::from_slice::<Value>(proxied_body),
        )
    {
        return first_difference(&native, &proxied, String::new());
    }
    (native_body != proxied_body).then(|| "bytes".to_owned())
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// The JSON pointer of the first difference, visiting object keys in sorted order.
fn first_difference(native: &Value, proxied: &Value, pointer: String) -> Option<String> {
    match (native, proxied) {
        (Value::Object(native), Value::Object(proxied)) => {
            let keys: BTreeSet<&String> = native.keys().chain(proxied.keys()).collect();
            keys.into_iter().find_map(|key| {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                let pointer = format!("{pointer}/{escaped}");
                match (native.get(key), proxied.get(key)) {
                    (Some(native), Some(proxied)) => first_difference(native, proxied, pointer),
                    _ => Some(pointer),
                }
            })
        }
        (Value::Array(native), Value::Array(proxied)) => (0..native.len().max(proxied.len()))
            .find_map(|index| {
                let pointer = format!("{pointer}/{index}");
                match (native.get(index), proxied.get(index)) {
                    (Some(native), Some(proxied)) => first_difference(native, proxied, pointer),
                    _ => Some(pointer),
                }
            }),
        _ => (native != proxied).then_some(pointer),
    }
}

/// Appends one compare record on the blocking pool; the path drops its query and no body
/// value is kept.
async fn record(
    entry: &Entry,
    state: &FrontDoorState,
    parts: &Parts,
    outcome: Outcome,
    native_status: Option<StatusCode>,
    proxied_status: Option<StatusCode>,
    detail: Option<String>,
) {
    let Some(log) = &state.compare_log else {
        return;
    };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        });
    log.write(Record {
        ts,
        family: entry.family.name().to_owned(),
        method: parts.method.to_string(),
        path: parts.uri.path().to_owned(),
        outcome,
        native_status: native_status.map(|status| status.as_u16()),
        proxied_status: proxied_status.map(|status| status.as_u16()),
        detail,
        waiver: None,
        ledger_key: None,
    })
    .await;
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::http::HeaderValue;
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

        // The two rows that follow the Rust runner default are native. Every other shipped
        // family stays proxied until bootstrap opts it in.
        for family in FAMILIES {
            let expected = match family.name() {
                "admin_lifecycle" | "startup_progress" => RouteBackend::Native,
                _ => RouteBackend::Proxy,
            };
            assert_eq!(family.default_backend(), expected, "{}", family.name());
        }
    }
}

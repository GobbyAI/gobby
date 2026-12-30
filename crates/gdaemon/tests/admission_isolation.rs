//! Per-object isolation for a caller a class B cookie confines to one project.
//!
//! Python's middleware checks a confined caller's project selectors and nothing else, so a
//! route that addresses an object of another project serves it. Natively the claiming
//! family decides: a family with no `browser_scope`, and a route its scope does not name
//! or names as `Refuse`, refuses the confined caller with 403 `browser_route_forbidden`; a
//! `ProjectSelector` route is served under the selector checks; an `Object` route serves
//! only what `scoped_get` and `scoped_list` admit, and an object of another project reads
//! as missing. Every other caller is answered as before, and while Python owns class B
//! every class B request still reaches Python. The inventory test holds each registered
//! family to the routes Python serves a confined caller today.
//!
//! The confined caller here is decided by the native class B owner, a test-only
//! configuration until the cutover that ends Python serving. Both native serving points
//! are covered: a route-table entry and an after-authenticate claim.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::Request as AxumRequest;
use axum::http::{Method, Request, Response};
use axum::routing::get;
use bytes::Bytes;
use gobby_core::admission::{
    Admission, AgentClaims, BrowserScope, Caller, Confinement, ListScope, ObjectScope, scoped_get,
    scoped_list,
};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily, first_segment,
};
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness, route_allowed, upgrade_allowed,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::{FAMILIES, surfaces};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::surface::GatewayMount;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

const USER: &str = "user-1";
const PROJECT: &str = "proj-a";
const NOW: f64 = 1_700_000_000.0;
const PEER: &str = "127.0.0.1:4000";
/// A loopback Host, which a native class B decision requires.
const HOST: (&str, &str) = ("host", "127.0.0.1:60887");

const FORBIDDEN: (u16, &str) = (
    403,
    r#"{"error":"Request rejected","code":"browser_route_forbidden"}"#,
);
const PROJECT_MISMATCH: (u16, &str) = (403, r#"{"error":"Browser project mismatch"}"#);
const NOT_FOUND: (u16, &str) = (404, r#"{"detail":"Not Found"}"#);
const MISSING_AUTH: (u16, &str) = (
    401,
    r#"{"error":"Authentication required. CLI clients need an API key in bootstrap.yaml and gdaemon (run 'gobby auth login'). Browsers: log in.","code":"missing_auth"}"#,
);

fn answer((status, body): (u16, &str)) -> (u16, String) {
    (status, body.to_owned())
}

fn served(body: &str) -> (u16, String) {
    (200, body.to_owned())
}

/// The capability a minted cookie is backed by: an agent run of [`PROJECT`].
fn claims() -> AgentClaims {
    AgentClaims {
        kind: "agent_run".into(),
        session_id: "sess-1".into(),
        project_id: PROJECT.into(),
        machine_id: "machine-1".into(),
        agent_run_id: Some("run-1".into()),
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    }
}

/// Every backing capability is live.
struct AlwaysLive;

impl CapabilityLiveness for AlwaysLive {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

/// Accepts any well-formed key and names one fixed identity.
struct AnyKey;

impl KeyResolver for AnyKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: USER.into(),
                machine_id: "machine-1".into(),
                key_id: "key-1".into(),
            }))
        })
    }
}

/// The objects the scoped routes address, each with the project it belongs to.
fn stored_object(id: &str) -> Option<(String, Option<String>)> {
    match id {
        "obj-a" => Some(("obj-a".into(), Some(PROJECT.into()))),
        "obj-b" => Some(("obj-b".into(), Some("other-project".into()))),
        "obj-global" => Some(("obj-global".into(), None)),
        _ => None,
    }
}

/// What a family's handlers record: plain route runs, object lookups, and the list scope
/// each list lookup was asked for.
#[derive(Default)]
struct Probe {
    runs: AtomicUsize,
    lookups: AtomicUsize,
    asked: Mutex<Vec<ListScope>>,
    global_list_row: AtomicBool,
}

impl Probe {
    fn leak() -> &'static Probe {
        Box::leak(Box::default())
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }

    fn asked(&self) -> Vec<ListScope> {
        self.asked.lock().expect("asked scopes").clone()
    }

    fn plain(&'static self) -> Response<Body> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Response::new(Body::from("native"))
    }

    async fn object(&'static self, request: AxumRequest) -> Response<Body> {
        let (parts, _) = request.into_parts();
        let id = parts
            .uri
            .path()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        let found = scoped_get(&parts, || async move {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            Ok::<_, Infallible>(stored_object(&id))
        })
        .await;
        match found {
            Ok(object) => Response::new(Body::from(object.into_inner())),
            Err(refusal) => refusal.into_response(),
        }
    }

    async fn list(&'static self, request: AxumRequest) -> Response<Body> {
        let (parts, _) = request.into_parts();
        let rows = scoped_list(&parts, |scope| async move {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            self.asked.lock().expect("asked scopes").push(scope);
            let global = self
                .global_list_row
                .load(Ordering::SeqCst)
                .then_some("obj-global");
            Ok::<_, Infallible>(
                ["obj-a", "obj-b"]
                    .into_iter()
                    .chain(global)
                    .filter_map(stored_object)
                    .collect::<Vec<_>>(),
            )
        })
        .await;
        match rows {
            Ok(rows) => {
                let names: Vec<String> = rows.into_iter().map(|row| row.into_inner()).collect();
                Response::new(Body::from(names.join(",")))
            }
            Err(refusal) => refusal.into_response(),
        }
    }
}

/// The scope of the scoped families: one route of each kind, every other route undeclared.
struct ProbeScope;

impl BrowserScope for ProbeScope {
    fn object_scope(&self, _method: &Method, path: &str) -> Option<ObjectScope> {
        if path.ends_with("/selector") {
            Some(ObjectScope::ProjectSelector)
        } else if path.ends_with("/refused") {
            Some(ObjectScope::Refuse)
        } else if path.contains("/objects") {
            Some(ObjectScope::Object {
                kind: "probe_object",
            })
        } else {
            None
        }
    }
}

/// A native route-table family under `prefix`, with or without [`ProbeScope`]. It serves
/// `/undeclared`, `/refused` and `/selector` plainly, and `/objects` and `/objects/{id}`
/// through the guard.
struct TableFamily {
    name: &'static str,
    prefix: &'static [&'static str],
    scoped: bool,
    probe: &'static Probe,
}

impl TableFamily {
    fn leak(name: &'static str, prefix: &'static [&'static str], scoped: bool) -> &'static Self {
        Box::leak(Box::new(TableFamily {
            name,
            prefix,
            scoped,
            probe: Probe::leak(),
        }))
    }
}

impl RouteFamily<FrontDoorState> for TableFamily {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        self.prefix
    }

    fn router(&self) -> Router<FrontDoorState> {
        let probe = self.probe;
        let base = self.prefix[0];
        let mut router = Router::new();
        for leaf in ["undeclared", "refused", "selector"] {
            router = router.route(
                &format!("{base}/{leaf}"),
                get(move || async move { probe.plain() }),
            );
        }
        router
            .route(
                &format!("{base}/objects"),
                get(move |request: AxumRequest| probe.list(request)),
            )
            .route(
                &format!("{base}/objects/{{id}}"),
                get(move |request: AxumRequest| probe.object(request)),
            )
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        self.scoped.then_some(&ProbeScope as &dyn BrowserScope)
    }
}

const fn after_authenticate(path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(Method::GET),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

static SCOPED_CLAIMS: &[RouteClaim] = &[
    after_authenticate("/api/scope-claim/undeclared"),
    after_authenticate("/api/scope-claim/refused"),
    after_authenticate("/api/scope-claim/selector"),
];

static BARE_CLAIMS: &[RouteClaim] = &[after_authenticate("/api/bare-claim/undeclared")];

/// A claim-phase family answering `native` on its after-authenticate rows, with or
/// without [`ProbeScope`].
struct ClaimFamily {
    name: &'static str,
    claims: &'static [RouteClaim],
    scoped: bool,
    probe: &'static Probe,
}

impl ClaimFamily {
    fn leak(name: &'static str, claims: &'static [RouteClaim], scoped: bool) -> &'static Self {
        Box::leak(Box::new(ClaimFamily {
            name,
            claims,
            scoped,
            probe: Probe::leak(),
        }))
    }
}

impl RouteFamily<FrontDoorState> for ClaimFamily {
    fn name(&self) -> &'static str {
        self.name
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
        self.claims
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        self.scoped.then_some(&ProbeScope as &dyn BrowserScope)
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move { Err(self.probe.plain()) })
    }
}

/// Serves the GET upgrade of `/ws` and nothing else, as the native WebSocket family's
/// scope does.
struct UpgradeScope;

impl BrowserScope for UpgradeScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        (path == "/ws" && method == Method::GET).then_some(ObjectScope::ProjectSelector)
    }
}

static UPGRADE_CLAIMS: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Exact("/ws"),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::UpgradeOnly,
}];

/// An upgrade-only claim family on `/ws` answering `native`, under [`UpgradeScope`].
struct UpgradeFamily {
    probe: &'static Probe,
}

impl RouteFamily<FrontDoorState> for UpgradeFamily {
    fn name(&self) -> &'static str {
        "scope_upgrade"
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
        UPGRADE_CLAIMS
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&UpgradeScope)
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move { Err(self.probe.plain()) })
    }
}

/// The four families every door case uses: a scoped and a scope-less family on each
/// serving point.
struct Families {
    scoped_table: &'static TableFamily,
    bare_table: &'static TableFamily,
    scoped_claims: &'static ClaimFamily,
    bare_claims: &'static ClaimFamily,
}

impl Families {
    fn new() -> Self {
        Self {
            scoped_table: TableFamily::leak("scope_table", &["/api/scope-table"], true),
            bare_table: TableFamily::leak("bare_table", &["/api/bare-table"], false),
            scoped_claims: ClaimFamily::leak("scope_claims", SCOPED_CLAIMS, true),
            bare_claims: ClaimFamily::leak("bare_claims", BARE_CLAIMS, false),
        }
    }

    fn all(&self) -> [&'static dyn RouteFamily<FrontDoorState>; 4] {
        [
            self.scoped_table,
            self.bare_table,
            self.scoped_claims,
            self.bare_claims,
        ]
    }

    /// Plain route runs across the four families.
    fn runs(&self) -> usize {
        self.scoped_table.probe.runs()
            + self.bare_table.probe.runs()
            + self.scoped_claims.probe.runs()
            + self.bare_claims.probe.runs()
    }
}

/// A backend that answers every request with the body `backend`, counting them.
async fn counting_backend() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let service = service_fn(move |_request: Request<Incoming>| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                            b"backend",
                        ))))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, count)
}

/// A front door over `families`, under the native class B owner when `registry` is given
/// and under the compiled default otherwise.
fn door(
    backend: SocketAddr,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    registry: Option<&Arc<BrowserTestingRegistry>>,
) -> FrontDoor {
    let state = door_state(backend, registry);
    let table = RouteTable::new(families, &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

/// The front door state [`door`] serves under.
fn door_state(
    backend: SocketAddr,
    registry: Option<&Arc<BrowserTestingRegistry>>,
) -> FrontDoorState {
    let auth = Arc::new(
        AuthState::new(
            "boot-secret".into(),
            Some(Arc::new(AnyKey)),
            Default::default(),
        )
        .expect("auth state"),
    );
    let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
    if let Some(registry) = registry {
        let liveness: Arc<dyn CapabilityLiveness> = Arc::new(AlwaysLive);
        state =
            state.with_browser_testing(BrowserTestingOwner::Native, Arc::clone(registry), liveness);
    }
    state
}

fn registry() -> Arc<BrowserTestingRegistry> {
    Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW)))
}

/// The status and body of the door's answer to a GET of `path` with `pairs`.
async fn get_from(door: &FrontDoor, path: &str, pairs: &[(&str, &str)]) -> (u16, String) {
    send_to(door, Method::GET, path, pairs).await
}

/// The status and body of the door's answer to `method` on `path` with `pairs`.
async fn send_to(
    door: &FrontDoor,
    method: Method,
    path: &str,
    pairs: &[(&str, &str)],
) -> (u16, String) {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in pairs {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(Body::empty()).expect("a request");
    let peer: SocketAddr = PEER.parse().expect("loopback peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// Under the native owner a confined caller is refused on every route its family declares
/// no scope for, or declares `Refuse`, on both serving points, and is served on a
/// `ProjectSelector` route under the selector checks.
#[tokio::test]
async fn a_confined_caller_is_answered_by_the_scope_its_route_declares() {
    let (backend, backend_count) = counting_backend().await;
    let families = Families::new();
    let registry = registry();
    let cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let native = door(backend, &families.all(), Some(&registry));
    let rows: [(&str, &str, (u16, String)); 10] = [
        ("/api/bare-table/undeclared", "", answer(FORBIDDEN)),
        ("/api/scope-table/undeclared", "", answer(FORBIDDEN)),
        ("/api/scope-table/refused", "", answer(FORBIDDEN)),
        ("/api/scope-table/selector", "", served("native")),
        ("/api/scope-table/selector", PROJECT, served("native")),
        (
            "/api/scope-table/selector",
            "other-project",
            answer(PROJECT_MISMATCH),
        ),
        ("/api/bare-claim/undeclared", "", answer(FORBIDDEN)),
        ("/api/scope-claim/undeclared", "", answer(FORBIDDEN)),
        ("/api/scope-claim/refused", "", answer(FORBIDDEN)),
        ("/api/scope-claim/selector", PROJECT, served("native")),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (path, selector, outcome) in rows {
        let mut pairs = vec![HOST, ("cookie", cookie.as_str())];
        if !selector.is_empty() {
            pairs.push(("x-gobby-project-id", selector));
        }
        let label = format!("GET {path} [selector {selector:?}]");
        actual.push((label.clone(), get_from(&native, path, &pairs).await));
        expected.push((label, outcome));
    }
    assert_eq!(actual, expected);
    // Only the three served selector rows reached a handler.
    assert_eq!(families.runs(), 3);
    assert_eq!(backend_count.load(Ordering::SeqCst), 0);
}

/// A route that refuses a confined caller answers every other caller as before: an API
/// key is served and a request with no credential gets the protected prefix's 401. While
/// Python owns class B, a class B request on the same route reaches Python unchanged.
#[tokio::test]
async fn only_the_confined_caller_is_refused_on_a_route_without_a_scope() {
    let (backend, backend_count) = counting_backend().await;
    let families = Families::new();
    let registry = registry();
    let cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let bearer = format!("Bearer {}", api_key_format::generate());
    let native = door(backend, &families.all(), Some(&registry));
    let python = door(backend, &families.all(), None);
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for path in [
        "/api/bare-table/undeclared",
        "/api/scope-table/refused",
        "/api/bare-claim/undeclared",
        "/api/scope-claim/refused",
    ] {
        let rows = [
            (
                "api key",
                &native,
                vec![HOST, ("authorization", bearer.as_str())],
                served("native"),
            ),
            ("no credential", &native, vec![HOST], answer(MISSING_AUTH)),
            (
                "class B, python owner",
                &python,
                vec![HOST, ("cookie", cookie.as_str())],
                served("backend"),
            ),
            (
                "class B, native owner",
                &native,
                vec![HOST, ("cookie", cookie.as_str())],
                answer(FORBIDDEN),
            ),
        ];
        for (caller, door, pairs, outcome) in rows {
            let label = format!("{caller}: GET {path}");
            actual.push((label.clone(), get_from(door, path, &pairs).await));
            expected.push((label, outcome));
        }
    }
    assert_eq!(actual, expected);
    // One API key run per path; the Python-owned class B requests went to the backend.
    assert_eq!(families.runs(), 4);
    assert_eq!(backend_count.load(Ordering::SeqCst), 4);
}

/// On an `Object` route a confined caller is served an object of its own project only;
/// another project's object reads as missing, with the same 404 as an object that does
/// not exist. An API key is served whatever project the object belongs to.
#[tokio::test]
async fn an_object_route_serves_a_confined_caller_only_its_own_projects_object() {
    let (backend, backend_count) = counting_backend().await;
    let families = Families::new();
    let registry = registry();
    let cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let bearer = format!("Bearer {}", api_key_format::generate());
    let native = door(backend, &families.all(), Some(&registry));
    let confined = [HOST, ("cookie", cookie.as_str())];
    let api_key = [HOST, ("authorization", bearer.as_str())];
    type Pairs<'a> = &'a [(&'a str, &'a str)];
    let rows: [(&str, Pairs<'_>, &str, (u16, String)); 5] = [
        ("confined", &confined, "obj-a", served("obj-a")),
        ("confined", &confined, "obj-b", answer(NOT_FOUND)),
        ("confined", &confined, "obj-missing", answer(NOT_FOUND)),
        ("api key", &api_key, "obj-b", served("obj-b")),
        ("api key", &api_key, "obj-missing", answer(NOT_FOUND)),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (caller, pairs, id, outcome) in rows {
        let path = format!("/api/scope-table/objects/{id}");
        let label = format!("{caller}: GET {path}");
        actual.push((label.clone(), get_from(&native, &path, pairs).await));
        expected.push((label, outcome));
    }
    assert_eq!(actual, expected);
    // Every admitted caller's object was looked up exactly once.
    assert_eq!(families.scoped_table.probe.lookups(), 5);
    assert_eq!(backend_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        get_from(&native, "/api/scope-table/objects/obj-global", &confined).await,
        served("obj-global"),
    );
}

/// On an `Object` list route a confined caller's lookup is asked for its own project and
/// every row of another project is dropped; an API key's lookup is asked for every
/// project and is served every row.
#[tokio::test]
async fn an_object_list_serves_a_confined_caller_only_its_own_projects_rows() {
    let (backend, _) = counting_backend().await;
    let families = Families::new();
    let registry = registry();
    let cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let bearer = format!("Bearer {}", api_key_format::generate());
    let native = door(backend, &families.all(), Some(&registry));
    let path = "/api/scope-table/objects";
    let actual = vec![
        (
            "confined",
            get_from(&native, path, &[HOST, ("cookie", cookie.as_str())]).await,
        ),
        (
            "api key",
            get_from(&native, path, &[HOST, ("authorization", bearer.as_str())]).await,
        ),
    ];
    assert_eq!(
        (actual, families.scoped_table.probe.asked()),
        (
            vec![
                ("confined", served("obj-a")),
                ("api key", served("obj-a,obj-b"))
            ],
            vec![ListScope::Project(PROJECT.to_owned()), ListScope::All],
        )
    );
    families
        .scoped_table
        .probe
        .global_list_row
        .store(true, Ordering::SeqCst);
    assert_eq!(
        get_from(&native, path, &[HOST, ("cookie", cookie.as_str())]).await,
        served("obj-a,obj-global"),
    );
}

/// An upgrade-only claim hands a refused admission on to its handler, but a confined
/// caller's upgrade the family's scope does not serve is refused before the handler runs,
/// as on every other claim. Any other caller's upgrade is served as before.
#[tokio::test]
async fn a_confined_callers_upgrade_the_scope_does_not_serve_is_refused() {
    let (backend, backend_count) = counting_backend().await;
    let family: &'static UpgradeFamily = Box::leak(Box::new(UpgradeFamily {
        probe: Probe::leak(),
    }));
    let registry = registry();
    let cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let bearer = format!("Bearer {}", api_key_format::generate());
    let native = door(backend, &[family], Some(&registry));
    let upgrade = [HOST, ("connection", "upgrade"), ("upgrade", "websocket")];
    let confined = [upgrade.as_slice(), &[("cookie", cookie.as_str())]].concat();
    let api_key = [upgrade.as_slice(), &[("authorization", bearer.as_str())]].concat();
    let rows = [
        ("confined", &confined, Method::GET, served("native")),
        ("confined", &confined, Method::POST, answer(FORBIDDEN)),
        ("confined", &confined, Method::HEAD, answer(FORBIDDEN)),
        ("api key", &api_key, Method::POST, served("native")),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (caller, pairs, method, outcome) in rows {
        let label = format!("{caller}: {method} /ws upgrade");
        actual.push((label.clone(), send_to(&native, method, "/ws", pairs).await));
        expected.push((label, outcome));
    }
    assert_eq!(actual, expected);
    // The confined GET and the API key's upgrade reached the handler.
    assert_eq!(family.probe.runs(), 2);
    assert_eq!(backend_count.load(Ordering::SeqCst), 0);
}

/// The routes Python serves to a confined caller today that a registered family answers
/// natively, as (family, method, path). Python's `/api/health` route answers GET only (a
/// FastAPI route adds no HEAD, so Python answers HEAD with 405), and its `/ws` endpoint
/// takes a class B upgrade. Under `/api/auth/` its allowlist names status and logout alone
/// (`src/gobby/servers/browser_sessions.py:81-84`). Python's source-control GET routes
/// serve a confined caller its own project. Python's web UI serves GET on every other
/// path, its SPA in production and its Vite proxy in development, and HEAD in development
/// and under its `/assets` mount; no mode serves OPTIONS
/// (`src/gobby/servers/_app_ui.py:274-285,313-316`). Every other registered route a
/// confined caller reaches is one Python does not serve, except the native Tasks method
/// aliases listed below. Python's webhook list is global,
/// and its GET serves a confined caller too (`src/gobby/servers/routes/mcp/webhooks.py:31`).
/// Its template list is served under the caller's selectors
/// (`src/gobby/servers/routes/mcp/endpoints/templates.py:20`).
const EXPECTED_CONFINED_SCOPES: [(&str, &str, &str); 52] = [
    // The roster holds the caller's own project only
    // (`src/gobby/servers/routes/attention.py:305-310`).
    ("attention", "GET", "/api/attention/roster"),
    ("auth", "GET", "/api/auth/status"),
    ("auth", "POST", "/api/auth/logout"),
    // The browser allowlist admits these GETs (`src/gobby/servers/browser_sessions.py:81-87`),
    // which reach the feedback handlers (`src/gobby/servers/routes/feedback.py:95-167`).
    ("feedback", "GET", "/api/feedback/runs"),
    ("feedback", "GET", "/api/feedback/status"),
    ("feedback", "GET", "/api/feedback/review/{}"),
    ("feedback", "GET", "/api/feedback/review/{}/observations"),
    ("feedback", "GET", "/api/feedback/review/{}/results"),
    ("health", "GET", "/api/health"),
    ("mcp_gateway", "GET", "/api/mcp/tools"),
    ("mcp_gateway", "GET", "/api/mcp/{}/tools"),
    ("mcp_gateway", "GET", "/api/mcp/templates"),
    ("obs", "GET", "/api/admin/config"),
    ("obs", "GET", "/api/admin/stats"),
    ("obs", "GET", "/api/admin/tokens/timeseries"),
    ("obs", "GET", "/api/admin/usage"),
    ("obs", "GET", "/api/admin/usage/ledger"),
    ("obs", "GET", "/api/metrics/current"),
    ("obs", "GET", "/api/metrics/snapshots"),
    ("obs", "GET", "/api/traces"),
    ("obs", "GET", "/api/traces/{}"),
    // Python's pipeline list serves a confined caller (`src/gobby/servers/browser_sessions.py:81-87`,
    // `src/gobby/servers/routes/pipeline_definitions.py:184`).
    ("pipelines", "GET", "/api/pipelines/definitions"),
    ("pipelines", "GET", "/api/pipelines/executions"),
    ("pipelines", "GET", "/api/pipelines/executions/search"),
    ("pipelines", "GET", "/api/pipelines/{}"),
    ("projects", "GET", "/api/files/user-md"),
    ("projects", "GET", "/api/hub/user"),
    ("projects", "GET", "/api/chat/attachments/limits"),
    // The hub namespace serves this Python route at its canonical replacement path.
    ("projects", "GET", "/api/hub/chat/attachments/limits"),
    ("projects", "GET", "/api/projects"),
    ("projects", "GET", "/api/files/projects"),
    ("projects", "GET", "/api/files/tree"),
    ("projects", "GET", "/api/files/read"),
    ("projects", "GET", "/api/files/image"),
    ("projects", "GET", "/api/files/git-status"),
    ("projects", "GET", "/api/files/git-diff"),
    ("rules", "GET", "/api/rules"),
    ("rules", "GET", "/api/variables"),
    // Python's skill list serves a confined caller (`src/gobby/servers/browser_sessions.py:81-87`,
    // `src/gobby/servers/routes/skills.py:247-268`).
    ("skills", "GET", "/api/skills"),
    ("source_control", "GET", "/api/source-control/status"),
    ("source_control", "GET", "/api/source-control/branches"),
    ("source_control", "GET", "/api/source-control/branches/"),
    ("source_control", "GET", "/api/source-control/diff"),
    // Python serves the confined Tasks list. The native route declares the same project
    // selector on GET and on its HEAD and OPTIONS method aliases.
    ("tasks", "GET", "/api/tasks"),
    ("tasks", "HEAD", "/api/tasks"),
    ("tasks", "OPTIONS", "/api/tasks"),
    ("ui", "GET", "/"),
    ("ui", "HEAD", "/"),
    ("ui", "GET", "/assets/"),
    ("ui", "HEAD", "/assets/"),
    ("webhooks", "GET", "/api/webhooks"),
    ("ws_native", "GET", "/ws"),
];

/// The first path segments the daemon serves itself, which the web UI's catch-all row never
/// matches.
const DAEMON_OWNED: [&str; 10] = [
    "__gobby__",
    "admin",
    "api",
    "health",
    "mcp",
    "memories",
    "sessions",
    "skills",
    "tasks",
    "ws",
];

/// The plain requests a confined caller sends on a daemon-owned path that no claim row
/// takes: no row matches a plain `/ws` or `/ws/x` (the native WebSocket row takes upgrades
/// alone), so the request is unclaimed and relayed, and the class B step confines it to
/// its project before Python decides
/// (`tests/ui_dispatch/class_b.rs::class_b_daemon_owned_paths_answer_alike_with_the_ui_mounted_or_unregistered`).
const UNCLAIMED_DAEMON_OWNED: [(Method, &str); 6] = [
    (Method::GET, "/ws"),
    (Method::HEAD, "/ws"),
    (Method::OPTIONS, "/ws"),
    (Method::GET, "/ws/x"),
    (Method::HEAD, "/ws/x"),
    (Method::OPTIONS, "/ws/x"),
];

/// Who claims each method of a confined caller on each of `paths`, plain and as an upgrade,
/// as (method, path, upgrade, claim owner).
fn probe_owners<'a>(
    table: &RouteTable,
    paths: &[&'a str],
) -> Vec<(Method, &'a str, bool, Option<&'static str>)> {
    let mut owners = Vec::new();
    for &path in paths {
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            for upgrade in [false, true] {
                let owner = table.claim_owner(&method, path, upgrade);
                owners.push((method.clone(), path, upgrade, owner));
            }
        }
    }
    owners
}

/// The methods a confined caller may send: Python's class B route allowlist admits these, and
/// POST for logout alone (`src/gobby/servers/browser_sessions.py:81-87`).
const CONFINED_METHODS: [Method; 4] = [Method::GET, Method::HEAD, Method::OPTIONS, Method::POST];

/// The paths a claim row matching every path is walked at: the WebSocket entries a native
/// family takes upgrades on, Python's publish bridge, and a plain API route.
const ANY_PATH_PROBES: [&str; 5] = ["/ws", "/ws/x", "/_gobby/ws/bridge", "/api/health", "/"];

/// Every registered route a confined caller reaches with an admission, as (family, method,
/// path): each route-table prefix whose family claims a confined caller there, and each
/// after-authenticate claim row. A row matching every path is walked at each of
/// [`ANY_PATH_PROBES`]. An upgrade-only row is reached where Python takes a class B
/// upgrade, and every other row where its HTTP route allowlist admits the method. A row
/// that checks no credential computes no admission, so no caller is confined there, and
/// Python refuses a class B upgrade on any path but `/ws`, its publish bridge included.
/// A claim row is reached only where `table` gives it the request: a family that yields
/// to the route table loses every path an entry claims, and a more specific row wins.
/// `RouteTable::claim_owner` does not consult `claim_enabled`, so a row its family turns
/// off at runtime still reads as reached, which only widens the walk.
fn confined_reach(
    families: impl IntoIterator<Item = &'static dyn RouteFamily<FrontDoorState>>,
    table: &RouteTable,
) -> Vec<(&'static str, Method, &'static str)> {
    let mut reach = Vec::new();
    for family in families {
        // (method the row names, path, upgrade-only, a claim row rather than a prefix)
        let mut candidates: Vec<(Option<Method>, &'static str, bool, bool)> = Vec::new();
        for prefix in family.prefixes() {
            let mut request = Request::builder().uri(*prefix).body(()).expect("a request");
            request
                .extensions_mut()
                .insert(Admission::Admitted(Caller::BrowserConfined(Confinement {
                    user_id: USER.into(),
                    project_id: PROJECT.into(),
                    session_id: Some("sess-1".into()),
                    run_id: Some("run-1".into()),
                    expires_at: NOW as i64 + 3600,
                })));
            let (parts, ()) = request.into_parts();
            if family.claims(&parts) {
                candidates.push((None, prefix, false, false));
            }
        }
        for claim in family.route_claims() {
            if claim.credential != Credential::AfterAuthenticate {
                continue;
            }
            let paths = match claim.path {
                PathMatch::Exact(path)
                | PathMatch::Segment(path)
                | PathMatch::RawPrefix(path)
                | PathMatch::Template(path) => vec![path],
                PathMatch::Any | PathMatch::AnyExcept(_) => ANY_PATH_PROBES.to_vec(),
            };
            for path in paths {
                let upgrade = claim.kind == Kind::UpgradeOnly;
                candidates.push((claim.method.clone(), path, upgrade, true));
            }
        }
        for (claimed, path, upgrade, row) in candidates {
            if path.starts_with("/api/internal/") {
                continue;
            }
            for method in &CONFINED_METHODS {
                let allowed = if upgrade {
                    upgrade_allowed(path)
                } else {
                    route_allowed(method, path)
                };
                let wins = !row || table.claim_owner(method, path, upgrade) == Some(family.name());
                if claimed.as_ref().is_none_or(|claimed| claimed == method) && allowed && wins {
                    reach.push((family.name(), method.clone(), path));
                }
            }
        }
    }
    reach
}

/// Every route Python serves to a confined caller today declares a scope in the family
/// that answers it natively, so the native gate narrows nothing Python serves. Every other
/// registered route a confined caller reaches reads as refused, except the declared native
/// Tasks method aliases. The UI's catch-all row never
/// matches a daemon-owned first segment, so no daemon-owned path is reached through the UI
/// family at all: each daemon-owned probe is claimed as it is with the UI family removed,
/// and a plain request there that no row claims is relayed under the class B confinement.
#[test]
fn every_route_python_serves_a_confined_caller_declares_a_scope() {
    let by_name: BTreeMap<_, _> = GatewayMount::Native
        .families(FAMILIES)
        .into_iter()
        .chain(surfaces())
        .map(|family| (family.name(), family))
        .collect();
    // Every walked family is served natively, so its rows compete in the claim phases.
    let mounted = GatewayMount::Native.families(FAMILIES);
    let routes = mounted
        .iter()
        .map(|family| (family.name().to_owned(), RouteBackend::Native))
        .collect();
    let state = door_state(SocketAddr::from(([127, 0, 0, 1], 9)), None);
    let table = RouteTable::new(&mounted, &routes, &state);
    let reach = confined_reach(by_name.values().copied(), &table);
    let walked: Vec<(&str, String, &str)> = reach
        .iter()
        .map(|(family, method, path)| (*family, method.to_string(), *path))
        .collect();
    let missing: Vec<&(&str, &str, &str)> = EXPECTED_CONFINED_SCOPES
        .iter()
        .filter(|(family, method, path)| {
            !walked
                .iter()
                .any(|row| row == &(*family, (*method).to_owned(), *path))
        })
        .collect();
    assert_eq!(missing, Vec::<&(&str, &str, &str)>::new());

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (name, method, path) in reach {
        let scope = by_name[name]
            .browser_scope()
            .and_then(|scope| scope.object_scope(&method, path));
        let read = match scope {
            None | Some(ObjectScope::Refuse) => "refused",
            Some(ObjectScope::ProjectSelector | ObjectScope::Object { .. }) => "declared",
        };
        let row = (name, method.to_string(), path);
        let served = EXPECTED_CONFINED_SCOPES
            .iter()
            .any(|entry| (entry.0, entry.1.to_owned(), entry.2) == row);
        actual.push((row.clone(), read));
        expected.push((row, if served { "declared" } else { "refused" }));
    }
    assert_eq!(actual, expected);

    // Each daemon-owned probe is claimed exactly as it is with the UI family removed, and
    // never by the UI.
    let owned_probes: Vec<&str> = ANY_PATH_PROBES
        .into_iter()
        .filter(|path| DAEMON_OWNED.contains(&first_segment(path)))
        .collect();
    assert_eq!(owned_probes, ["/ws", "/ws/x", "/api/health"]);
    let without_ui: Vec<_> = mounted
        .iter()
        .copied()
        .filter(|family| family.name() != "ui")
        .collect();
    assert_eq!(
        without_ui.len() + 1,
        mounted.len(),
        "the UI family is mounted"
    );
    let with_ui_owners = probe_owners(&table, &owned_probes);
    assert!(
        with_ui_owners
            .iter()
            .all(|(.., owner)| *owner != Some("ui")),
        "{with_ui_owners:?}"
    );
    let without_ui_table = RouteTable::new(&without_ui, &routes, &state);
    assert_eq!(
        with_ui_owners,
        probe_owners(&without_ui_table, &owned_probes)
    );

    // No row claims a plain request on these daemon-owned paths, so it is relayed; the
    // class B route allowlist admits the confined caller there, and its confinement applies.
    let unclaimed: Vec<_> = UNCLAIMED_DAEMON_OWNED
        .iter()
        .map(|(method, path)| {
            (
                method.as_str(),
                *path,
                table.claim_owner(method, path, false),
                route_allowed(method, path),
            )
        })
        .collect();
    let expected: Vec<_> = UNCLAIMED_DAEMON_OWNED
        .iter()
        .map(|(method, path)| (method.as_str(), *path, None, true))
        .collect();
    assert_eq!(unclaimed, expected);
}

//! Break-glass, the session-selector refusal and the grant-route refusal at the front
//! door's native serving points, against Python's `AuthService.authenticate`.
//!
//! Python's order is: the class B cookie, then the selector refusal (a session, agent run,
//! managed execution or terminal selector beside a resolved API key, the machine key or
//! break-glass is refused with 403 `session_requires_bound_credential`), then the grant
//! routes, then break-glass, a resolved key, a bearer and the class A cookie. Break-glass
//! admits only a loopback socket peer, never a forwarding header. No native caller presents
//! a runtime grant, so a grant route is refused as Python refuses it with no grant service:
//! 401 `missing_auth` when the credential itself is refused, and 401 `missing_grant`
//! otherwise. A refused request never reaches the family's handler or Python.

#[path = "admission_local/units.rs"]
mod units;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response};
use axum::routing::get;
use bytes::Bytes;
use gobby_core::admission::{self, Admission, AgentClaims, BrowserScope, Caller, ObjectScope};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BROWSER_COOKIE_PREFIX, BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use serde_json::{Value, json};
use tokio::net::TcpListener;

/// The break-glass credential the fixture homes hold: 43 URL-safe characters, the shape
/// Python publishes.
pub(crate) const BREAK_GLASS: &str = "bg-0123456789abcdefghijklmnopqrstuvwxyzABCD";

/// A remote peer address, from the documentation range.
pub(crate) const REMOTE: &str = "203.0.113.9";

const LOOPBACK_PEER: &str = "127.0.0.1:4100";
const LOOPBACK_V6_PEER: &str = "[::1]:4100";
const REMOTE_PEER: &str = "203.0.113.9:4100";

const HOST: &str = "127.0.0.1:60887";
const NATIVE: &str = "native";
const BACKEND: &str = "backend";

/// A well-formed agent bearer whose signature no key verifies.
const AGENT_BEARER: &str = "Bearer gobby-agent-v1.eyJraW5kIjoic2Vzc2lvbiJ9.c2ln";

/// An empty `gobby_session` value: a class A cookie refused without a lookup.
const EMPTY_COOKIE: &str = "gobby_session=";

/// The admission any key but the machine key resolves to.
const API_KEY: &str = "api_key user-1 machine-1 key-1";
/// The admission the machine key resolves to.
const MACHINE_KEY: &str = "api_key user-1 hub-machine machine-key";
const BREAK_GLASS_CALLER: &str = "BreakGlass";
const UNAUTHENTICATED: &str = "unauthenticated";

/// The four session selector headers.
const SELECTORS: [(&str, &str); 4] = [
    ("x-gobby-session-id", "sess-1"),
    ("x-gobby-agent-run-id", "run-1"),
    ("x-gobby-managed-execution-id", "exec-1"),
    ("x-gobby-terminal-context", "{\"session_id\":\"sess-1\"}"),
];

/// Python's message for the selector refusal.
const SELECTOR_MESSAGE: &str = "Session selection requires a credential bound to that session";

/// A Gobby home holding a break-glass credential file.
pub(crate) struct CredentialHome {
    dir: tempfile::TempDir,
}

impl CredentialHome {
    /// A home with no credential file.
    pub(crate) fn empty() -> Self {
        Self {
            dir: tempfile::tempdir().expect("a temporary gobby home"),
        }
    }

    /// A home whose owner-only credential file holds `contents`.
    pub(crate) fn new(contents: &str) -> Self {
        let home = Self::empty();
        home.write(contents);
        home
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }

    pub(crate) fn credential(&self) -> PathBuf {
        self.dir.path().join("break_glass")
    }

    fn write(&self, contents: &str) {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.credential())
            .expect("create the credential file");
        file.write_all(contents.as_bytes())
            .expect("write the credential file");
    }

    /// Replaces the credential with a new inode holding `contents`.
    pub(crate) fn replace(&self, contents: &str) {
        std::fs::remove_file(self.credential()).expect("remove the credential file");
        self.write(contents);
    }

    pub(crate) fn chmod(&self, mode: u32) {
        std::fs::set_permissions(self.credential(), std::fs::Permissions::from_mode(mode))
            .expect("change the credential's mode");
    }

    /// Puts a FIFO in the credential's place.
    pub(crate) fn mkfifo(&self) {
        let path =
            CString::new(self.credential().as_os_str().as_bytes()).expect("a path without NUL");
        // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
        let status = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(status, 0, "create the fifo");
    }
}

/// A route-table family that claims every request it receives and records the admission
/// its handler reads.
struct Recorder {
    name: &'static str,
    prefixes: &'static [&'static str],
    paths: &'static [&'static str],
    served: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
    fn leak(
        name: &'static str,
        prefixes: &'static [&'static str],
        paths: &'static [&'static str],
    ) -> &'static Recorder {
        Box::leak(Box::new(Recorder {
            name,
            prefixes,
            paths,
            served: Arc::default(),
        }))
    }

    /// The admissions the handler read since the last call.
    fn take_served(&self) -> Vec<String> {
        std::mem::take(&mut *self.served.lock().expect("admission record"))
    }
}

/// Serves every route to a confined caller under the selector checks, so these cases
/// observe the order of credentials rather than a route scope.
struct EveryRoute;

impl BrowserScope for EveryRoute {
    fn object_scope(&self, _method: &Method, _path: &str) -> Option<ObjectScope> {
        Some(ObjectScope::ProjectSelector)
    }
}

impl RouteFamily<FrontDoorState> for Recorder {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        self.prefixes
    }

    fn router(&self) -> Router<FrontDoorState> {
        let served = Arc::clone(&self.served);
        let handler = move |request: Request<Body>| {
            let served = Arc::clone(&served);
            async move {
                let (parts, _) = request.into_parts();
                record(&served, &parts);
                NATIVE
            }
        };
        self.paths.iter().fold(Router::new(), |router, path| {
            router.route(path, get(handler.clone()).post(handler.clone()))
        })
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&EveryRoute)
    }

    fn claims(&self, _parts: &Parts) -> bool {
        true
    }
}

fn record(seen: &Mutex<Vec<String>>, parts: &Parts) {
    seen.lock()
        .expect("admission record")
        .push(summary(admission::of(parts)));
}

/// One admission in a few words: the caller class and its identity, `unauthenticated`, or
/// a refusal's status and code.
fn summary(admission: &Admission) -> String {
    match admission {
        Admission::Admitted(Caller::ApiKey {
            user_id,
            machine_id,
            key_id,
        }) => format!("api_key {user_id} {machine_id} {key_id}"),
        Admission::Admitted(Caller::BrowserConfined(confinement)) => format!(
            "browser_confined {} {} {}",
            confinement.user_id,
            confinement.project_id,
            confinement.session_id.as_deref().unwrap_or("-")
        ),
        Admission::Admitted(other) => format!("{:?}", other.class()),
        Admission::Unauthenticated => UNAUTHENTICATED.to_owned(),
        Admission::Rejected(refusal) => format!(
            "rejected {} {}",
            refusal.status.as_u16(),
            refusal.code.unwrap_or("-")
        ),
    }
}

/// The after-authenticate claim the claim-phase family serves.
const CLAIM_PATH: &str = "/api/local/after-authenticated";

static LOCAL_CLAIMS: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Exact(CLAIM_PATH),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

/// A claim-phase family that records the admission `serve_claim` reads.
struct ClaimRecorder {
    served: Mutex<Vec<String>>,
}

impl ClaimRecorder {
    fn leak() -> &'static ClaimRecorder {
        Box::leak(Box::new(ClaimRecorder {
            served: Mutex::default(),
        }))
    }

    fn take_served(&self) -> Vec<String> {
        std::mem::take(&mut *self.served.lock().expect("admission record"))
    }
}

impl RouteFamily<FrontDoorState> for ClaimRecorder {
    fn name(&self) -> &'static str {
        "local_claims"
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

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&EveryRoute)
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        LOCAL_CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let (parts, _) = request.into_parts();
            record(&self.served, &parts);
            Err(Response::new(Body::from(NATIVE)))
        })
    }
}

type Seen = Arc<Mutex<Vec<String>>>;

/// A backend that answers every request with 200 `backend` and records its path.
async fn recording_backend() -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    record
                        .lock()
                        .expect("backend record")
                        .push(request.uri().path().to_owned());
                    async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                            BACKEND.as_bytes(),
                        ))))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

fn take_forwarded(seen: &Seen) -> Vec<String> {
    std::mem::take(&mut *seen.lock().expect("backend record"))
}

/// Resolves the machine key to the hub machine's identity and every other well-formed key
/// to one fixed identity, as the hub's `api_keys` rows would.
struct Keys {
    machine_hash: String,
}

impl KeyResolver for Keys {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        let (machine_id, key_id) = if key_hash == self.machine_hash {
            ("hub-machine", "machine-key")
        } else {
            ("machine-1", "key-1")
        };
        Box::pin(async move {
            Ok(Some(KeyIdentity {
                user_id: "user-1".into(),
                machine_id: machine_id.into(),
                key_id: key_id.into(),
            }))
        })
    }
}

/// A capability that is always live.
struct Live;

impl CapabilityLiveness for Live {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

/// The keys a door resolves: an ordinary API key and the machine key, as bearer values.
struct Bearers {
    key: String,
    machine: String,
}

impl Bearers {
    fn new() -> Self {
        Self {
            key: format!("Bearer {}", api_key_format::generate()),
            machine: format!("Bearer {}", api_key_format::generate()),
        }
    }

    fn resolver(&self) -> Arc<dyn KeyResolver> {
        let machine = self.machine.trim_start_matches("Bearer ");
        let parsed = api_key_format::parse(machine).expect("a well-formed machine key");
        Arc::new(Keys {
            machine_hash: api_key_format::hash(parsed),
        })
    }
}

fn door(
    backend: SocketAddr,
    bearers: &Bearers,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> FrontDoor {
    door_at(backend, bearers, PathBuf::new(), families, configure)
}

/// `door`, reading the machine key from the bootstrap file at `bootstrap`.
fn door_at(
    backend: SocketAddr,
    bearers: &Bearers,
    bootstrap: PathBuf,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), Some(bearers.resolver()), bootstrap)
            .expect("auth state"),
    );
    let state = configure(FrontDoorState::new(backend, BackendState::Down, auth));
    let table = RouteTable::new(families, &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

fn request(method: Method, path: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static(HOST));
    for (name, value) in pairs {
        headers.append(
            axum::http::HeaderName::from_bytes(name.as_bytes()).expect("a fixture header name"),
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .expect("a request");
    *request.headers_mut() = headers;
    request
}

/// The status a client saw and its body: a refusal's `code`, or the plain body.
async fn send_from(door: &FrontDoor, peer: &str, request: Request<Body>) -> (u16, String) {
    let peer: SocketAddr = peer.parse().expect("a fixture peer");
    let https = !peer.ip().to_canonical().is_loopback();
    let response = door.handle(request, peer, https).await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    let code = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| value.get("code").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or(body);
    (status, code)
}

/// The full JSON body a client saw.
async fn body_from(door: &FrontDoor, request: Request<Body>) -> (u16, Value) {
    let peer: SocketAddr = LOOPBACK_PEER.parse().expect("a fixture peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

fn served(caller: &str) -> ((u16, String), Vec<String>) {
    ((200, NATIVE.to_owned()), vec![caller.to_owned()])
}

fn refused(status: u16, code: &str) -> ((u16, String), Vec<String>) {
    ((status, code.to_owned()), Vec::new())
}

const ITEM: &str = "/api/local/item";

#[tokio::test]
async fn break_glass_at_the_door_admits_only_the_loopback_socket_peer() {
    let (backend, seen) = recording_backend().await;
    let bearers = Bearers::new();
    let family = Recorder::leak("local_break_glass", &["/api/local"], &[ITEM]);
    let claims = ClaimRecorder::leak();
    let home = CredentialHome::new(BREAK_GLASS);
    let with_home = door(backend, &bearers, &[family, claims], |state| {
        state.with_credential_home(home.path().to_owned())
    });
    let family_no_home = Recorder::leak("local_no_home", &["/api/local"], &[ITEM]);
    let without_home = door(backend, &bearers, &[family_no_home], |state| state);
    let glass = ("x-gobby-break-glass", BREAK_GLASS);
    let wrong = ("x-gobby-break-glass", "bg-not-the-credential");
    type Row<'a> = (
        &'a str,
        &'a FrontDoor,
        &'a str,
        &'a str,
        Vec<(&'a str, &'a str)>,
    );
    let rows: Vec<Row<'_>> = vec![
        (
            "ipv4 loopback",
            &with_home,
            LOOPBACK_PEER,
            ITEM,
            vec![glass],
        ),
        (
            "ipv6 loopback",
            &with_home,
            LOOPBACK_V6_PEER,
            ITEM,
            vec![glass],
        ),
        (
            "a forwarding header naming a remote peer is ignored",
            &with_home,
            LOOPBACK_PEER,
            ITEM,
            vec![glass, ("x-forwarded-for", REMOTE)],
        ),
        (
            "a remote peer forging a loopback forwarding header",
            &with_home,
            REMOTE_PEER,
            ITEM,
            vec![glass, ("x-forwarded-for", "127.0.0.1")],
        ),
        (
            "a wrong credential",
            &with_home,
            LOOPBACK_PEER,
            ITEM,
            vec![wrong],
        ),
        (
            "no credential home",
            &without_home,
            LOOPBACK_PEER,
            ITEM,
            vec![glass],
        ),
        (
            "a resolved key names the caller",
            &with_home,
            LOOPBACK_PEER,
            ITEM,
            vec![glass, ("authorization", &bearers.key)],
        ),
        (
            "break-glass before a class A cookie",
            &with_home,
            LOOPBACK_PEER,
            ITEM,
            vec![glass, ("cookie", EMPTY_COOKIE)],
        ),
        (
            "break-glass before an agent bearer",
            &with_home,
            LOOPBACK_PEER,
            ITEM,
            vec![glass, ("authorization", AGENT_BEARER)],
        ),
        (
            "an after-authenticate claim",
            &with_home,
            LOOPBACK_PEER,
            CLAIM_PATH,
            vec![glass],
        ),
    ];
    let mut observed = Vec::new();
    for (label, door, peer, path, pairs) in rows {
        let answer = send_from(door, peer, request(Method::GET, path, &pairs)).await;
        let mut handled = family.take_served();
        handled.extend(family_no_home.take_served());
        handled.extend(claims.take_served());
        observed.push((label, (answer, handled)));
    }
    assert!(take_forwarded(&seen).is_empty(), "every request is claimed");
    let expected = vec![
        ("ipv4 loopback", served(BREAK_GLASS_CALLER)),
        ("ipv6 loopback", served(BREAK_GLASS_CALLER)),
        (
            "a forwarding header naming a remote peer is ignored",
            served(BREAK_GLASS_CALLER),
        ),
        (
            "a remote peer forging a loopback forwarding header",
            refused(401, "missing_auth"),
        ),
        ("a wrong credential", refused(401, "missing_auth")),
        ("no credential home", refused(401, "missing_auth")),
        ("a resolved key names the caller", served(API_KEY)),
        (
            "break-glass before a class A cookie",
            served(BREAK_GLASS_CALLER),
        ),
        (
            "break-glass before an agent bearer",
            served(BREAK_GLASS_CALLER),
        ),
        ("an after-authenticate claim", served(BREAK_GLASS_CALLER)),
    ];
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn every_selector_beside_a_key_the_machine_key_or_break_glass_is_refused_403() {
    let (backend, seen) = recording_backend().await;
    let bearers = Bearers::new();
    let family = Recorder::leak("local_selectors", &["/api/local"], &[ITEM]);
    let home = CredentialHome::new(BREAK_GLASS);
    let door = door(backend, &bearers, &[family], |state| {
        state.with_credential_home(home.path().to_owned())
    });
    let glass = ("x-gobby-break-glass", BREAK_GLASS);
    let credentials: [(&str, Vec<(&str, &str)>); 4] = [
        ("api key", vec![("authorization", &bearers.key)]),
        ("machine key", vec![("authorization", &bearers.machine)]),
        ("break-glass", vec![glass]),
        (
            "break-glass and an api key",
            vec![glass, ("authorization", &bearers.key)],
        ),
    ];
    let refusal = json!({"error": SELECTOR_MESSAGE, "code": "session_requires_bound_credential"});
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (credential, pairs) in &credentials {
        for selector in SELECTORS {
            let mut pairs = pairs.clone();
            pairs.push(selector);
            let answer = body_from(&door, request(Method::GET, ITEM, &pairs)).await;
            let label = format!("{credential} with {}", selector.0);
            observed.push((label.clone(), answer, family.take_served()));
            expected.push((label, (403, refusal.clone()), Vec::new()));
        }
    }
    assert_eq!(observed.len(), 16);
    // An empty selector value is still a selector.
    let empty = body_from(
        &door,
        request(
            Method::GET,
            ITEM,
            &[("authorization", &bearers.key), ("x-gobby-session-id", "")],
        ),
    )
    .await;
    observed.push(("an empty selector".into(), empty, family.take_served()));
    expected.push(("an empty selector".into(), (403, refusal), Vec::new()));
    // The machine key with no selector is an API key like any other.
    let machine = body_from(
        &door,
        request(Method::GET, ITEM, &[("authorization", &bearers.machine)]),
    )
    .await;
    observed.push((
        "the machine key alone".into(),
        machine,
        family.take_served(),
    ));
    expected.push((
        "the machine key alone".into(),
        (200, Value::String(NATIVE.into())),
        vec![MACHINE_KEY.to_owned()],
    ));
    assert_eq!(observed, expected);
    assert!(take_forwarded(&seen).is_empty(), "every request is claimed");
}

/// `request`, with `authorization` sent as its exact bytes.
fn request_with_authorization(
    path: &str,
    authorization: &[u8],
    pairs: &[(&str, &str)],
) -> Request<Body> {
    let mut request = request(Method::GET, path, pairs);
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_bytes(authorization).expect("a fixture authorization"),
    );
    request
}

/// A bootstrap file whose contents the test rewrites between requests.
struct Bootstrap {
    dir: tempfile::TempDir,
}

impl Bootstrap {
    fn new(contents: &str) -> Self {
        let bootstrap = Self {
            dir: tempfile::tempdir().expect("a temporary gobby home"),
        };
        bootstrap.write(contents);
        bootstrap
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("bootstrap.yaml")
    }

    fn write(&self, contents: &str) {
        std::fs::write(self.path(), contents).expect("write the bootstrap file");
    }

    fn remove(&self) {
        std::fs::remove_file(self.path()).expect("remove the bootstrap file");
    }
}

#[tokio::test]
async fn a_selector_beside_the_machine_key_in_a_bearer_authenticate_does_not_resolve_is_refused_403()
 {
    let (backend, seen) = recording_backend().await;
    let bearers = Bearers::new();
    let family = Recorder::leak("local_machine_bearer", &["/api/local"], &[ITEM]);
    let machine = bearers.machine.trim_start_matches("Bearer ").to_owned();
    let bootstrap = Bootstrap::new(&format!("api_key: {machine}\n"));
    let door = door_at(backend, &bearers, bootstrap.path(), &[family], |state| {
        state
    });
    let tab = format!("Bearer\t{machine}").into_bytes();
    let mut no_break_space = b"Bearer\xa0".to_vec();
    no_break_space.extend_from_slice(machine.as_bytes());
    let trailing_tab = format!("Bearer\t{machine}\t").into_bytes();
    let other_key = format!("Bearer\t{}", api_key_format::generate()).into_bytes();
    let session = [SELECTORS[0]];
    let run = [SELECTORS[1]];
    let refusal = json!({"error": SELECTOR_MESSAGE, "code": "session_requires_bound_credential"});
    let invalid = json!({"error": admission::LOGIN_GUIDANCE, "code": "invalid_token"});
    type Row<'a> = (&'a str, &'a str, &'a [u8], &'a [(&'a str, &'a str)]);
    let rows: [Row<'_>; 6] = [
        ("the machine key after a tab", ITEM, &tab, &session),
        (
            "the machine key after a no-break space",
            ITEM,
            &no_break_space,
            &run,
        ),
        (
            "the machine key and a trailing tab is not the machine key",
            ITEM,
            &trailing_tab,
            &session,
        ),
        ("another key after a tab", ITEM, &other_key, &session),
        ("the machine key after a tab, no selector", ITEM, &tab, &[]),
        (
            "a path no family claims is forwarded",
            "/api/elsewhere",
            &tab,
            &session,
        ),
    ];
    let mut observed = Vec::new();
    for (label, path, authorization, pairs) in rows {
        let answer = body_from(
            &door,
            request_with_authorization(path, authorization, pairs),
        )
        .await;
        observed.push((label, answer, family.take_served(), take_forwarded(&seen)));
    }
    // The bootstrap file is read again for every request, and a key it cannot give
    // never matches.
    let mut fresh = Vec::new();
    for (label, change) in [
        (
            "another machine key",
            Some(format!("api_key: {}\n", api_key_format::generate())),
        ),
        ("no api_key", Some("bind_host: 127.0.0.1\n".to_owned())),
        ("invalid YAML", Some("api_key: [unclosed\n".to_owned())),
        ("no bootstrap file", None),
        (
            "the machine key again",
            Some(format!("api_key: {machine}\n")),
        ),
    ] {
        match change {
            Some(contents) => bootstrap.write(&contents),
            None => bootstrap.remove(),
        }
        let answer = body_from(&door, request_with_authorization(ITEM, &tab, &session)).await;
        fresh.push((label, answer, family.take_served()));
    }
    let no_handler: Vec<String> = Vec::new();
    let no_backend: Vec<String> = Vec::new();
    assert_eq!(
        observed,
        vec![
            (
                "the machine key after a tab",
                (403, refusal.clone()),
                no_handler.clone(),
                no_backend.clone(),
            ),
            (
                "the machine key after a no-break space",
                (403, refusal.clone()),
                no_handler.clone(),
                no_backend.clone(),
            ),
            (
                "the machine key and a trailing tab is not the machine key",
                (401, invalid.clone()),
                no_handler.clone(),
                no_backend.clone(),
            ),
            (
                "another key after a tab",
                (401, invalid.clone()),
                no_handler.clone(),
                no_backend.clone(),
            ),
            (
                "the machine key after a tab, no selector",
                (401, invalid.clone()),
                no_handler.clone(),
                no_backend.clone(),
            ),
            (
                "a path no family claims is forwarded",
                (200, Value::String(BACKEND.into())),
                no_handler.clone(),
                vec!["/api/elsewhere".to_owned()],
            ),
        ]
    );
    assert_eq!(
        fresh,
        vec![
            (
                "another machine key",
                (401, invalid.clone()),
                no_handler.clone()
            ),
            ("no api_key", (401, invalid.clone()), no_handler.clone()),
            ("invalid YAML", (401, invalid.clone()), no_handler.clone()),
            ("no bootstrap file", (401, invalid), no_handler.clone()),
            ("the machine key again", (403, refusal), no_handler),
        ]
    );
    assert!(take_forwarded(&seen).is_empty());
}

#[tokio::test]
async fn the_selector_refusal_follows_class_b_and_precedes_the_grant_check_and_class_a() {
    let (backend, seen) = recording_backend().await;
    let bearers = Bearers::new();
    let family = Recorder::leak(
        "local_order",
        &["/api/local", "/api/embeddings", "/api/auth/local", "/local"],
        &[
            ITEM,
            "/api/embeddings",
            "/api/auth/local/item",
            "/local/item",
        ],
    );
    let claims = ClaimRecorder::leak();
    let registry = Arc::new(BrowserTestingRegistry::new());
    let liveness: Arc<dyn CapabilityLiveness> = Arc::new(Live);
    let door = door(backend, &bearers, &[family, claims], |state| {
        state.with_browser_testing(BrowserTestingOwner::Native, Arc::clone(&registry), liveness)
    });
    let class_b = format!(
        "gobby_session={}",
        registry.mint(
            "user-1",
            &AgentClaims {
                kind: "agent_run".into(),
                session_id: "sess-1".into(),
                project_id: "proj-a".into(),
                machine_id: "machine-1".into(),
                agent_run_id: Some("run-1".into()),
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            },
        )
    );
    let forged_class_b = format!("gobby_session={BROWSER_COOKIE_PREFIX}forged");
    let key = ("authorization", bearers.key.as_str());
    let selector = ("x-gobby-session-id", "sess-1");
    type Row<'a> = (&'a str, Method, &'a str, Vec<(&'a str, &'a str)>);
    let rows: Vec<Row<'_>> = vec![
        ("a selector alone", Method::GET, ITEM, vec![selector]),
        (
            "a selector leaves a class A cookie to decide",
            Method::GET,
            ITEM,
            vec![selector, ("cookie", EMPTY_COOKIE)],
        ),
        (
            "the refusal precedes a class A cookie",
            Method::GET,
            ITEM,
            vec![selector, key, ("cookie", EMPTY_COOKIE)],
        ),
        (
            "a forged class B cookie decides first",
            Method::GET,
            ITEM,
            vec![selector, key, ("cookie", forged_class_b.as_str())],
        ),
        (
            "an admitted class B cookie decides first",
            Method::GET,
            ITEM,
            vec![selector, key, ("cookie", &class_b)],
        ),
        (
            "the refusal precedes the grant check",
            Method::POST,
            "/api/embeddings",
            vec![selector, key],
        ),
        (
            "the refusal at an after-authenticate claim",
            Method::GET,
            CLAIM_PATH,
            vec![selector, key],
        ),
        (
            "a public path is never authenticated",
            Method::GET,
            "/api/auth/local/item",
            vec![selector, key],
        ),
        (
            "an unprotected path passes the refused request through",
            Method::GET,
            "/local/item",
            vec![selector, key],
        ),
    ];
    let mut observed = Vec::new();
    for (label, method, path, pairs) in rows {
        let answer = send_from(&door, LOOPBACK_PEER, request(method, path, &pairs)).await;
        let mut handled = family.take_served();
        handled.extend(claims.take_served());
        observed.push((label, (answer, handled)));
    }
    assert!(take_forwarded(&seen).is_empty(), "every request is claimed");
    let selector_refusal = refused(403, "session_requires_bound_credential");
    let expected = vec![
        ("a selector alone", refused(401, "missing_auth")),
        (
            "a selector leaves a class A cookie to decide",
            refused(401, "session_invalid"),
        ),
        (
            "the refusal precedes a class A cookie",
            selector_refusal.clone(),
        ),
        (
            "a forged class B cookie decides first",
            refused(401, "session_invalid"),
        ),
        (
            "an admitted class B cookie decides first",
            served("browser_confined user-1 proj-a sess-1"),
        ),
        (
            "the refusal precedes the grant check",
            selector_refusal.clone(),
        ),
        (
            "the refusal at an after-authenticate claim",
            selector_refusal,
        ),
        (
            "a public path is never authenticated",
            served(UNAUTHENTICATED),
        ),
        (
            "an unprotected path passes the refused request through",
            served(UNAUTHENTICATED),
        ),
    ];
    assert_eq!(observed, expected);
}

/// The paths of Python's eleven grant routes.
const GRANT_PATHS: &[&str] = &[
    "/api/embeddings",
    "/api/embeddings/status",
    "/api/embeddings/doctor",
    "/api/llm/status",
    "/api/llm/generate",
    "/api/llm/chat/completions",
    "/api/voice/status",
    "/api/voice/transcribe",
    "/api/code-index/graph/clear",
    "/api/code-index/graph/rebuild",
    "/api/code-index/invalidate",
];

#[tokio::test]
async fn a_claimed_grant_route_is_refused_for_every_native_caller() {
    let (backend, seen) = recording_backend().await;
    let bearers = Bearers::new();
    let family = Recorder::leak(
        "local_grants",
        &[
            "/api/embeddings",
            "/api/llm",
            "/api/voice",
            "/api/code-index",
        ],
        GRANT_PATHS,
    );
    let home = CredentialHome::new(BREAK_GLASS);
    let door = door(backend, &bearers, &[family], |state| {
        state.with_credential_home(home.path().to_owned())
    });
    let key = ("authorization", bearers.key.as_str());
    type Row<'a> = (&'a str, Method, &'a str, Vec<(&'a str, &'a str)>);
    let rows: Vec<Row<'_>> = vec![
        ("an api key", Method::POST, "/api/embeddings", vec![key]),
        (
            "the machine key",
            Method::GET,
            "/api/embeddings/doctor",
            vec![("authorization", &bearers.machine)],
        ),
        (
            "break-glass",
            Method::POST,
            "/api/llm/generate",
            vec![("x-gobby-break-glass", BREAK_GLASS)],
        ),
        (
            "an api key presenting a grant",
            Method::GET,
            "/api/voice/status",
            vec![key, ("x-gobby-runtime-grant", "grant-token")],
        ),
        (
            "no credential",
            Method::POST,
            "/api/code-index/invalidate",
            vec![],
        ),
        (
            "an unverified agent bearer",
            Method::POST,
            "/api/code-index/graph/clear",
            vec![("authorization", AGENT_BEARER)],
        ),
        (
            "a refused class A cookie",
            Method::GET,
            "/api/llm/status",
            vec![("cookie", EMPTY_COOKIE)],
        ),
        (
            "another method on a grant path",
            Method::GET,
            "/api/embeddings",
            vec![key],
        ),
    ];
    let mut observed = Vec::new();
    for (label, method, path, pairs) in rows {
        let answer = send_from(&door, LOOPBACK_PEER, request(method, path, &pairs)).await;
        observed.push((label, (answer, family.take_served())));
    }
    assert!(take_forwarded(&seen).is_empty(), "every request is claimed");
    let expected = vec![
        ("an api key", refused(401, "missing_grant")),
        ("the machine key", refused(401, "missing_grant")),
        ("break-glass", refused(401, "missing_grant")),
        (
            "an api key presenting a grant",
            refused(401, "missing_grant"),
        ),
        ("no credential", refused(401, "missing_auth")),
        ("an unverified agent bearer", refused(401, "missing_auth")),
        ("a refused class A cookie", refused(401, "missing_auth")),
        ("another method on a grant path", served(API_KEY)),
    ];
    assert_eq!(observed, expected);
}

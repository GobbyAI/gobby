//! Admission of the agent-definition routes (`src/gobby/servers/routes/agents.py`), which the
//! templates family claims natively.
//!
//! Through the front door, an agent bearer never reaches a definition route: no row of the
//! capability matrix names one, so it is refused `route_not_permitted` before any liveness
//! read, as Python's middleware refuses it (`tests/servers/routes/test_agents_routes.py`,
//! `test_signed_spawned_agent_bearer_cannot_read_definition_credentials`). A credential whose
//! lookup cannot be made is the shared 503 and is never admitted. The break-glass operator
//! passes the gate and gets the typed unavailable while no handler serves the route, and is
//! never forwarded. Behind the front door, the family's own gate answers an admitted agent
//! with Python's 403 (`agents.py:138-144`) and hands back every refusal the front door made.
//! No family start hook runs here: the gate answers before any service exists, and no
//! refused request is forwarded.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
use gobby_core::admission::{
    ADMISSION_UNAVAILABLE, Admission, AgentClaims, Caller, LOGIN_GUIDANCE, REQUEST_REJECTED,
    Refusal,
};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::grant::{DirectConnections, managed_direct_grant};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::auth::{AuthState, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
#[cfg(unix)]
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};

#[cfg(unix)]
use crate::admission_local::{BREAK_GLASS, CredentialHome};
use crate::common;

#[path = "tpl_agent_http/reads.rs"]
mod reads;
#[path = "tpl_agent_http/writes.rs"]
mod writes;

const HOST: &str = "127.0.0.1:60887";
const PEER: &str = "127.0.0.1:4100";
#[cfg(unix)]
const KEY: [u8; 32] = [7; 32];
const SESSION: &str = "4a000000-0000-4000-8000-000000000001";
const PROJECT: &str = "4b000000-0000-4000-8000-000000000001";
const MACHINE: &str = "4c000000-0000-4000-8000-000000000001";
const RUN: &str = "4d000000-0000-4000-8000-000000000001";
/// A synthetic definition name and row id; no bundled definition is named.
const NAME: &str = "synthetic-definition";
const ID: &str = "6f000000-0000-4000-8000-000000000001";
/// Python's 403 detail for a principal that is not the operator (`agents.py:141-144`).
const DETAIL: &str = "Agent API tokens cannot access agent definitions";
/// How long a refused request is watched for a late backend dial.
const QUIET: Duration = Duration::from_millis(200);
/// The answer an admitted operator gets on a definition route no handler serves yet.
#[cfg(unix)]
const UNWIRED: &str = "definition_route_unavailable";

/// Every method and path the definition routes answer (`agents.py:181-581`, `:836`).
fn claimed() -> Vec<(Method, String)> {
    let base = "/api/agents/definitions";
    vec![
        (Method::GET, base.to_owned()),
        (Method::GET, format!("{base}/{NAME}/export")),
        (Method::GET, format!("{base}/{NAME}")),
        (Method::POST, base.to_owned()),
        (Method::PUT, format!("{base}/{ID}")),
        (Method::DELETE, format!("{base}/{ID}")),
        (Method::POST, format!("{base}/{ID}/restore")),
        (Method::PATCH, format!("{base}/{ID}/rules")),
        (Method::PATCH, format!("{base}/{ID}/rule-selectors")),
        (Method::PATCH, format!("{base}/{ID}/variables")),
        (Method::POST, format!("{base}/import/{NAME}")),
    ]
}

/// Routes beside the definition routes that the family must leave to Python: the run routes
/// of the same router and a near-miss prefix.
#[cfg(unix)]
fn beside() -> Vec<(Method, String)> {
    vec![
        (Method::GET, "/api/agents/running".to_owned()),
        (Method::GET, format!("/api/agents/runs/{RUN}")),
        (Method::POST, "/api/agents/cleanup".to_owned()),
        (Method::GET, "/api/agents/definitionsx".to_owned()),
    ]
}

/// Definition paths under a method no definition route serves, which Python answers.
fn unrouted() -> Vec<(Method, String)> {
    vec![
        (Method::PATCH, "/api/agents/definitions".to_owned()),
        (Method::GET, format!("/api/agents/definitions/{ID}/rules")),
    ]
}

/// The templates family, found in the daemon's registry by the shared route name.
fn templates() -> &'static dyn RouteFamily<FrontDoorState> {
    FAMILIES
        .iter()
        .copied()
        .find(|family| family.name() == gobby_templates::ROUTE_FAMILY)
        .expect("the templates family is registered in FAMILIES")
}

#[cfg(unix)]
fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch");
    i64::try_from(elapsed.as_secs()).expect("seconds fit in i64")
}

/// A live run token signed with the home's key.
#[cfg(unix)]
fn live_token() -> String {
    let token = mint_agent_token(
        &KEY,
        &AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat: now() - 60,
            exp: now() + 3600,
            agent_run_id: Some(RUN),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    format!("Bearer {token}")
}

/// The identity headers a bound run token presents.
#[cfg(unix)]
const BOUND: [(&str, &str); 3] = [
    ("x-gobby-project-id", PROJECT),
    ("x-gobby-session-id", SESSION),
    ("x-gobby-agent-run-id", RUN),
];

/// An agent authority under which [`RUN`] is live, or every read fails when `down`, counting
/// every read.
struct Authority {
    down: bool,
    reads: AtomicUsize,
}

impl Authority {
    fn arc(down: bool) -> Arc<Self> {
        Arc::new(Self {
            down,
            reads: AtomicUsize::new(0),
        })
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl AgentAuthority for Authority {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.down {
                return Err(AuthorityUnavailable);
            }
            Ok(claims.agent_run_id.as_deref() == Some(RUN))
        })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.down {
                return Err(AuthorityUnavailable);
            }
            Ok(None)
        })
    }
}

/// A key store whose every lookup fails.
struct DownKeys;

impl KeyResolver for DownKeys {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async { Err(anyhow::anyhow!("the key store is down")) })
    }
}

/// A front-door state over `backend` whose key store is down.
fn state(backend: SocketAddr) -> FrontDoorState {
    let resolver: Arc<dyn KeyResolver> = Arc::new(DownKeys);
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), Some(resolver), Default::default())
            .expect("auth state"),
    );
    FrontDoorState::new(backend, BackendState::Down, auth)
}

/// A front door with the templates family on `backend`, under the agent authority
/// `authority` and the key home `home`.
fn door(
    backend: SocketAddr,
    route: RouteBackend,
    home: &Path,
    authority: &Arc<Authority>,
) -> FrontDoor {
    let state = state(backend)
        .with_credential_home(home.to_owned())
        .with_agent_authority(Arc::clone(authority) as Arc<dyn AgentAuthority>);
    let routes = BTreeMap::from([(gobby_templates::ROUTE_FAMILY.to_owned(), route)]);
    let families = [templates()];
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

fn request(method: &Method, path: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::builder()
        .method(method.clone())
        .uri(path)
        .header("host", HOST)
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .expect("a request");
    for (name, value) in pairs {
        request.headers_mut().append(
            axum::http::HeaderName::from_bytes(name.as_bytes()).expect("a fixture header name"),
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    request
}

/// The status and body of an answer; a body that is not JSON reads as a string.
async fn read(response: Response<Body>) -> (u16, Value) {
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

fn peer() -> SocketAddr {
    PEER.parse().expect("a fixture peer")
}

async fn send(door: &FrontDoor, request: Request<Body>) -> (u16, Value) {
    read(door.handle(request, peer(), false).await).await
}

/// One front-door row: its label, the door, the request headers and the expected answer.
type DoorRow<'a> = (
    &'a str,
    &'a FrontDoor,
    Vec<(&'a str, &'a str)>,
    (u16, Value),
);

/// The family's own answer to `request`, which carries the admission under test.
async fn gate(state: &FrontDoorState, request: Request<Body>) -> (u16, Value) {
    let label = format!("{} {}", request.method(), request.uri());
    match templates().serve_claim(state, peer(), request).await {
        Err(response) => read(response).await,
        Ok(_) => panic!("{label}: the family answers every request it claims"),
    }
}

fn claims() -> AgentClaims {
    AgentClaims {
        kind: "agent_run".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: MACHINE.into(),
        agent_run_id: Some(RUN.into()),
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    }
}

fn agent() -> Admission {
    Admission::Admitted(Caller::Agent(claims()))
}

/// A runtime grant admitted with `bearer` as the credential that presented it.
fn runtime_grant(bearer: GrantBearer) -> Admission {
    let grant = managed_direct_grant(
        PROJECT,
        MACHINE,
        &DirectConnections::postgres("postgresql://fixture@127.0.0.1:1/fixture"),
    );
    Admission::Admitted(Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
        principal: grant.principal.clone(),
        grant,
        bearer,
    })))
}

/// The shared 503 a credential gets when its lookup cannot be made.
fn lookup_unavailable() -> (u16, Value) {
    (
        503,
        json!({"error": "API key resolver unavailable", "code": "key_resolver_unavailable"}),
    )
}

fn refused(status: u16, message: &str, code: &str) -> (u16, Value) {
    (status, json!({"error": message, "code": code}))
}

#[tokio::test]
async fn agent_definition_routes_refuse_agent_credentials_and_unavailable_authority() {
    let (backend, dialed) = common::recording_listener(SocketAddr::from(([127, 0, 0, 1], 0))).await;
    let not_permitted = refused(401, REQUEST_REJECTED, "route_not_permitted");

    #[cfg(unix)]
    let home = CredentialHome::new(BREAK_GLASS);
    #[cfg(not(unix))]
    let home = tempfile::tempdir().expect("a temporary Gobby home");
    #[cfg(unix)]
    write_capability_signing_key(home.path(), &KEY).expect("write the signing key");
    let live = Authority::arc(false);
    #[cfg(unix)]
    let down = Authority::arc(true);
    let native = door(backend, RouteBackend::Native, home.path(), &live);
    #[cfg(unix)]
    let native_down = door(backend, RouteBackend::Native, home.path(), &down);
    #[cfg(unix)]
    let token = live_token();
    #[cfg(unix)]
    let agent_headers = [BOUND.as_slice(), &[("authorization", token.as_str())]].concat();
    let api_key = format!("Bearer {}", api_key_format::generate());

    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (method, path) in claimed() {
        let rows: &[DoorRow<'_>] = &[
            #[cfg(unix)]
            (
                "the break-glass operator reaches the gate and no handler yet",
                &native,
                vec![("x-gobby-break-glass", BREAK_GLASS)],
                refused(503, REQUEST_REJECTED, UNWIRED),
            ),
            #[cfg(unix)]
            (
                "a live agent bearer is off the capability matrix",
                &native,
                agent_headers.clone(),
                not_permitted.clone(),
            ),
            #[cfg(unix)]
            (
                "an agent bearer under an unavailable authority is still off the matrix",
                &native_down,
                agent_headers.clone(),
                not_permitted.clone(),
            ),
            (
                "an API key whose lookup cannot be made",
                &native,
                vec![("authorization", api_key.as_str())],
                lookup_unavailable(),
            ),
            (
                "a session cookie with no verifier to look it up",
                &native,
                vec![("cookie", "gobby_session=class-a-live")],
                lookup_unavailable(),
            ),
        ];
        for (label, front, pairs, answer) in rows.iter().cloned() {
            let row = format!("{method} {path}: {label}");
            observed.push((
                row.clone(),
                send(front, request(&method, &path, &pairs)).await,
            ));
            expected.push((row, answer));
        }
    }
    assert_eq!(observed, expected);
    common::assert_never_dialed(&dialed, QUIET).await;
    assert_eq!(live.reads(), 0, "a matrix miss reads no liveness");
    #[cfg(unix)]
    assert_eq!(down.reads(), 0, "a matrix miss reads no liveness");

    // Behind the front door the gate answers every claimed route itself: Python's 403 for an
    // admitted agent, the front door's own refusal handed back, the login guidance for a
    // caller the front door did not authenticate, and the shared 503 for a request the front
    // door never admitted. Python's guard alone would give a rejected or missing credential
    // its 403, but Python's auth middleware refuses both first with the same 401s
    // (`src/gobby/servers/auth_service.py:358`), so the HTTP answers match. An agent renewal
    // gets the agent's 403. A runtime grant cannot reach these routes, since the family binds
    // no grant row; the gate refuses one whatever credential presented it, so a grant
    // presented by break-glass gets the 403 too, a fail-closed answer on an unreachable state.
    let gate_state = state(backend);
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (method, path) in claimed() {
        let rows: [(&str, Option<Admission>, (u16, Value)); 8] = [
            (
                "an admitted agent",
                Some(agent()),
                (403, json!({"detail": DETAIL})),
            ),
            (
                "an agent renewal",
                Some(Admission::Admitted(Caller::AgentRenewal(claims()))),
                (403, json!({"detail": DETAIL})),
            ),
            (
                "a runtime grant presented by an agent",
                Some(runtime_grant(GrantBearer::Agent(claims()))),
                (403, json!({"detail": DETAIL})),
            ),
            (
                "a runtime grant presented by break-glass, fail closed on an unreachable state",
                Some(runtime_grant(GrantBearer::BreakGlass)),
                (403, json!({"detail": DETAIL})),
            ),
            (
                "an unavailable lookup",
                Some(Admission::Rejected(Refusal {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: Some("key_resolver_unavailable"),
                    message: "API key resolver unavailable".into(),
                })),
                lookup_unavailable(),
            ),
            (
                "a refused agent bearer",
                Some(Admission::Rejected(Refusal::new(
                    StatusCode::UNAUTHORIZED,
                    Some("route_not_permitted"),
                ))),
                not_permitted.clone(),
            ),
            (
                "an unauthenticated caller",
                Some(Admission::Unauthenticated),
                refused(401, LOGIN_GUIDANCE, "missing_auth"),
            ),
            (
                "no admission at all",
                None,
                refused(503, REQUEST_REJECTED, ADMISSION_UNAVAILABLE),
            ),
        ];
        for (label, admission, answer) in rows {
            let mut admitted = request(&method, &path, &[]);
            if let Some(admission) = admission {
                admitted.extensions_mut().insert(admission);
            }
            let row = format!("{method} {path}: {label}");
            observed.push((row.clone(), gate(&gate_state, admitted).await));
            expected.push((row, answer));
        }
    }
    assert_eq!(observed, expected);
    common::assert_never_dialed(&dialed, QUIET).await;

    // The routes beside them stay Python's: each reaches the backend with an agent bearer, which
    // the front door would have refused had the family claimed the route. A definition path
    // under a method no definition route serves is Python's as well, for a caller the gate
    // would refuse; it carries no credential, since a claim row matches by path prefix and a
    // credential there is admitted before the family sees the route. Every definition route
    // stays Python's while the family keeps its default backend.
    #[cfg(unix)]
    let proxied = door(backend, RouteBackend::Proxy, home.path(), &live);
    let mut forwarded = Vec::new();
    for (front, routes, pairs) in [
        #[cfg(unix)]
        (&native, beside(), agent_headers.clone()),
        (&native, unrouted(), Vec::new()),
        #[cfg(unix)]
        (&proxied, claimed(), agent_headers.clone()),
    ] {
        for (method, path) in routes {
            let answer = send(front, request(&method, &path, &pairs)).await;
            forwarded.push((format!("{method} {path}"), answer));
        }
    }
    let total = unrouted().len();
    #[cfg(unix)]
    let total = total + beside().len() + claimed().len();
    let recorded = (200, Value::String("recorded".into()));
    assert!(
        forwarded.iter().all(|(_, answer)| *answer == recorded),
        "every unclaimed route is forwarded: {forwarded:?}"
    );
    assert_eq!(dialed.load(Ordering::SeqCst), total, "one dial per forward");
}

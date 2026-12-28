//! The hub side of `POST /api/nodes/admission`, through the front door, and the node's
//! transport to it.
//!
//! The Projects family claims the route. The outer caller must be a node's own key, and the
//! credential the node asks about travels in the body. Every refusal is asserted with the
//! status and code the front door answers. Counting fakes pin the refusals that make no
//! lookup; the real authority over the isolated test hub pins the API key and class A rows.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use axum::body::Body;
use axum::http::{Extensions, HeaderMap, Method, Request, StatusCode};
use bytes::Bytes;
use futures_util::stream;
use gobby_core::admission::{
    Admission, AgentClaims, ApiKeyIdentity, AuthorityUnavailable, Caller, ClassBLookup,
    Confinement, NODE_ADMISSION_PATH, NodeAdmissionAuthority, NodeAdmissionReply,
};
#[cfg(unix)]
use gobby_core::admission::{
    NodeAdmissionRequest, NodeAdmissionTransport, NodeCredential, NodeCredentialKind,
};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::browser::{
    BrowserTesting, BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
    SESSION_SECONDS,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::{
    AuthState, KeyIdentity, KeyResolver, PostgresKeyResolver, ResolveFuture,
};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
#[cfg(unix)]
use gobby_daemon::nodes::admission_api::HubAdmissionTransport;
use gobby_daemon::nodes::admission_api::HubNodeAdmission;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_projects::{PROJECTS, ProjectsFamily};
use serde_json::{Value, json};

use super::admission_cookie::run_database;
use super::common;
use super::node_support::fake_hub::FakeHub;

#[cfg(unix)]
#[path = "project_admission/checkout_cookies.rs"]
pub(crate) mod checkout_cookies;
#[cfg(unix)]
#[path = "project_admission/hub_cookies.rs"]
mod hub_cookies;

/// The hub's own machine: the machine the hub's own key is bound to.
const HUB: &str = "6a3c0f1e-0000-4000-8000-00000000000a";
/// A node's machine.
const NODE: &str = "6a3c0f1e-0000-4000-8000-00000000000b";
/// A machine whose row is deleted, which cascades its keys away.
const GONE: &str = "6a3c0f1e-0000-4000-8000-00000000000c";
/// The user every credential belongs to.
const USER: &str = "41000000-0000-4000-8000-000000000001";
/// The project every request names, which exists.
const PROJECT: &str = "51000000-0000-4000-8000-000000000001";
/// A second project, which exists and which no request for `PROJECT` may name.
const OTHER_PROJECT: &str = "51000000-0000-4000-8000-000000000002";
/// A project id no row holds.
const MISSING_PROJECT: &str = "51000000-0000-4000-8000-0000000000ff";
/// The session a class B cookie is bound to.
const SESSION: &str = "s-1";
/// The origin the default CORS policy allows.
const ORIGIN: &str = "http://localhost:5173";
/// The clock the native registry reads, in Unix seconds.
const NOW: f64 = 1_800_000_000.0;
/// The body cap, in bytes.
const CAP: usize = 16 * 1024;
/// The loopback peer every request arrives from.
const PEER: &str = "127.0.0.1:4000";

fn peer() -> SocketAddr {
    PEER.parse().expect("a loopback peer")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

/// A pool that never connects, for the paths that look nothing up.
fn lazy_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-project-admission-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("a lazy pool"),
    )
}

/// The outer resolver: each key's hash maps to its machine, and every other key is unknown.
/// `down` makes every lookup fail.
struct Keys {
    known: HashMap<String, KeyIdentity>,
    down: bool,
}

impl Keys {
    fn arc(known: &[(&String, &str)], down: bool) -> Arc<dyn KeyResolver> {
        let known = known
            .iter()
            .map(|(key, machine)| {
                let identity = KeyIdentity {
                    user_id: USER.into(),
                    machine_id: (*machine).into(),
                    key_id: format!("key-{}", api_key_format::hint(key)),
                };
                (api_key_format::hash(key), identity)
            })
            .collect();
        Arc::new(Self { known, down })
    }
}

impl KeyResolver for Keys {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            if self.down {
                return Err(anyhow!("the key store is down"));
            }
            Ok(self.known.get(key_hash).cloned())
        })
    }
}

/// A hub authority that counts every lookup. Its answers are fixed: no key, no session and
/// no class B cookie is known and every project exists. With
/// `down`, the key and session lookups fail.
#[derive(Default)]
struct Counting {
    down: bool,
    keys: AtomicUsize,
    sessions: AtomicUsize,
    class_b: AtomicUsize,
    projects: AtomicUsize,
}

impl Counting {
    fn arc(down: bool) -> (Arc<Self>, Arc<dyn NodeAdmissionAuthority>) {
        let counting = Arc::new(Self {
            down,
            ..Self::default()
        });
        let authority: Arc<dyn NodeAdmissionAuthority> = counting.clone();
        (counting, authority)
    }

    fn lookups(&self) -> usize {
        [&self.keys, &self.sessions, &self.class_b, &self.projects]
            .iter()
            .map(|count| count.load(Ordering::SeqCst))
            .sum()
    }
}

impl NodeAdmissionAuthority for Counting {
    fn resolve_api_key<'a>(
        &'a self,
        _sha256: &'a str,
    ) -> BoxFut<'a, Result<Option<ApiKeyIdentity>, AuthorityUnavailable>> {
        Box::pin(async move {
            self.keys.fetch_add(1, Ordering::SeqCst);
            if self.down {
                return Err(AuthorityUnavailable);
            }
            Ok(None)
        })
    }

    fn class_a_session<'a>(
        &'a self,
        _sha256: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            self.sessions.fetch_add(1, Ordering::SeqCst);
            if self.down {
                return Err(AuthorityUnavailable);
            }
            Ok(None)
        })
    }

    fn class_b<'a>(&'a self, _sha256: &'a str) -> BoxFut<'a, ClassBLookup> {
        Box::pin(async move {
            self.class_b.fetch_add(1, Ordering::SeqCst);
            ClassBLookup::OwnerPython
        })
    }

    fn project_live<'a>(
        &'a self,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            self.projects.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
    }
}

/// A liveness check with one fixed answer.
struct Live(bool);

impl CapabilityLiveness for Live {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, gobby_daemon::front_door::admission::agent::AuthorityUnavailable>>
    {
        let live = self.0;
        Box::pin(async move { Ok(live) })
    }
}

/// Agent claims for a class B session bound to `session` in `project`.
fn claims(session: &str, project: &str) -> AgentClaims {
    AgentClaims {
        kind: "session".into(),
        session_id: session.into(),
        project_id: project.into(),
        machine_id: NODE.into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    }
}

/// A native registry that reads `now` as its clock, which a test may move.
fn registry(now: &Arc<Mutex<f64>>) -> Arc<BrowserTestingRegistry> {
    let clock = Arc::clone(now);
    Arc::new(BrowserTestingRegistry::with_clock(Arc::new(move || {
        *clock.lock().expect("the clock")
    })))
}

fn fresh_clock() -> Arc<Mutex<f64>> {
    Arc::new(Mutex::new(NOW))
}

/// The native class B decision of a registry, with a liveness check of `live`.
fn native_browser(registry: &Arc<BrowserTestingRegistry>, live: bool) -> BrowserTesting {
    BrowserTesting::Native {
        registry: Arc::clone(registry),
        liveness: Arc::new(Live(live)),
    }
}

/// The real hub authority over `keys`, with class B decided by `browser`.
fn hub_authority(
    keys: Arc<dyn KeyResolver>,
    pool: Arc<Pool>,
    browser: BrowserTesting,
) -> Arc<dyn NodeAdmissionAuthority> {
    Arc::new(HubNodeAdmission::new(Some(keys), pool, browser))
}

/// A Gobby home whose `machine_id` is `machine`, or that holds none.
fn machine_home(machine: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a Gobby home");
    if let Some(machine) = machine {
        std::fs::write(dir.path().join("machine_id"), machine).expect("write machine_id");
    }
    dir
}

/// The family context the Projects family starts with, carrying `authority` when given and
/// the Gobby home `home`.
fn context(authority: Option<Arc<dyn NodeAdmissionAuthority>>, home: &Path) -> FamilyContext {
    context_with_pool(authority, home, None)
}

fn context_with_pool(
    authority: Option<Arc<dyn NodeAdmissionAuthority>>,
    home: &Path,
    serve_pool: Option<Arc<Pool>>,
) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = ContextExtensions::new();
    if let Some(authority) = authority {
        extensions.insert(authority);
    }
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool,
        config,
        home: home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    })
}

/// A Projects family started with `authority` in its context, as the daemon starts it, in a
/// home whose `machine_id` is `HUB`.
async fn started(authority: Option<Arc<dyn NodeAdmissionAuthority>>) -> &'static ProjectsFamily {
    started_in(authority, Some(HUB)).await
}

/// A Projects family started with `authority` in its context, in a home whose `machine_id` is
/// `machine`, or that holds none. The family reads the machine once at start, so the home is
/// removed when the start returns.
async fn started_in(
    authority: Option<Arc<dyn NodeAdmissionAuthority>>,
    machine: Option<&str>,
) -> &'static ProjectsFamily {
    let home = machine_home(machine);
    let family: &'static ProjectsFamily = Box::leak(Box::new(ProjectsFamily::new()));
    <ProjectsFamily as RouteFamily<FrontDoorState>>::start(
        family,
        &context(authority, home.path()),
    )
    .await
    .expect("the Projects family starts");
    family
}

/// A front door over `backend`: the outer resolver `keys`, the hub authority `authority`,
/// the Projects family on Native when `native`, and the rest of the state from `configure`.
async fn build_door(
    backend: SocketAddr,
    keys: Arc<dyn KeyResolver>,
    authority: Option<Arc<dyn NodeAdmissionAuthority>>,
    native: bool,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> FrontDoor {
    let family = started(authority).await;
    door_for_family(family, backend, keys, native, configure)
}

fn door_for_family(
    family: &'static ProjectsFamily,
    backend: SocketAddr,
    keys: Arc<dyn KeyResolver>,
    native: bool,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), Some(keys), Default::default()).expect("auth state"),
    );
    let state = configure(FrontDoorState::new(backend, BackendState::Down, auth));
    let routes = if native {
        BTreeMap::from([("projects".to_owned(), RouteBackend::Native)])
    } else {
        BTreeMap::new()
    };
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [family];
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

/// A front door with the Projects family on Native and the code defaults for the rest.
async fn native_door(
    backend: SocketAddr,
    keys: Arc<dyn KeyResolver>,
    authority: Option<Arc<dyn NodeAdmissionAuthority>>,
) -> FrontDoor {
    build_door(backend, keys, authority, true, |state| state).await
}

/// A status, its headers and its JSON body; a body that is not JSON reads as null.
struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Answer {
    fn code(&self) -> Option<&str> {
        self.body.get("code").and_then(Value::as_str)
    }
}

async fn read_answer(response: axum::http::Response<Body>) -> Answer {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("a readable answer");
    Answer {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn send(door: &FrontDoor, request: Request<Body>) -> Answer {
    read_answer(door.handle(request, peer(), false).await).await
}

/// A `POST /api/nodes/admission` with an optional bearer, extra headers and a body.
fn post(bearer: Option<&String>, extra: &[(&str, &str)], body: impl Into<Body>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(NODE_ADMISSION_PATH)
        .header("content-type", "application/json");
    if let Some(key) = bearer {
        builder = builder.header("authorization", format!("Bearer {key}"));
    }
    for (name, value) in extra {
        builder = builder.header(*name, *value);
    }
    builder.body(body.into()).expect("a request")
}

/// The question a node asks the hub about one credential, as JSON text.
fn ask(kind: &str, sha256: &str, operation: &str, project: &str) -> String {
    json!({
        "credential": {"kind": kind, "sha256": sha256},
        "operation": operation,
        "project_id": project,
    })
    .to_string()
}

/// The refused reply the hub gives a node, naming the node's machine.
fn refused_reply() -> Value {
    json!({"admitted": false, "machine_id": NODE})
}

/// Asserts a refusal with its status and code.
fn assert_refusal(answer: &Answer, status: u16, code: &str) {
    assert_eq!(answer.status.as_u16(), status, "status of {}", answer.body);
    assert_eq!(answer.code(), Some(code), "code of {}", answer.body);
}

/// Asserts the hub's admitted reply, with exactly these fields, which the node decodes.
fn assert_admitted(answer: &Answer, expected: Value) {
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(answer.body, expected);
    assert!(
        matches!(
            NodeAdmissionReply::decode(answer.body.to_string().as_bytes()),
            Some(NodeAdmissionReply::Admitted(_))
        ),
        "the node decodes the reply: {}",
        answer.body
    );
}

/// Asserts the hub's refused reply: 200 with `admitted` false and the node's machine.
fn assert_refused_reply(answer: &Answer) {
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(answer.body, refused_reply());
    assert_eq!(
        NodeAdmissionReply::decode(answer.body.to_string().as_bytes()),
        Some(NodeAdmissionReply::Refused)
    );
}

/// The admitted reply for a credential of `class`, belonging to `user`.
fn admitted(class: &str, user: Option<&str>, project: &str, session: Option<&str>) -> Value {
    json!({
        "admitted": true,
        "class": class,
        "user_id": user,
        "project_id": project,
        "session_id": session,
        "machine_id": NODE,
    })
}

/// The answer carries the allowed origin the default CORS policy names.
fn assert_cors(answer: &Answer) {
    assert_eq!(
        answer
            .headers
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some(ORIGIN),
        "CORS decorates the front door's own answer"
    );
}

/// A fake hub that serves the front door's proxied requests, recording each one.
async fn proxied_backend() -> (FakeHub, SocketAddr) {
    let hub = FakeHub::start().await.expect("a stub backend");
    let addr: SocketAddr = hub
        .origin
        .trim_start_matches("http://")
        .parse()
        .expect("the stub backend's address");
    (hub, addr)
}

/// Seeds the run database with the machines, projects and keys the credential cases use.
/// Each key is `(key, machine, revoked)`.
fn seed(client: &mut postgres::Client, keys: &[(&String, &str, bool)]) {
    for machine in [HUB, NODE, GONE] {
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
                &[&machine, &USER],
            )
            .expect("insert a machine");
    }
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'Fixture'), \
             ($2::text::uuid, 'Other')",
            &[&PROJECT, &OTHER_PROJECT],
        )
        .expect("insert the projects");
    for (key, machine, revoked) in keys {
        client
            .execute(
                "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label, revoked_at) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, 'fixture', \
                 CASE WHEN $5 THEN now() END)",
                &[
                    &USER,
                    machine,
                    &api_key_format::hash(key),
                    &api_key_format::hint(key),
                    revoked,
                ],
            )
            .expect("insert a key");
    }
}

/// Inserts a class A session row for `token` that expires `offset` from now.
fn insert_session(client: &mut postgres::Client, token: &str, offset: &str) {
    client
        .execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at) \
             VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + $3::text::interval)",
            &[&USER, &token_hash(token), &offset],
        )
        .expect("insert the session row");
}

/// The real authority over the run database's pool, with the outer resolver shared.
fn database_door(run_url: &str) -> (Arc<Pool>, Arc<dyn KeyResolver>) {
    let pool = Arc::new(
        Pool::build(
            run_url,
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-project-admission-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool"),
    );
    let keys: Arc<dyn KeyResolver> = Arc::new(PostgresKeyResolver::new(Arc::clone(&pool)));
    (pool, keys)
}

#[test]
fn hub_binds_checkout_only_for_the_admitted_machine_and_project() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    let node_key = api_key_format::generate();
    let inner_key = api_key_format::generate();
    seed(
        &mut client,
        &[(&node_key, NODE, false), (&inner_key, HUB, false)],
    );
    let local_root = "/fixture/node-checkout";
    client
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES
             ($1::text::uuid, $2::text::uuid, $3),
             ($4::text::uuid, $2::text::uuid, '/fixture/hub-checkout'),
             ($4::text::uuid, $5::text::uuid, '/fixture/foreign-checkout')",
            &[&NODE, &PROJECT, &local_root, &HUB, &OTHER_PROJECT],
        )
        .expect("register matching and foreign checkouts");

    let home = machine_home(Some(HUB));
    let (pool, keys) = database_door(run.url());
    let authority = hub_authority(Arc::clone(&keys), Arc::clone(&pool), BrowserTesting::Python);
    runtime().block_on(async {
        let family: &'static ProjectsFamily = Box::leak(Box::new(ProjectsFamily::new()));
        <ProjectsFamily as RouteFamily<FrontDoorState>>::start(
            family,
            &context_with_pool(Some(authority), home.path(), Some(Arc::clone(&pool))),
        )
        .await
        .expect("start native Projects with the isolated hub pool");
        let door = door_for_family(family, peer(), keys, true, |state| state);
        let digest = api_key_format::hash(&inner_key);
        let question = |operation: &str, project: &str| {
            post(
                Some(&node_key),
                &[],
                ask("api_key", &digest, operation, project),
            )
        };
        for operation in ["files.tree", "files.read", "files.image"] {
            let mut expected = admitted("operator", Some(USER), PROJECT, None);
            expected["checkout"] = json!({"root_path": local_root});
            assert_admitted(&send(&door, question(operation, PROJECT)).await, expected);
        }
        assert_admitted(
            &send(&door, question("files.git_status", PROJECT)).await,
            admitted("operator", Some(USER), PROJECT, None),
        );
        assert_admitted(
            &send(&door, question("files.read", OTHER_PROJECT)).await,
            admitted("operator", Some(USER), OTHER_PROJECT, None),
        );
        let db = pool.get().await.expect("acquire the fixture database");
        db.execute(
            "DELETE FROM project_checkouts WHERE machine_id = $1::text::uuid
             AND project_id = $2::text::uuid",
            &[&HUB, &OTHER_PROJECT],
        )
        .await
        .expect("remove the foreign registration");
        assert_admitted(
            &send(&door, question("files.read", OTHER_PROJECT)).await,
            admitted("operator", Some(USER), OTHER_PROJECT, None),
        );
        db.execute(
            "UPDATE projects SET deleted_at = now() WHERE id = $1::text::uuid",
            &[&PROJECT],
        )
        .await
        .expect("mark the project deleted while its checkout remains");
        let deleted = send(&door, question("files.read", PROJECT)).await;
        assert_refusal(&deleted, 404, "project_not_found");
        assert!(deleted.body.get("checkout").is_none());
    });
}

#[test]
fn credentials_match_python() {
    let rt = runtime();
    rt.block_on(async {
        let node_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE)], false);
        let (counting, authority) = Counting::arc(false);
        let door = native_door(
            "127.0.0.1:1".parse().expect("an address"),
            keys,
            Some(authority),
        )
        .await;

        // No credential: the protected prefix refuses before the claim runs.
        let answer = send(
            &door,
            post(None, &[], ask("api_key", "ab", "files.read", PROJECT)),
        )
        .await;
        assert_refusal(&answer, 401, "missing_auth");

        // Forged identity headers name a machine the key does not, and count for nothing.
        let forged = [
            ("x-gobby-user-id", USER),
            ("x-gobby-machine-id", HUB),
            ("x-gobby-key-id", "forged"),
        ];
        let answer = send(
            &door,
            post(None, &forged, ask("api_key", "ab", "files.read", PROJECT)),
        )
        .await;
        assert_refusal(&answer, 401, "missing_auth");

        // A key the resolver does not know.
        let unknown = api_key_format::generate();
        let answer = send(
            &door,
            post(
                Some(&unknown),
                &[],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 401, "missing_auth");

        // A key whose lookup cannot be made.
        let down = native_door(
            "127.0.0.1:1".parse().expect("an address"),
            Keys::arc(&[(&node_key, NODE)], true),
            Some(Counting::arc(false).1),
        )
        .await;
        let answer = send(
            &down,
            post(
                Some(&node_key),
                &[],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 503, "key_resolver_unavailable");

        // A session selector beside the key names a session the key cannot bind.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[("x-gobby-session-id", SESSION)],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 403, "session_requires_bound_credential");

        // A bare bearer is missing its credential; an agent bearer with no agent authority is
        // not a credential this daemon can check.
        let answer = send(
            &door,
            post(
                None,
                &[("authorization", "Bearer")],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 401, "missing_auth");
        let agent = "Bearer gobby-agent-v1.eyJraW5kIjoic2Vzc2lvbiJ9.c2ln";
        let answer = send(
            &door,
            post(
                None,
                &[("authorization", agent)],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 401, "invalid_token");

        assert_eq!(counting.lookups(), 0, "no refusal above looked anything up");
    });

    let Some((run, mut client)) = run_database() else {
        return;
    };
    let node_key = api_key_format::generate();
    let inner_key = api_key_format::generate();
    let revoked_key = api_key_format::generate();
    let gone_key = api_key_format::generate();
    let hub_key = api_key_format::generate();
    seed(
        &mut client,
        &[
            (&node_key, NODE, false),
            (&inner_key, NODE, false),
            (&revoked_key, NODE, true),
            (&gone_key, GONE, false),
            (&hub_key, HUB, false),
        ],
    );
    insert_session(&mut client, "class-a-live", "1 hour");
    insert_session(&mut client, "class-a-expired", "-1 hour");
    // Deleting the machine cascades its key away, so the gone key is unknown to the resolver.
    client
        .execute("DELETE FROM machines WHERE id = $1::text::uuid", &[&GONE])
        .expect("delete the machine whose key cascades");
    let (pool, keys) = database_door(run.url());
    let authority = hub_authority(Arc::clone(&keys), Arc::clone(&pool), BrowserTesting::Python);
    let sessions = Arc::new(SessionCookieVerifier::new(Arc::clone(&pool)));
    rt.block_on(async {
        let door = build_door(
            "127.0.0.1:1".parse().expect("an address"),
            keys,
            Some(authority),
            true,
            move |state| state.with_session_cookies(sessions),
        )
        .await;
        let inner = api_key_format::hash(&inner_key);

        // A live inner key is admitted as the operator of its user.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask("api_key", &inner, "files.read", PROJECT),
            ),
        )
        .await;
        assert_admitted(&answer, admitted("operator", Some(USER), PROJECT, None));
        // A revoked inner key and an unknown one are not admitted.
        for key in [&revoked_key, &api_key_format::generate()] {
            let answer = send(
                &door,
                post(
                    Some(&node_key),
                    &[],
                    ask("api_key", &api_key_format::hash(key), "files.read", PROJECT),
                ),
            )
            .await;
            assert_refused_reply(&answer);
        }
        // A live inner key for a project no row holds is a 404.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask("api_key", &inner, "files.read", MISSING_PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 404, "project_not_found");

        // A revoked outer key and an outer key whose machine row is gone are unknown keys.
        for key in [&revoked_key, &gone_key] {
            let answer = send(
                &door,
                post(
                    Some(key),
                    &[],
                    ask("api_key", &inner, "files.read", PROJECT),
                ),
            )
            .await;
            assert_refusal(&answer, 401, "missing_auth");
        }
        // The hub's own key is a node credential for no one.
        let answer = send(
            &door,
            post(
                Some(&hub_key),
                &[],
                ask("api_key", &inner, "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 403, "node_credential_required");

        // A class A cookie inside the body: a live session is admitted as the browser, and an
        // expired one is not.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask(
                    "session_cookie",
                    &token_hash("class-a-live"),
                    "files.read",
                    PROJECT,
                ),
            ),
        )
        .await;
        assert_admitted(&answer, admitted("browser", Some(USER), PROJECT, None));
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask(
                    "session_cookie",
                    &token_hash("class-a-expired"),
                    "files.read",
                    PROJECT,
                ),
            ),
        )
        .await;
        assert_refused_reply(&answer);
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask(
                    "session_cookie",
                    &token_hash("class-a-live"),
                    "files.read",
                    MISSING_PROJECT,
                ),
            ),
        )
        .await;
        assert_refusal(&answer, 404, "project_not_found");

        // A class A cookie no session row holds is not admitted, as an expired or revoked one is.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask(
                    "session_cookie",
                    &token_hash("class-a-never-inserted"),
                    "files.read",
                    PROJECT,
                ),
            ),
        )
        .await;
        assert_refused_reply(&answer);

        // A live class A cookie on the outer request is a browser, not a node: refused before
        // any lookup on the authority.
        let live = "gobby_session=class-a-live".to_owned();
        let answer = send(
            &door,
            post(
                None,
                &[("cookie", live.as_str())],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 403, "node_credential_required");
        // An expired class A cookie on the outer request is refused as an expired session.
        let expired = "gobby_session=class-a-expired".to_owned();
        let answer = send(
            &door,
            post(
                None,
                &[("cookie", expired.as_str())],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 401, "session_invalid");
    });
}

#[test]
fn python_loss_never_weakens_cookie_admission() {
    let rt = runtime();
    rt.block_on(async {
        // The backend is down: every answer below is the front door's own.
        let down_backend = common::refused_addr().await;
        let node_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE)], false);

        // With no hub authority a node key fails closed, without a proxy.
        let door = native_door(down_backend, keys.clone(), None).await;
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 503, "admission_unavailable");
        assert!(answer.body.get("checkout").is_none());

        // A class A cookie with no session verifier is a lookup that cannot be made.
        let cookie = "gobby_session=class-a-live".to_owned();
        let answer = send(
            &door,
            post(
                None,
                &[("cookie", cookie.as_str())],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 503, "key_resolver_unavailable");

        // A class A cookie whose verifier cannot reach its pool is refused natively as well.
        let verifier = Arc::new(SessionCookieVerifier::new(lazy_pool()));
        let (_counting, authority) = Counting::arc(false);
        let door = build_door(down_backend, keys, Some(authority), true, move |state| {
            state.with_session_cookies(verifier)
        })
        .await;
        let answer = send(
            &door,
            post(
                None,
                &[("cookie", cookie.as_str())],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 503, "key_resolver_unavailable");
    });
}

#[test]
#[cfg(unix)]
fn projects_compare_user_put_proxies_once_and_verifies_stored_bytes() {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    use gobby_daemon::front_door::compare::{CompareLog, log_path};

    runtime().block_on(async {
        let (hub, backend) = proxied_backend().await;
        let path = "/api/hub/user";
        let content = "  prepared profile\n";
        let payload = json!({"content": content});
        hub.script(path, vec![(StatusCode::OK, payload.clone())]);

        let home = machine_home(None);
        let home = home.path().canonicalize().unwrap();
        let files = home.join("files");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&files)
            .unwrap();
        std::fs::write(
            home.join("bootstrap.yaml"),
            format!(
                "datastore_mode: local\nfiles_home: {}\n",
                serde_json::to_string(files.to_str().unwrap()).unwrap(),
            ),
        )
        .unwrap();
        let profile = files.join("USER.md");
        std::fs::write(&profile, content).unwrap();
        let inode = std::fs::metadata(&profile).unwrap().ino();
        let family: &'static ProjectsFamily = Box::leak(Box::new(ProjectsFamily::new()));
        <ProjectsFamily as RouteFamily<FrontDoorState>>::start(family, &context(None, &home))
            .await
            .unwrap();

        let key = api_key_format::generate();
        let keys = Keys::arc(&[(&key, NODE)], false);
        let auth =
            Arc::new(AuthState::new("boot-secret".into(), Some(keys), Default::default()).unwrap());
        let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
        state.compare_log = Some(Arc::new(CompareLog::open(&home).unwrap()));
        let routes = BTreeMap::from([("projects".to_owned(), RouteBackend::Compare)]);
        let table = RouteTable::new(&[family], &routes, &state);
        let door = FrontDoor::new(state, table);
        let request = Request::builder()
            .method(Method::PUT)
            .uri(path)
            .header("authorization", format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();

        let answer = send(&door, request).await;
        assert_eq!((answer.status, answer.body), (StatusCode::OK, payload));
        assert_eq!(hub.requests().len(), 1, "Compare replayed the request");
        assert_eq!(std::fs::read(&profile).unwrap(), content.as_bytes());
        assert_eq!(std::fs::metadata(&profile).unwrap().ino(), inode);
        let log = std::fs::read_to_string(log_path(&home)).unwrap();
        let record: Value = serde_json::from_str(log.trim()).unwrap();
        assert_eq!(record["outcome"], "verified");
        assert_eq!(record["path"], path);
        assert!(!log.contains(content.trim()));
    });
}

#[test]
fn projects_hub_mutations_refuse_browser_before_polling_the_body() {
    runtime().block_on(async {
        let (hub, backend) = proxied_backend().await;
        let registry = registry(&fresh_clock());
        let live = registry.mint(USER, &claims(SESSION, PROJECT));
        let cookie = format!("gobby_session={live}");
        let keys = Keys::arc(&[], false);
        let door = build_door(backend, keys, None, true, move |state| {
            state.with_browser_testing(BrowserTestingOwner::Native, registry, Arc::new(Live(true)))
        })
        .await;

        for (method, uri) in [
            (Method::PUT, "/api/hub/user"),
            (Method::POST, "/api/hub/chat/attachments"),
            (
                Method::DELETE,
                "/api/hub/chat/attachments/51000000-0000-4000-8000-000000000019",
            ),
        ] {
            let polls = Arc::new(AtomicUsize::new(0));
            let body_polls = Arc::clone(&polls);
            let body = Body::from_stream(stream::once(async move {
                body_polls.fetch_add(1, Ordering::SeqCst);
                Ok::<_, std::convert::Infallible>(Bytes::from_static(
                    br#"{"content":"replacement"}"#,
                ))
            }));
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .header("cookie", &cookie)
                .header("host", PEER)
                .header("content-type", "application/json")
                .body(body)
                .unwrap();
            let answer = send(&door, request).await;
            assert_refusal(&answer, 403, "browser_authority_refused");
            assert_eq!(polls.load(Ordering::SeqCst), 0, "polled body for {uri}");
        }
        assert!(hub.requests().is_empty(), "refused requests reached Python");
    });
}

#[test]
fn browser_confinement_is_native() {
    let rt = runtime();
    rt.block_on(async {
        let node_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE)], false);
        let body = ask(
            "browser_testing_cookie",
            &"ab".repeat(32),
            "files.read",
            PROJECT,
        );
        let cookie = "gobby_session=browser-testing.a.b".to_owned();

        // Python owns class B: the outer cookie is declined, and Python answers the request.
        let (hub, backend) = proxied_backend().await;
        hub.script(
            NODE_ADMISSION_PATH,
            vec![(StatusCode::OK, json!({"proxied": true}))],
        );
        let (counting, authority) = Counting::arc(false);
        let door = native_door(backend, keys.clone(), Some(authority)).await;
        let answer = send(
            &door,
            post(
                None,
                &[("cookie", cookie.as_str()), ("host", "127.0.0.1:4000")],
                body.clone(),
            ),
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(answer.body, json!({"proxied": true}), "Python answered");
        let seen = hub.requests();
        assert_eq!(seen.len(), 1, "the request was proxied once");
        assert_eq!(
            seen[0]
                .headers
                .get("cookie")
                .and_then(|value| value.to_str().ok()),
            Some(cookie.as_str())
        );
        assert_eq!(
            counting.lookups(),
            0,
            "a declined class B cookie looks nothing up"
        );

        // The native owner refuses a live cookie on a route class B may not reach: no proxy,
        // and no lookup.
        let clock = fresh_clock();
        let registry = registry(&clock);
        let live = registry.mint(USER, &claims(SESSION, PROJECT));
        let (counting, authority) = Counting::arc(false);
        let (hub, backend) = proxied_backend().await;
        let owner_registry = Arc::clone(&registry);
        let door = build_door(backend, keys.clone(), Some(authority), true, move |state| {
            state.with_browser_testing(
                BrowserTestingOwner::Native,
                owner_registry,
                Arc::new(Live(true)),
            )
        })
        .await;
        let live_cookie = format!("gobby_session={live}");
        let answer = send(
            &door,
            post(
                None,
                &[("cookie", live_cookie.as_str()), ("host", "127.0.0.1:4000")],
                body.clone(),
            ),
        )
        .await;
        assert_refusal(&answer, 403, "browser_authority_refused");
        assert!(
            hub.requests().is_empty(),
            "the native owner answers without a proxy"
        );
        assert_eq!(counting.lookups(), 0, "the step refuses before the handler");

        // The scope a confined caller meets on this route names it forbidden. The step above
        // refuses first, so the scope's own answer is read here.
        let mut extensions = Extensions::new();
        extensions.insert(Admission::Admitted(Caller::BrowserConfined(Confinement {
            user_id: USER.into(),
            project_id: PROJECT.into(),
            session_id: Some(SESSION.into()),
            run_id: None,
            expires_at: NOW as i64,
        })));
        let family = started(None).await;
        let scope = <ProjectsFamily as RouteFamily<()>>::browser_scope(family);
        let refusal = gobby_daemon::front_door::admission::scope_refusal(
            scope,
            &Method::POST,
            NODE_ADMISSION_PATH,
            &extensions,
        )
        .expect("the scope refuses a confined caller on this route");
        assert_eq!(refusal.status, StatusCode::FORBIDDEN);
        assert_eq!(refusal.code, Some("browser_route_forbidden"));

        // A node asking about a class B credential while Python owns class B is answered 503,
        // after one class B lookup and no other.
        let (counting, authority) = Counting::arc(false);
        let door = native_door(backend, keys.clone(), Some(authority)).await;
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask(
                    "browser_testing_cookie",
                    &"ab".repeat(32),
                    "files.read",
                    PROJECT,
                ),
            ),
        )
        .await;
        assert_refusal(&answer, 503, "owner_python");
        assert_eq!(
            counting.class_b.load(Ordering::SeqCst),
            1,
            "one class B lookup"
        );
        assert_eq!(counting.lookups(), 1, "no further lookup");
    });

    let rt = runtime();
    rt.block_on(async {
        let node_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE)], false);
        let clock = fresh_clock();
        let registry = registry(&clock);
        let live = registry.mint(USER, &claims(SESSION, PROJECT));
        let authority = hub_authority(keys.clone(), lazy_pool(), native_browser(&registry, true));
        let door = native_door(
            "127.0.0.1:1".parse().expect("an address"),
            keys.clone(),
            Some(authority),
        )
        .await;
        let ask_class_b = |operation: &str, project: &str, token: &str| {
            ask(
                "browser_testing_cookie",
                &token_hash(token),
                operation,
                project,
            )
        };

        // A live class B session reads a node-local file in its own project.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask_class_b("files.read", PROJECT, &live),
            ),
        )
        .await;
        assert_admitted(
            &answer,
            admitted("browser_testing", Some(USER), PROJECT, Some(SESSION)),
        );
        // A write is never a class B operation.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask_class_b("files.write", PROJECT, &live),
            ),
        )
        .await;
        assert_refusal(&answer, 403, "browser_authority_refused");
        // Another project's id is refused with the project's own message, and no code.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask_class_b("files.read", OTHER_PROJECT, &live),
            ),
        )
        .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        assert_eq!(answer.body, json!({"error": "Browser project mismatch"}));
        // The operation is checked before the project: a write on another project names the
        // route, not the project.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask_class_b("files.write", OTHER_PROJECT, &live),
            ),
        )
        .await;
        assert_refusal(&answer, 403, "browser_authority_refused");
        // A session the registry does not hold is not admitted.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask_class_b("files.read", PROJECT, "browser-testing.nope.nope"),
            ),
        )
        .await;
        assert_refused_reply(&answer);
        // A revoked session is not admitted.
        registry.revoke(&live);
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask_class_b("files.read", PROJECT, &live),
            ),
        )
        .await;
        assert_refused_reply(&answer);

        // An expired session is not admitted.
        let expiring = registry.mint(USER, &claims(SESSION, PROJECT));
        *clock.lock().expect("the clock") = NOW + SESSION_SECONDS + 1.0;
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask_class_b("files.read", PROJECT, &expiring),
            ),
        )
        .await;
        assert_refused_reply(&answer);

        // A session whose capability is no longer live is not admitted.
        let clock = fresh_clock();
        let dead_registry = registry_for(&clock);
        let dead = dead_registry.mint(USER, &claims(SESSION, PROJECT));
        let authority = hub_authority(
            keys.clone(),
            lazy_pool(),
            native_browser(&dead_registry, false),
        );
        let door = native_door(
            "127.0.0.1:1".parse().expect("an address"),
            keys,
            Some(authority),
        )
        .await;
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[],
                ask_class_b("files.read", PROJECT, &dead),
            ),
        )
        .await;
        assert_refused_reply(&answer);
    });
}

/// A native registry on `clock`, for a second registry in one test.
fn registry_for(clock: &Arc<Mutex<f64>>) -> Arc<BrowserTestingRegistry> {
    registry(clock)
}

#[test]
fn admission_is_explicit_and_cors_is_outer() {
    let rt = runtime();
    rt.block_on(async {
        let node_key = api_key_format::generate();
        let hub_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE), (&hub_key, HUB)], false);
        let (_counting, authority) = Counting::arc(false);
        let door = native_door(
            "127.0.0.1:1".parse().expect("an address"),
            keys,
            Some(authority),
        )
        .await;
        let origin = ("origin", ORIGIN);

        // Missing and malformed credentials are refused on the protected prefix, with CORS.
        let answer = send(
            &door,
            post(None, &[origin], ask("api_key", "ab", "files.read", PROJECT)),
        )
        .await;
        assert_refusal(&answer, 401, "missing_auth");
        assert_cors(&answer);
        let answer = send(
            &door,
            post(
                None,
                &[origin, ("authorization", "Token abc")],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 401, "missing_auth");
        assert_cors(&answer);

        // A session selector beside a node key is refused on the error path, with CORS.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[origin, ("x-gobby-session-id", SESSION)],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 403, "session_requires_bound_credential");
        assert_cors(&answer);

        // The hub's own key is refused as a node credential, on the error path, with CORS.
        let answer = send(
            &door,
            post(
                Some(&hub_key),
                &[origin],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 403, "node_credential_required");
        assert_cors(&answer);

        // A node key asking about a credential the hub does not know is answered, with CORS.
        let answer = send(
            &door,
            post(
                Some(&node_key),
                &[origin],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refused_reply(&answer);
        assert_cors(&answer);
        assert!(answer.body.get("checkout").is_none());
    });

    // An expired class A cookie on the outer request is refused by the real verifier, with CORS.
    let Some((run, mut client)) = run_database() else {
        return;
    };
    seed(&mut client, &[]);
    insert_session(&mut client, "class-a-expired", "-1 hour");
    let (pool, _) = database_door(run.url());
    let sessions = Arc::new(SessionCookieVerifier::new(Arc::clone(&pool)));
    rt.block_on(async {
        let (_counting, authority) = Counting::arc(false);
        let door = build_door(
            "127.0.0.1:1".parse().expect("an address"),
            Keys::arc(&[], false),
            Some(authority),
            true,
            move |state| state.with_session_cookies(sessions),
        )
        .await;
        let expired = "gobby_session=class-a-expired".to_owned();
        let answer = send(
            &door,
            post(
                None,
                &[("origin", ORIGIN), ("cookie", expired.as_str())],
                ask("api_key", "ab", "files.read", PROJECT),
            ),
        )
        .await;
        assert_refusal(&answer, 401, "session_invalid");
        assert_cors(&answer);
    });
}

#[test]
fn node_admission_extension_is_scoped() {
    let rt = runtime();
    rt.block_on(async {
        let node_key = api_key_format::generate();
        let hub_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE), (&hub_key, HUB)], false);
        let (counting, authority) = Counting::arc(false);
        let door = native_door(
            "127.0.0.1:1".parse().expect("an address"),
            keys,
            Some(authority),
        )
        .await;
        let key_hash = "ab".repeat(32);
        let base = ask("api_key", &key_hash, "files.read", PROJECT);
        let with_field = |field: &str, value: &str| {
            let mut object: Value = serde_json::from_str(&base).expect("the base question");
            object[field] = json!(value);
            object.to_string()
        };

        // Fields beyond the question are refused before any lookup.
        for field in ["machine_id", "session_id", "method", "path"] {
            let answer = send(&door, post(Some(&node_key), &[], with_field(field, NODE))).await;
            assert_refusal(&answer, 400, "unknown_field");
        }
        let mut nested: Value = serde_json::from_str(&base).expect("the base question");
        nested["credential"]["extra"] = json!(1);
        let answer = send(&door, post(Some(&node_key), &[], nested.to_string())).await;
        assert_refusal(&answer, 400, "unknown_field");

        // An operation outside the table is refused before any lookup, and so is a body that
        // is not a question at all.
        let unknown = ask("api_key", &key_hash, "files.delete", PROJECT);
        let answer = send(&door, post(Some(&node_key), &[], unknown)).await;
        assert_refusal(&answer, 400, "unknown_operation");
        let answer = send(&door, post(Some(&node_key), &[], "not json")).await;
        assert_refusal(&answer, 400, "invalid_request");
        assert_eq!(counting.lookups(), 0, "refused questions look nothing up");

        // One byte past the cap is refused, whether or not the length is declared.
        let oversize = " ".repeat(CAP + 1);
        let answer = send(
            &door,
            post(Some(&node_key), &[], format!("{base}{oversize}")),
        )
        .await;
        assert_refusal(&answer, 413, "payload_too_large");
        let request = Request::builder()
            .method(Method::POST)
            .uri(NODE_ADMISSION_PATH)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {node_key}"))
            .header("content-length", (CAP + 1).to_string())
            .body(Body::from(oversize.clone()))
            .expect("a request");
        let answer = send(&door, request).await;
        assert_refusal(&answer, 413, "payload_too_large");
        let chunks: Vec<Result<Bytes, std::io::Error>> = (0..3)
            .map(|_| Ok(Bytes::from(vec![b' '; CAP / 2])))
            .collect();
        let request = Request::builder()
            .method(Method::POST)
            .uri(NODE_ADMISSION_PATH)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {node_key}"))
            .body(Body::from_stream(stream::iter(chunks)))
            .expect("a request");
        let answer = send(&door, request).await;
        assert_refusal(&answer, 413, "payload_too_large");
        assert_eq!(counting.lookups(), 0, "oversize bodies look nothing up");

        // The hub's own key is refused before any lookup.
        let answer = send(&door, post(Some(&hub_key), &[], base.clone())).await;
        assert_refusal(&answer, 403, "node_credential_required");
        assert_eq!(counting.lookups(), 0, "the hub's own key looks nothing up");

        // Every other admitted caller is refused as a node credential by the handler itself, and
        // the one authority the family holds is never asked about any of them.
        let (scoped, scoped_authority) = Counting::arc(false);
        let family = started(Some(scoped_authority)).await;
        for admission in [
            Admission::Admitted(Caller::BreakGlass),
            Admission::Admitted(Caller::Browser {
                user_id: USER.into(),
            }),
            Admission::Admitted(Caller::Agent(claims(SESSION, PROJECT))),
            Admission::Admitted(Caller::BrowserConfined(Confinement {
                user_id: USER.into(),
                project_id: PROJECT.into(),
                session_id: Some(SESSION.into()),
                run_id: None,
                expires_at: NOW as i64,
            })),
            Admission::Admitted(Caller::Internal {
                family: "tests",
                on_behalf: None,
            }),
        ] {
            let mut request = post(None, &[], base.clone());
            request.extensions_mut().insert(admission);
            let answer = answer_of(family, request).await;
            assert_refusal(&answer, 403, "node_credential_required");
        }
        // An admission the front door did not set is a wiring fault, refused as unavailable.
        let answer = answer_of(family, post(None, &[], base.clone())).await;
        assert_refusal(&answer, 503, "admission_unavailable");
        assert_eq!(scoped.lookups(), 0, "a non-node caller looks nothing up");

        // An admitted remote key whose machine is not the hub's answers the question. A
        // refused question is the hub's reply, and the question was looked up exactly once.
        let answer = send(&door, post(Some(&node_key), &[], base.clone())).await;
        assert_refused_reply(&answer);
        assert_eq!(
            counting.keys.load(Ordering::SeqCst),
            1,
            "one API key lookup"
        );
    });
}

#[test]
fn node_question_outages_answer_their_own_code() {
    let rt = runtime();
    rt.block_on(async {
        let node_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE)], false);
        let (counting, authority) = Counting::arc(true);
        let door = native_door(
            "127.0.0.1:1".parse().expect("an address"),
            keys,
            Some(authority),
        )
        .await;

        // The key resolver is down: the question is unavailable under its own code, after one
        // key lookup and no other.
        let key_question = ask("api_key", &"ab".repeat(32), "files.read", PROJECT);
        let answer = send(&door, post(Some(&node_key), &[], key_question)).await;
        assert_refusal(&answer, 503, "key_resolver_unavailable");
        assert_eq!(
            counting.keys.load(Ordering::SeqCst),
            1,
            "one API key lookup"
        );
        assert_eq!(counting.lookups(), 1, "no further lookup");

        // The session store is down: the question is unavailable, after one session lookup.
        let cookie_question = ask("session_cookie", &"ab".repeat(32), "files.read", PROJECT);
        let answer = send(&door, post(Some(&node_key), &[], cookie_question)).await;
        assert_eq!(
            answer.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            answer.body
        );
        assert_eq!(
            counting.sessions.load(Ordering::SeqCst),
            1,
            "one session lookup"
        );
        assert_eq!(counting.lookups(), 2, "no further lookup");
    });
}

#[cfg(unix)]
#[test]
fn refused_or_standby_backend_answers_before_any_lookup() {
    use gobby_core::bootstrap::RunMode;
    use gobby_core::family::{BackendStatus, LeaseState};
    use gobby_daemon::state::RuntimeState;
    use tokio::sync::watch;

    let rt = runtime();
    rt.block_on(async {
        let node_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE)], false);
        let question = ask("api_key", &"ab".repeat(32), "files.read", PROJECT);
        let cases = [
            (
                BackendStatus::Refused {
                    reason: "fixture refusal".to_owned(),
                },
                LeaseState::Active,
                "backend_refused",
            ),
            (BackendStatus::Standby, LeaseState::Standby, "standby"),
        ];
        for (backend, lease, error) in cases {
            // The senders stay bound for the case, so each receiver keeps its value.
            let (_backend_tx, backend_rx) = watch::channel(backend);
            let (_lease_tx, lease_rx) = watch::channel(lease);
            let (counting, authority) = Counting::arc(false);
            let door = build_door(
                "127.0.0.1:1".parse().expect("an address"),
                keys.clone(),
                Some(authority),
                true,
                move |mut state| {
                    state.runtime = Some(Arc::new(RuntimeState {
                        mode: RunMode::Hub,
                        lease: None,
                        lease_state: Some(lease_rx),
                        backend: backend_rx,
                        backend_wait: watch::channel(None).1,
                        write_token: Default::default(),
                        terminal_route: Default::default(),
                    }));
                    state
                },
            )
            .await;
            let answer = send(&door, post(Some(&node_key), &[], question.clone())).await;
            assert_eq!(
                answer.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{}",
                answer.body
            );
            assert_eq!(answer.body["error"], json!(error), "{}", answer.body);
            assert_eq!(
                counting.lookups(),
                0,
                "a refused or standby backend looks nothing up"
            );
        }
    });
}

/// Calls the Projects family's claim on `request`, as the front door does for a claimed route.
async fn answer_of(family: &'static ProjectsFamily, request: Request<Body>) -> Answer {
    match <ProjectsFamily as RouteFamily<()>>::serve_claim(family, &(), peer(), request).await {
        Err(response) => read_answer(response).await,
        Ok(_) => panic!("the claim answers every request it claims"),
    }
}

#[test]
fn default_proxy_table_does_not_answer_admission_natively() {
    let rt = runtime();
    rt.block_on(async {
        let node_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE)], false);
        let (counting, authority) = Counting::arc(false);
        let (hub, backend) = proxied_backend().await;
        hub.script(
            NODE_ADMISSION_PATH,
            vec![(StatusCode::OK, json!({"proxied": true}))],
        );
        // The Projects family keeps its compiled default, Proxy, in this table.
        let door = build_door(backend, keys, Some(authority), false, |state| state).await;
        let body = ask(
            "api_key",
            &api_key_format::hash(&node_key),
            "files.read",
            PROJECT,
        );
        let answer = send(&door, post(Some(&node_key), &[], body)).await;
        assert_eq!(answer.body, json!({"proxied": true}), "Python answered");
        let seen = hub.requests();
        assert_eq!(seen.len(), 1, "the route was proxied");
        assert_eq!(seen[0].path, NODE_ADMISSION_PATH);
        assert_eq!(counting.lookups(), 0, "the proxy path looks nothing up");
    });
}

#[test]
fn family_never_skips_admission_proxy_half() {
    let rt = runtime();
    rt.block_on(async {
        // The Native Projects family claims GET on its collection root. An unclaimed POST
        // on the same prefix still reaches the backend with its cookie unchanged.
        let path = "/api/projects";
        let node_key = api_key_format::generate();
        let keys = Keys::arc(&[(&node_key, NODE)], false);
        let (hub, backend) = proxied_backend().await;
        hub.script(path, vec![(StatusCode::OK, json!({"proxied": true}))]);
        let door = native_door(backend, keys, None).await;
        let request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("content-type", "application/json")
            .header("cookie", "gobby_session=class-a-live")
            .body(Body::from("{}"))
            .expect("a request");
        let answer = send(&door, request).await;
        assert_eq!(answer.body, json!({"proxied": true}));
        let seen = hub.requests();
        assert_eq!(seen.len(), 1, "the cookie request was proxied");
        assert_eq!(
            seen[0]
                .headers
                .get("cookie")
                .and_then(|value| value.to_str().ok()),
            Some("gobby_session=class-a-live")
        );
    });
}

#[cfg(unix)]
#[test]
fn node_listener_refuses_admission() {
    use gobby_core::bootstrap::parse_hub_database_bootstrap;
    use gobby_daemon::state::NodeServices;

    let rt = runtime();
    rt.block_on(async {
        let (hub, _backend) = proxied_backend().await;
        hub.script(
            NODE_ADMISSION_PATH,
            vec![(StatusCode::OK, json!({"admitted": false}))],
        );
        let home = tempfile::tempdir().expect("node home");
        let path = common::channel::write_bootstrap(home.path(), &hub.origin, None, None);
        let bootstrap =
            parse_hub_database_bootstrap(&std::fs::read_to_string(&path).expect("read node"))
                .expect("parse node")
                .expect("node config");
        let (services, _claim) = NodeServices::prepare(&bootstrap, &path, home.path())
            .expect("prepare node")
            .expect("node claim");
        let node = FrontDoor::node(services, false);

        // A percent-encoded segment decodes to the same path, so the node answers the same not
        // found for it and never relays it.
        for path in [NODE_ADMISSION_PATH, "/api/nodes/%61dmission"] {
            for method in [Method::POST, Method::GET] {
                let request = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .expect("a request");
                let answer = send(&node, request).await;
                assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
                assert_eq!(answer.body, json!({"error": "not_found"}), "{path}");
            }
        }
        assert!(hub.requests().is_empty(), "the node never relays the route");
    });
}

#[cfg(unix)]
#[test]
fn node_transport_sends_the_question_under_the_node_key() {
    use gobby_core::bootstrap::parse_hub_database_bootstrap;
    use gobby_daemon::state::NodeServices;

    let rt = runtime();
    rt.block_on(async {
        let (hub, _backend) = proxied_backend().await;
        hub.script(
            NODE_ADMISSION_PATH,
            vec![(StatusCode::OK, json!({"admitted": false}))],
        );
        let home = tempfile::tempdir().expect("node home");
        let path = common::channel::write_bootstrap(home.path(), &hub.origin, None, None);
        let bootstrap =
            parse_hub_database_bootstrap(&std::fs::read_to_string(&path).expect("read node"))
                .expect("parse node")
                .expect("node config");
        let (services, _claim) = NodeServices::prepare(&bootstrap, &path, home.path())
            .expect("prepare node")
            .expect("node claim");
        let transport = HubAdmissionTransport::new(services);
        let question = NodeAdmissionRequest {
            credential: NodeCredential {
                kind: NodeCredentialKind::ApiKey,
                sha256: "ab".repeat(32),
            },
            operation: "files.read".into(),
            project_id: PROJECT.into(),
        };

        let (status, body) = transport.admit(&question).await.expect("the hub answers");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            NodeAdmissionReply::decode(&body),
            Some(NodeAdmissionReply::Refused)
        );
        let seen = hub.requests();
        assert_eq!(seen.len(), 1, "one question reaches the hub");
        assert_eq!(seen[0].path, NODE_ADMISSION_PATH);
        assert_eq!(
            seen[0]
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some(format!("Bearer {}", common::channel::KEY).as_str())
        );
        assert_eq!(
            seen[0].body,
            serde_json::to_value(&question).expect("the question")
        );
    });
}

#[test]
fn hub_own_key_is_refused_before_any_authority_is_needed() {
    let rt = runtime();
    rt.block_on(async {
        // No authority is installed. The hub's own key is a node credential for no one, and the
        // hub's machine is read from the home, so the refusal does not wait for an authority.
        let hub_key = api_key_format::generate();
        let keys = Keys::arc(&[(&hub_key, HUB)], false);
        let door = native_door("127.0.0.1:1".parse().expect("an address"), keys, None).await;
        let question = ask("api_key", &"ab".repeat(32), "files.read", PROJECT);
        let answer = send(&door, post(Some(&hub_key), &[], question)).await;
        assert_refusal(&answer, 403, "node_credential_required");
        assert!(answer.body.get("checkout").is_none());
    });
}

#[test]
fn unreadable_hub_machine_is_unavailable_before_any_lookup() {
    let rt = runtime();
    rt.block_on(async {
        // The hub's machine cannot be read from the home, so no key can be told apart from the
        // hub's own. The question is unavailable before the authority is asked anything.
        let (counting, authority) = Counting::arc(false);
        let family = started_in(Some(authority), None).await;
        let mut request = post(
            None,
            &[],
            ask("api_key", &"ab".repeat(32), "files.read", PROJECT),
        );
        request
            .extensions_mut()
            .insert(Admission::Admitted(Caller::ApiKey {
                user_id: USER.into(),
                machine_id: NODE.into(),
                key_id: "key".into(),
            }));
        let answer = answer_of(family, request).await;
        assert_refusal(&answer, 503, "admission_unavailable");
        assert_eq!(
            counting.lookups(),
            0,
            "an unreadable hub machine looks nothing up"
        );
    });
}

#[cfg(unix)]
#[test]
fn unreachable_hub_is_hub_unavailable_through_the_checker() {
    use gobby_core::bootstrap::parse_hub_database_bootstrap;
    use gobby_daemon::state::NodeServices;
    use gobby_projects::node_admission::{NodeInbound, check};

    let rt = runtime();
    rt.block_on(async {
        // Nothing listens on the hub's address, so the relay's connect fails.
        let home = tempfile::tempdir().expect("node home");
        let origin = format!("http://{}", common::refused_addr().await);
        let path = common::channel::write_bootstrap(home.path(), &origin, None, None);
        let bootstrap =
            parse_hub_database_bootstrap(&std::fs::read_to_string(&path).expect("read node"))
                .expect("parse node")
                .expect("node config");
        let (services, _claim) = NodeServices::prepare(&bootstrap, &path, home.path())
            .expect("prepare node")
            .expect("node claim");
        let transport = HubAdmissionTransport::new(services);
        let question = NodeAdmissionRequest {
            credential: NodeCredential {
                kind: NodeCredentialKind::ApiKey,
                sha256: "ab".repeat(32),
            },
            operation: "files.read".into(),
            project_id: PROJECT.into(),
        };

        // The relay answers a connect failure as a server error, never as an error value.
        let (status, _body) = transport
            .admit(&question)
            .await
            .expect("the relay answers an unreachable hub");
        assert!(status.is_server_error(), "{status}");

        // The checker turns that into its own unavailable refusal, with no local I/O.
        let headers = HeaderMap::new();
        let inbound = NodeInbound {
            headers: &headers,
            query: None,
            body: &[],
        };
        match check(&transport, NODE, &inbound, &question).await {
            Err(refusal) => {
                assert_eq!(refusal.status, StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(refusal.code, Some("hub_unavailable"));
            }
            Ok(_) => panic!("an unreachable hub admits nothing"),
        }
    });
}

#[test]
fn projects_family_is_the_one_registered_static() {
    // The static the daemon registers is the one the door tests above build copies of, so
    // its compiled default stays Proxy.
    let family: &dyn RouteFamily<()> = &PROJECTS;
    assert_eq!(family.name(), "projects");
}

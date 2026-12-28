//! `GET /api/admin/status` served natively by OBS, against Python's `status_check`
//! (`src/gobby/servers/routes/admin/_health.py:412-765`).
//!
//! Until CP-WAVE5-CUT every block only Python's process holds comes from Python's own
//! status reply, fetched through the internal caller (coordinator ruling cd29ae64). The
//! handler computes `status`, `hook_runtime`, `postgres`, `status_collection` and
//! `response_time_ms` itself. With the backend down it answers Python's empty defaults
//! and lists `python_backend` in `status_collection`, so the rollup reads degraded
//! (ruling 3067013c). A confined browser is refused, a named difference (same ruling).
//!
//! OBS keeps its first started state once per process, so each test function builds one
//! door over one database, with the ports it needs bound or left unbound.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode, header::CONTENT_TYPE};
use gobby_core::admission::{
    AgentClaims, InternalCall, InternalCallError, ObjectScope, OutboundRequest,
};
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::version_pins::MANAGED_BIN_VERSION_PINS;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::cors::CorsPolicy;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::state::RuntimeState;
use gobby_obs::hook_runtime;
use gobby_obs::status::{
    CodeIndexVerification, ExternalMcpStatus, GenerationEndpoints, McpConnection,
};
use serde_json::{Value, json};
use uuid::{Uuid, uuid};

use crate::cron_browser::http::{Case, MACHINE, Reply};
use crate::cron_fixture::TestDb;

const USER: Uuid = uuid!("21000000-0000-4000-8000-000000000001");
const SESSION: Uuid = uuid!("21000000-0000-4000-8000-000000000003");
const TOKEN: &str = "obs-status-session-fixture";
const NOW: f64 = 1_700_000_000.0;
const PEER: &str = "127.0.0.1:4000";
const STATUS: &str = "/api/admin/status";
const BUDGET_SECONDS: f64 = 2.25;
const BM25_INDEXES: [&str; 2] = ["code_symbols_search_bm25", "code_content_search_bm25"];
const EXTENSIONS: [&str; 3] = ["pg_search", "pgaudit", "pgcrypto"];
const TASK_STATES: [&str; 7] = [
    "open",
    "in_progress",
    "blocked",
    "needs_human",
    "escalated",
    "deferred",
    "closed",
];

/// What the stand-in for Python's status route answers next.
#[derive(Clone)]
enum Script {
    /// An HTTP answer with this status and body.
    Answer(u16, Vec<u8>),
    /// No answer, for this reason.
    Fail(InternalCallError),
    /// An answer that arrives only after the collection budget has run out.
    Slow(Value),
}

/// The internal caller standing in for Python: it records each outbound request and
/// answers from its script.
struct FakePython {
    script: Mutex<Script>,
    calls: Mutex<Vec<(Method, String, Option<String>)>>,
}

impl FakePython {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(Script::Fail(InternalCallError::Unavailable)),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn answer(&self, body: &Value) {
        self.set(Script::Answer(200, body.to_string().into_bytes()));
    }

    fn set(&self, script: Script) {
        *self.script.lock().expect("script") = script;
    }

    fn take_calls(&self) -> Vec<(Method, String, Option<String>)> {
        std::mem::take(&mut *self.calls.lock().expect("calls"))
    }
}

fn json_response(status: u16, bytes: Vec<u8>) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(bytes))
        .expect("fake Python response")
}

impl InternalCall for FakePython {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            self.calls.lock().expect("calls").push((
                outbound.method.clone(),
                outbound.path.clone(),
                outbound.query.clone(),
            ));
            let script = self.script.lock().expect("script").clone();
            match script {
                Script::Answer(status, bytes) => Ok(json_response(status, bytes)),
                Script::Fail(error) => Err(error),
                Script::Slow(body) => {
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    Ok(json_response(200, body.to_string().into_bytes()))
                }
            }
        })
    }
}

/// A bound code index verification port whose answer the test sets.
struct Verification(Mutex<Option<Value>>);

impl CodeIndexVerification for Verification {
    fn verification(&self) -> Option<Value> {
        self.0.lock().expect("verification").clone()
    }
}

/// A bound generation endpoint port with fixed rows.
struct Endpoints(Vec<Value>);

impl GenerationEndpoints for Endpoints {
    fn snapshot(&self) -> Vec<Value> {
        self.0.clone()
    }
}

/// A bound external MCP port with fixed connections.
struct Connections(BTreeMap<Uuid, McpConnection>);

impl ExternalMcpStatus for Connections {
    fn connections(&self) -> BTreeMap<Uuid, McpConnection> {
        self.0.clone()
    }
}

struct Liveness(AtomicBool);

impl CapabilityLiveness for Liveness {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(self.0.load(Ordering::SeqCst)) })
    }
}

/// The ports a door binds; `None` leaves a port unbound.
#[derive(Default)]
struct Ports {
    verification: Option<Arc<Verification>>,
    endpoints: Option<Arc<Endpoints>>,
    mcp: Option<Arc<Connections>>,
}

/// A front door with OBS native over one isolated database, Python standing in through
/// [`FakePython`], and the daemon home in a temporary directory.
struct StatusDoor {
    door: FrontDoor,
    registry: Arc<BrowserTestingRegistry>,
    python: Arc<FakePython>,
    home: tempfile::TempDir,
    stamp_observer: Arc<hook_runtime::Observer>,
}

impl StatusDoor {
    async fn new(db: &TestDb, ports: Ports) -> Result<Self> {
        let pool = Arc::new(Pool::build(
            db.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-obs-status-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let (config_publisher, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(serde_json::Map::from_iter([(
                "test_mode".to_owned(),
                json!(true),
            )])),
        });
        let home = tempfile::tempdir()?;
        let python = FakePython::new();
        let mut extensions = Extensions::new();
        let stamp_observer = Arc::new(hook_runtime::Observer::start(home.path())?);
        extensions.insert_shared(Arc::clone(&stamp_observer));
        extensions.insert(Arc::clone(&python) as Arc<dyn InternalCall>);
        if let Some(verification) = ports.verification {
            extensions.insert(verification as Arc<dyn CodeIndexVerification>);
        }
        if let Some(endpoints) = ports.endpoints {
            extensions.insert(endpoints as Arc<dyn GenerationEndpoints>);
        }
        if let Some(mcp) = ports.mcp {
            extensions.insert(mcp as Arc<dyn ExternalMcpStatus>);
        }
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: home.path().to_path_buf(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        RouteFamily::<FrontDoorState>::start(&gobby_obs::OBS, &ctx)
            .await
            .map_err(|error| anyhow::anyhow!("OBS start: {error:?}"))?;
        let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW)));
        let auth = Arc::new(AuthState::new(
            "fixture-secret".into(),
            None,
            Default::default(),
        )?);
        let mut state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, auth)
            .with_session_cookies(Arc::new(SessionCookieVerifier::new(pool)))
            .with_browser_testing(
                BrowserTestingOwner::Native,
                Arc::clone(&registry),
                Arc::new(Liveness(AtomicBool::new(true))),
            )
            .with_cors(CorsPolicy::default());
        state.context = Arc::new(ctx);
        state.runtime = Some(Arc::new(RuntimeState {
            mode: RunMode::Hub,
            lease: None,
            lease_state: None,
            backend: tokio::sync::watch::channel(gobby_core::family::BackendStatus::Starting {
                pid: 1,
            })
            .1,
            backend_wait: tokio::sync::watch::channel(None).1,
            write_token: Default::default(),
            terminal_route: Default::default(),
        }));
        let table = RouteTable::new(
            FAMILIES,
            &BTreeMap::from([
                ("obs".into(), RouteBackend::Native),
                ("health".into(), RouteBackend::Native),
            ]),
            &state,
        );
        let fixture = Self {
            door: FrontDoor::new(state, table),
            registry,
            python,
            home,
            stamp_observer,
        };
        fixture.wait_for_stamp("absent").await?;
        Ok(fixture)
    }

    fn confined_cookie(&self, project: Uuid) -> String {
        let claims = AgentClaims {
            kind: "agent_run".into(),
            session_id: SESSION.to_string(),
            project_id: project.to_string(),
            machine_id: MACHINE.to_string(),
            agent_run_id: Some(Uuid::from_u128(9).to_string()),
            managed_execution_id: None,
            iat: 1_700_000_000,
            exp: 1_700_003_600,
        };
        format!(
            "gobby_session={}",
            self.registry.mint(&USER.to_string(), &claims)
        )
    }

    async fn get(&self, cookie: Option<&str>) -> Result<Reply> {
        self.get_path(STATUS, cookie).await
    }

    async fn get_path(&self, path: &str, cookie: Option<&str>) -> Result<Reply> {
        let mut request = Request::get(path).header("host", "127.0.0.1:60887");
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        let (parts, body) = self
            .door
            .handle(request.body(Body::empty())?, PEER.parse()?, false)
            .await
            .into_parts();
        Ok(Reply {
            status: parts.status,
            headers: parts.headers,
            bytes: to_bytes(body, 1 << 20).await?,
        })
    }

    /// The operator's status body, which must answer 200.
    async fn status(&self) -> Result<Value> {
        let cookie = format!("gobby_session={TOKEN}");
        let reply = self.get(Some(cookie.as_str())).await?;
        assert_eq!(reply.status, StatusCode::OK, "status answers 200");
        reply.json()
    }

    fn stamp(&self, contents: &[u8]) -> Result<()> {
        let bin = self.home.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        std::fs::write(bin.join(".ghook-runtime.json"), contents)?;
        Ok(())
    }

    async fn wait_for_stamp(&self, state: &str) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.stamp_observer.snapshot().to_json()["state"] != state {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }
}

#[tokio::test]
async fn health_and_admin_status_use_the_same_bounded_stamp_observation() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let door = StatusDoor::new(&db, Ports::default()).await?;
    door.python.answer(&python_reply());

    let mut contents = format!(
        r#"{{"schema_version":1,"ghook_version":"{}","response_capability":"oversized-fixture-marker"}}"#,
        ghook_pin()
    )
    .into_bytes();
    contents.resize(128 * 1024, b' ');
    door.stamp(&contents)?;
    door.wait_for_stamp("malformed").await?;

    let public = door.get_path("/api/health", None).await?;
    assert_eq!(public.status, StatusCode::OK);
    let expected = diagnostic(
        door.home.path(),
        "malformed",
        "Runtime stamp could not be read (OSError).",
        Value::Null,
        Value::Null,
        Value::Null,
    );
    assert_eq!(public.json()?["hook_runtime"], expected);
    assert_eq!(door.status().await?["hook_runtime"], expected);
    Ok(())
}

async fn open_db() -> Result<TestDb> {
    TestDb::open()
        .await?
        .context("OBS status needs DATABASE_URL on the isolated test hub")
}

async fn seed_operator(db: &TestDb) -> Result<()> {
    db.client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
             VALUES ($1, 'obs-status@example.invalid', 'OBS status fixture', 'fixture')",
            &[&USER],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&MACHINE, &USER],
        )
        .await?;
    db.client
        .execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at)
             VALUES (gen_random_uuid(), $1, $2, now() + interval '1 hour')",
            &[&USER, &token_hash(TOKEN)],
        )
        .await?;
    Ok(())
}

fn ghook_pin() -> &'static str {
    MANAGED_BIN_VERSION_PINS
        .iter()
        .find(|pin| pin.name == "ghook")
        .map(|pin| pin.version)
        .expect("ghook has a managed pin")
}

/// Python's postgres block over the test database: `_postgres_status_from_database`
/// with `bm25_index_presence`, then the verification `_get_postgres_dashboard_status`
/// attaches. `preload_libraries` is the hub's own `shared_preload_libraries`, split as
/// Python's `_preload_libraries` splits it; the hub must preload something, so a list
/// that reads empty fails here instead of matching a native `[]`.
async fn native_postgres(db: &TestDb, dsn_host: &Value, verification: &Value) -> Result<Value> {
    let schema: String = db
        .client
        .query_one("SELECT current_schema()", &[])
        .await?
        .get(0);
    let dsn_db: String = db
        .client
        .query_one("SELECT current_database()", &[])
        .await?
        .get(0);
    let mut extensions = serde_json::Map::new();
    for extension in EXTENSIONS {
        let present = db
            .client
            .query_opt(
                "SELECT 1 FROM pg_extension WHERE extname = $1",
                &[&extension],
            )
            .await?
            .is_some();
        extensions.insert(extension.to_owned(), json!(present));
    }
    let setting: Option<String> = db
        .client
        .query_opt(
            "SELECT setting FROM pg_settings WHERE name = 'shared_preload_libraries'",
            &[],
        )
        .await?
        .and_then(|row| row.get(0));
    let preload: Vec<String> = setting
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect();
    assert!(
        !preload.is_empty(),
        "the test hub preloads libraries and the test connection can read them"
    );
    let mut indexes = Vec::new();
    let mut all_present = true;
    for index in BM25_INDEXES {
        let name = format!("{schema}.{index}");
        let present = db
            .client
            .query_one("SELECT to_regclass($1)::text", &[&name])
            .await?
            .get::<_, Option<String>>(0)
            .is_some();
        all_present &= present;
        indexes.push(json!({
            "name": name,
            "state": if present { "present" } else { "missing" },
            "repaired": false,
            "checks": [],
            "error": null,
        }));
    }
    let verified_unhealthy = verification.as_object().is_some_and(|object| {
        !object.is_empty() && object.get("healthy") != Some(&Value::Bool(true))
    });
    Ok(json!({
        "dsn_host": dsn_host,
        "dsn_db": dsn_db,
        "healthy": true,
        "extensions": extensions,
        "preload_libraries": preload,
        "code_index": {
            "healthy": all_present && !verified_unhealthy,
            "repair_command": "gobby postgres repair-code-index",
            "indexes": indexes,
            "verification": verification,
        },
    }))
}

/// Python's `hook_runtime` payload for an absent stamp under `home`.
fn absent_hook_runtime(home: &Path) -> Value {
    json!({
        "state": "absent",
        "stamp_path": home.join("bin").join(".ghook-runtime.json").to_string_lossy(),
        "detail": "Runtime stamp is absent; compatibility has not been observed.",
        "expected_schema_version": 1,
        "minimum_ghook_version": ghook_pin(),
        "schema_version": null,
        "ghook_version": null,
        "response_capability": null,
        "compatible": null,
    })
}

/// A Python status reply whose every block carries a distinguishable value.
fn python_reply() -> Value {
    json!({
        "status": "healthy",
        "degraded_services": [],
        "dev_mode": true,
        "project_id": "00000000-0000-0000-0000-000000000e2e",
        "server": {"port": 60887, "test_mode": true, "running": true, "uptime_seconds": 12.5},
        "daemon": {"pid": 4242},
        "process": {"cpu_percent": 1.5},
        "background_tasks": {"active": 1, "total": 7, "completed": 5, "failed": 1},
        "mcp_servers": {"fixture-server": {"connected": true, "status": "connected"}},
        "internal_tools_count": 11,
        "mcp_tools_cached": 13,
        "sessions": {"active": 2, "paused": 0, "waiting": 0, "idle": 1,
            "awaiting_handoff": 0, "total": 3},
        "tasks": {"open": 4, "ready_unblocked": 2, "closed_24h": 1},
        "memory": {"count": 9, "by_type": {"fact": 9}, "recent_count": 2,
            "qdrant": {"configured": true, "healthy": true},
            "falkordb": {"configured": false, "installed": false, "healthy": false, "url": null}},
        "skills": {"total": 6},
        "pipelines": {"running": 0, "waiting_approval": 0, "completed": 3, "failed": 0,
            "total": 3},
        "provider_models": {"fixture-provider": {"generation": 1, "model_count": 2,
            "sources": []}},
        "generation_endpoints": [{"endpoint": "python-row"}],
        "database": {"backend": "postgresql", "connection_count": 3},
        "system_services": {"automation_loop": {"enabled": true}},
        "agents": {"running": 1},
        "fd_usage": {"current": 40, "soft_limit": 256, "hard_limit": 1024},
        "db_size_bytes": null,
        "last_shutdown": "operator via gobby stop",
        "hook_runtime": {"state": "python-own"},
        "response_time_ms": 99.0,
        "status_collection": {"complete": true, "budget_seconds": 2.25, "timed_out": [],
            "failed": {}},
        "gterm_host": {"running": true},
        "postgres": {"dsn_host": "fixture-host", "dsn_db": "python-db", "healthy": true,
            "code_index": {"healthy": true, "verification": {"healthy": true, "source": "python"}}},
    })
}

/// Python's empty status, as `status_check` builds it before any collector answers.
fn python_defaults(server: &Value) -> Value {
    let mut tasks = serde_json::Map::new();
    for state in TASK_STATES {
        tasks.insert(state.to_owned(), json!(0));
    }
    tasks.insert("ready_unblocked".to_owned(), json!(0));
    tasks.insert("closed_24h".to_owned(), json!(0));
    json!({
        "degraded_services": [],
        "dev_mode": false,
        "project_id": null,
        "server": server,
        "daemon": null,
        "process": null,
        "background_tasks": {"active": 0, "total": 0, "completed": 0, "failed": 0},
        "internal_tools_count": 0,
        "sessions": {"active": 0, "paused": 0, "waiting": 0, "idle": 0,
            "awaiting_handoff": 0, "total": 0},
        "tasks": tasks,
        "skills": {"total": 0},
        "pipelines": {"running": 0, "waiting_approval": 0, "completed": 0, "failed": 0,
            "total": 0},
        "provider_models": {},
        "generation_endpoints": [],
        "database": {},
        "system_services": {},
        "agents": {"running": 0},
        "fd_usage": {},
        "db_size_bytes": null,
        "last_shutdown": null,
    })
}

fn object_mut(value: &mut Value) -> &mut serde_json::Map<String, Value> {
    value.as_object_mut().expect("a JSON object")
}

fn number(body: &Value, key: &str) -> f64 {
    body[key]
        .as_f64()
        .unwrap_or_else(|| panic!("{key} is a number: {}", body[key]))
}

#[tokio::test]
async fn status_replays_python_cases() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let door = StatusDoor::new(&db, Ports::default()).await?;

    let none = Case::load("obs_admin_status_none".to_owned())?;
    let reply = door.get(None).await?;
    none.assert_status(&reply);
    none.assert_body(&none.fixture["response"]["body"], &reply.json()?);
    assert!(
        door.python.take_calls().is_empty(),
        "an unauthenticated read never calls Python"
    );

    // The garbage-bearer case stays Python's: the front door forwards an unparsable
    // bearer (R61), so no native claim answers it.
    let operator = Case::load("obs_admin_status_operator".to_owned())?;
    let recorded = operator.fixture["response"]["body"].clone();
    door.python.answer(&recorded);
    let cookie = format!("gobby_session={TOKEN}");
    let reply = door.get(Some(cookie.as_str())).await?;
    operator.assert_status(&reply);
    operator.assert_body(&recorded, &reply.json()?);
    assert_eq!(
        door.python.take_calls(),
        [(Method::GET, STATUS.to_owned(), None)],
        "one internal GET of Python's own status"
    );
    Ok(())
}

#[tokio::test]
async fn status_computes_its_own_blocks_over_the_python_reply() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let door = StatusDoor::new(&db, Ports::default()).await?;
    let reply = python_reply();
    door.python.answer(&reply);

    let body = door.status().await?;
    let reply_verification = reply["postgres"]["code_index"]["verification"].clone();
    let postgres = native_postgres(&db, &json!("fixture-host"), &reply_verification).await?;
    let healthy = postgres["code_index"]["healthy"] == json!(true);
    let mut expected = reply.clone();
    let fields = object_mut(&mut expected);
    fields.insert(
        "status".into(),
        json!(if healthy { "healthy" } else { "degraded" }),
    );
    fields.insert("hook_runtime".into(), absent_hook_runtime(door.home.path()));
    fields.insert("postgres".into(), postgres);
    fields.insert(
        "status_collection".into(),
        json!({"complete": true, "budget_seconds": BUDGET_SECONDS, "timed_out": [],
            "failed": {}}),
    );
    fields.insert("response_time_ms".into(), body["response_time_ms"].clone());
    assert!(number(&body, "response_time_ms") >= 0.0);
    assert_ne!(body["response_time_ms"], json!(99.0), "timed natively");
    assert_eq!(body, expected, "native blocks over Python's reply");
    let keys: Vec<&String> = body.as_object().expect("object").keys().collect();
    let python_keys: Vec<&String> = reply.as_object().expect("object").keys().collect();
    assert_eq!(keys, python_keys, "Python's key order");

    // The reply's own timeouts and failures carry over, except its postgres entry,
    // which the native collector replaces.
    let mut partial = reply.clone();
    partial["status_collection"] = json!({
        "complete": false,
        "budget_seconds": 2.25,
        "timed_out": ["process", "postgres", "qdrant"],
        "failed": {"falkordb": "ConnectionError", "postgres": "OperationalError",
            "sessions": "TimeoutError"},
    });
    door.python.answer(&partial);
    let body = door.status().await?;
    assert_eq!(
        body["status_collection"],
        json!({"complete": false, "budget_seconds": BUDGET_SECONDS,
            "timed_out": ["process", "qdrant"],
            "failed": {"falkordb": "ConnectionError", "sessions": "TimeoutError"}}),
        "the reply's collection entries merge in"
    );
    assert_eq!(
        body["status"],
        json!("degraded"),
        "an incomplete collection degrades"
    );

    // The preload list is the hub's own; a list in the reply is not taken.
    let mut preloaded = reply.clone();
    preloaded["postgres"]["preload_libraries"] = json!(["fixture-preload-a", "fixture-preload-b"]);
    door.python.answer(&preloaded);
    let body = door.status().await?;
    assert_eq!(
        body["postgres"]["preload_libraries"], expected["postgres"]["preload_libraries"],
        "the hub's preload list, not the reply's"
    );

    // Python's degraded services degrade the rollup.
    let mut degraded = reply.clone();
    degraded["degraded_services"] = json!(["memory"]);
    door.python.answer(&degraded);
    let body = door.status().await?;
    assert_eq!(body["degraded_services"], json!(["memory"]));
    assert_eq!(body["status"], json!("degraded"));

    // A stale stamp degrades the rollup through the native hook runtime.
    door.python.answer(&reply);
    door.stamp(br#"{"schema_version": 1, "ghook_version": "0.0.1"}"#)?;
    door.wait_for_stamp("stale_version").await?;
    let body = door.status().await?;
    assert_eq!(body["hook_runtime"]["state"], json!("stale_version"));
    assert_eq!(body["status"], json!("degraded"), "a stale ghook degrades");
    Ok(())
}

#[tokio::test]
async fn status_answers_python_defaults_when_the_backend_fails() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    // Backend-down MCP rows come from the hub: every configured server, its tools counted.
    let project = Uuid::new_v4();
    db.client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'obs-status-mcp')",
            &[&project],
        )
        .await?;
    for (name, enabled, transport, tools) in [
        ("obs-status-beta", false, "stdio", 0_usize),
        ("obs-status-alpha", true, "http", 2),
    ] {
        let server = Uuid::new_v4();
        db.client
            .execute(
                "INSERT INTO mcp_servers (id, name, project_id, transport, enabled)
                 VALUES ($1, $2, $3, $4, $5)",
                &[&server, &name, &project, &transport, &enabled],
            )
            .await?;
        for tool in 0..tools {
            let tool_name = format!("{name}-tool-{tool}");
            db.client
                .execute(
                    "INSERT INTO tools (id, mcp_server_id, name) VALUES ($1, $2, $3)",
                    &[&Uuid::new_v4(), &server, &tool_name],
                )
                .await?;
        }
    }
    let door = StatusDoor::new(&db, Ports::default()).await?;
    let mcp_row = |enabled: bool, transport: &str, tools: u64| {
        json!({
            "connected": false, "status": "not_started", "enabled": enabled,
            "transport": transport, "health": null, "consecutive_failures": 0,
            "last_health_check": null, "response_time_ms": null, "last_error": null,
            "tool_count": tools,
        })
    };
    let postgres = native_postgres(&db, &Value::Null, &Value::Null).await?;

    for (script, timed_out, failed) in [
        (
            Script::Fail(InternalCallError::Unavailable),
            json!([]),
            json!({"python_backend": "Unavailable"}),
        ),
        (
            Script::Fail(InternalCallError::BadGateway("fixture".into())),
            json!([]),
            json!({"python_backend": "BadGateway"}),
        ),
        (
            Script::Answer(500, b"{\"detail\": \"boom\"}".to_vec()),
            json!([]),
            json!({"python_backend": "NonSuccess"}),
        ),
        (
            Script::Answer(200, b"not json".to_vec()),
            json!([]),
            json!({"python_backend": "NotJson"}),
        ),
        (
            Script::Slow(python_reply()),
            json!(["python_backend"]),
            json!({}),
        ),
    ] {
        door.python.set(script);
        let started = Instant::now();
        let body = door.status().await?;
        assert!(
            started.elapsed() < Duration::from_millis(3_000),
            "the status answers within its collection budget"
        );
        let label = format!("{failed} {timed_out}");
        let server = &body["server"];
        assert_eq!(server["test_mode"], json!(true), "{label}: server");
        assert_eq!(server["running"], json!(true), "{label}: server");
        assert!(
            server["uptime_seconds"].as_f64().is_some(),
            "{label}: uptime"
        );
        let mut expected = python_defaults(server);
        let fields = object_mut(&mut expected);
        fields.insert("status".into(), json!("degraded"));
        fields.insert(
            "mcp_servers".into(),
            json!({
                "obs-status-alpha": mcp_row(true, "http", 2),
                "obs-status-beta": mcp_row(false, "stdio", 0),
            }),
        );
        fields.insert("mcp_tools_cached".into(), json!(2));
        fields.insert("memory".into(), body["memory"].clone());
        fields.insert("hook_runtime".into(), absent_hook_runtime(door.home.path()));
        fields.insert("response_time_ms".into(), body["response_time_ms"].clone());
        fields.insert(
            "status_collection".into(),
            json!({"complete": false, "budget_seconds": BUDGET_SECONDS,
                "timed_out": timed_out, "failed": failed}),
        );
        fields.insert("postgres".into(), postgres.clone());
        assert_eq!(body, expected, "{label}: Python's empty status");
        // Memory takes Python's empty counts; its stores read unavailable.
        let memory = &body["memory"];
        assert_eq!(memory["count"], json!(0), "{label}: memory");
        assert_eq!(memory["by_type"], json!({}), "{label}: memory");
        assert_eq!(memory["recent_count"], json!(0), "{label}: memory");
        assert_eq!(memory["qdrant"]["healthy"], json!(false), "{label}: qdrant");
        assert_eq!(
            memory["falkordb"]["healthy"],
            json!(false),
            "{label}: falkordb"
        );
        assert_eq!(
            door.python.take_calls(),
            [(Method::GET, STATUS.to_owned(), None)],
            "{label}: one internal GET"
        );
    }
    Ok(())
}

#[tokio::test]
async fn status_takes_bound_ports_as_given() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    let verification = Arc::new(Verification(Mutex::new(Some(
        json!({"healthy": false, "checked_at": "fixture"}),
    ))));
    let rows = vec![json!({"endpoint": "native-row", "healthy": true})];
    let door = StatusDoor::new(
        &db,
        Ports {
            verification: Some(Arc::clone(&verification)),
            endpoints: Some(Arc::new(Endpoints(rows.clone()))),
            ..Ports::default()
        },
    )
    .await?;
    let reply = python_reply();
    door.python.answer(&reply);

    let body = door.status().await?;
    let code_index = &body["postgres"]["code_index"];
    assert_eq!(
        code_index["verification"],
        json!({"healthy": false, "checked_at": "fixture"}),
        "the bound verification, not the reply's"
    );
    assert_eq!(
        code_index["healthy"],
        json!(false),
        "an unhealthy verification"
    );
    assert_eq!(body["status"], json!("degraded"));
    assert_eq!(body["degraded_services"], json!(["code_index_bm25"]));
    assert_eq!(body["generation_endpoints"], json!(rows), "the bound rows");

    // A bound port's None is null, with no fallback to the reply.
    *verification.0.lock().expect("verification") = None;
    let body = door.status().await?;
    let expected = native_postgres(&db, &json!("fixture-host"), &Value::Null).await?;
    assert_eq!(body["postgres"], expected, "bound None is null");
    assert_eq!(body["degraded_services"], json!([]));

    // With the backend down the bound ports still answer.
    door.python
        .set(Script::Fail(InternalCallError::Unavailable));
    *verification.0.lock().expect("verification") = Some(json!({"healthy": true}));
    let body = door.status().await?;
    assert_eq!(
        body["postgres"]["code_index"]["verification"],
        json!({"healthy": true})
    );
    assert_eq!(body["generation_endpoints"], json!(rows));
    Ok(())
}

/// A bound connection port replaces Python's external rows with the hub's servers and their
/// live state; Python's internal rows stay, and no configuration value reaches the body.
#[tokio::test]
async fn status_reports_the_bound_mcp_connections() -> Result<()> {
    const MARKER: &str = "obs-status-configuration-marker";
    let db = open_db().await?;
    seed_operator(&db).await?;
    let mut connections = BTreeMap::new();
    let mut expected = serde_json::Map::new();
    for (name, enabled, connection, state) in [
        (
            "obs-mcp-connected",
            true,
            Some(McpConnection {
                connected: true,
                ..Default::default()
            }),
            json!({"connected": true, "status": "connected", "health": "healthy",
                "consecutive_failures": 0}),
        ),
        (
            "obs-mcp-failed",
            true,
            Some(McpConnection {
                failed_connects: 3,
                ..Default::default()
            }),
            json!({"connected": false, "status": "failed", "health": "degraded",
                "consecutive_failures": 3}),
        ),
        (
            "obs-mcp-unconfigured",
            true,
            Some(McpConnection {
                needs_configuration: true,
                ..Default::default()
            }),
            json!({"connected": false, "status": "needs_configuration", "health": "unknown",
                "consecutive_failures": 0}),
        ),
        (
            "obs-mcp-pending",
            true,
            None,
            json!({"connected": false, "status": "pending", "health": "unknown",
                "consecutive_failures": 0}),
        ),
        (
            "obs-mcp-disabled",
            false,
            None,
            json!({"connected": false, "status": "disabled", "health": null,
                "consecutive_failures": 0}),
        ),
    ] {
        let id = Uuid::new_v4();
        let marked = json!({ "FIXTURE": MARKER });
        db.client
            .execute(
                "INSERT INTO mcp_servers
                     (id, name, project_id, transport, enabled, command, args, env, headers, url)
                 VALUES ($1, $2, $3, 'stdio', $4, $5, $6, $7, $7, $5)",
                &[
                    &id,
                    &name,
                    &db.project,
                    &enabled,
                    &MARKER,
                    &json!([MARKER]),
                    &marked,
                ],
            )
            .await?;
        db.client
            .execute(
                "INSERT INTO tools (id, mcp_server_id, name) VALUES ($1, $2, 'fixture-tool')",
                &[&Uuid::new_v4(), &id],
            )
            .await?;
        if let Some(connection) = connection {
            connections.insert(id, connection);
        }
        let mut row = json!({"enabled": enabled, "transport": "stdio", "last_health_check": null,
            "response_time_ms": null, "last_error": null, "tool_count": 1});
        object_mut(&mut row).extend(object_mut(&mut state.clone()).clone());
        expected.insert(name.to_owned(), row);
    }
    let door = StatusDoor::new(
        &db,
        Ports {
            mcp: Some(Arc::new(Connections(connections))),
            ..Ports::default()
        },
    )
    .await?;

    let internal = json!({"connected": true, "status": "connected", "internal": true});
    let mut reply = python_reply();
    object_mut(&mut reply["mcp_servers"]).insert("gobby-fixture".into(), internal.clone());
    door.python.answer(&reply);
    let body = door.status().await?;
    let mut with_internal = expected.clone();
    with_internal.insert("gobby-fixture".into(), internal);
    assert_eq!(body["mcp_servers"], Value::Object(with_internal));
    assert_eq!(body["internal_tools_count"], json!(11));
    assert_eq!(
        body["mcp_tools_cached"],
        json!(16),
        "11 internal, 5 external"
    );
    assert!(!body.to_string().contains(MARKER));

    door.python
        .set(Script::Fail(InternalCallError::Unavailable));
    let body = door.status().await?;
    assert_eq!(body["mcp_servers"], Value::Object(expected));
    assert_eq!(body["mcp_tools_cached"], json!(5));
    assert!(!body.to_string().contains(MARKER));
    Ok(())
}

/// When the reader call fails (here the function is gone), the preload list is Python's,
/// and the body carries no database detail.
#[tokio::test]
async fn status_takes_the_reply_preload_when_the_reader_call_fails() -> Result<()> {
    let db = open_db().await?;
    seed_operator(&db).await?;
    db.client
        .batch_execute("DROP FUNCTION gobby_shared_preload_libraries()")
        .await?;
    let door = StatusDoor::new(&db, Ports::default()).await?;

    let mut preloaded = python_reply();
    preloaded["postgres"]["preload_libraries"] = json!(["fixture-preload-a", "fixture-preload-b"]);
    door.python.answer(&preloaded);
    let listed = door.status().await?;
    assert_eq!(
        listed["postgres"]["preload_libraries"],
        json!(["fixture-preload-a", "fixture-preload-b"]),
        "the reply's list when the reader call fails"
    );
    assert_eq!(
        listed["postgres"]["healthy"],
        json!(true),
        "a failed reader call fails no other postgres read"
    );

    door.python.answer(&python_reply());
    let bare = door.status().await?;
    assert_eq!(
        bare["postgres"]["preload_libraries"],
        json!([]),
        "[] when the reply has no list"
    );

    let config: tokio_postgres::Config = db.url().parse()?;
    let mut details: Vec<String> = [
        "gobby_shared_preload_libraries",
        "42883",
        "does not exist",
        "postgresql://",
    ]
    .map(str::to_owned)
    .to_vec();
    details.extend(config.get_user().map(str::to_owned));
    details.extend(config.get_ports().iter().map(|port| format!(":{port}")));
    details.extend(config.get_hosts().iter().filter_map(|host| match host {
        tokio_postgres::config::Host::Tcp(host) => Some(host.clone()),
        #[cfg(unix)]
        tokio_postgres::config::Host::Unix(_) => None,
    }));
    for body in [&listed, &bare] {
        let text = body.to_string();
        for detail in &details {
            assert!(
                !text.contains(detail.as_str()),
                "the status body leaks database detail {detail:?}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn status_refuses_confined_browsers() -> Result<()> {
    let obs = FAMILIES
        .iter()
        .find(|family| family.name() == "obs")
        .expect("OBS family is registered");
    let scope = obs.browser_scope().expect("OBS declares a browser scope");
    assert_eq!(
        scope.object_scope(&Method::GET, STATUS),
        Some(ObjectScope::Refuse),
        "status serves the whole daemon, so a confined caller is refused"
    );

    let db = open_db().await?;
    seed_operator(&db).await?;
    let door = StatusDoor::new(&db, Ports::default()).await?;
    door.python.answer(&python_reply());
    let cookie = door.confined_cookie(db.project);
    let reply = door.get(Some(cookie.as_str())).await?;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.json()?,
        json!({"error": "Request rejected", "code": "browser_route_forbidden"})
    );
    assert!(
        door.python.take_calls().is_empty(),
        "a refused caller never reaches Python"
    );
    Ok(())
}

/// Python's `GhookRuntimeDiagnostic.to_dict` for a stamp under `home`.
fn diagnostic(
    home: &Path,
    state: &str,
    detail: &str,
    schema_version: Value,
    ghook_version: Value,
    response_capability: Value,
) -> Value {
    let compatible = match state {
        "compatible" => json!(true),
        "absent" => Value::Null,
        _ => json!(false),
    };
    json!({
        "state": state,
        "stamp_path": home.join("bin").join(".ghook-runtime.json").to_string_lossy(),
        "detail": detail,
        "expected_schema_version": 1,
        "minimum_ghook_version": ghook_pin(),
        "schema_version": schema_version,
        "ghook_version": ghook_version,
        "response_capability": response_capability,
        "compatible": compatible,
    })
}

#[test]
fn hook_runtime_rejects_an_oversized_valid_stamp() -> Result<()> {
    let home = tempfile::tempdir()?;
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin)?;
    let stamp = bin.join(".ghook-runtime.json");
    let mut contents = format!(
        r#"{{"schema_version":1,"ghook_version":"{}","response_capability":"oversized-fixture-marker"}}"#,
        ghook_pin()
    )
    .into_bytes();
    contents.resize(128 * 1024, b' ');
    std::fs::write(stamp, contents)?;

    let observation = hook_runtime::read(home.path());
    assert_eq!(
        observation.to_json(),
        diagnostic(
            home.path(),
            "malformed",
            "Runtime stamp could not be read (OSError).",
            Value::Null,
            Value::Null,
            Value::Null,
        )
    );
    assert!(observation.is_degraded());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn hook_runtime_rejects_a_fifo_without_waiting_for_a_writer() -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::time::timeout;

    const CHILD_HOME: &str = "GOBBY_TEST_HOOK_RUNTIME_FIFO_HOME";
    const READER_READY: &str = "FIFO fixture entering stamp observation";
    if let Some(home) = std::env::var_os(CHILD_HOME) {
        let home = Path::new(&home);
        writeln!(std::io::stdout(), "\n{READER_READY}")?;
        std::io::stdout().flush()?;
        let observation = hook_runtime::read(home);
        assert_eq!(
            observation.to_json(),
            diagnostic(
                home,
                "malformed",
                "Runtime stamp could not be read (OSError).",
                Value::Null,
                Value::Null,
                Value::Null,
            )
        );
        assert!(observation.is_degraded());
        return Ok(());
    }

    let home = tempfile::tempdir()?;
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin)?;
    let stamp = bin.join(".ghook-runtime.json");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&stamp)
            .status()?
            .success()
    );

    let mut reader = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "obs_status::hook_runtime_rejects_a_fifo_without_waiting_for_a_writer",
            "--nocapture",
        ])
        .env(CHILD_HOME, home.path())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let result: Result<()> = async {
        let stdout = reader.stdout.take().expect("child stdout is piped");
        let mut lines = BufReader::new(stdout).lines();
        timeout(Duration::from_secs(5), async {
            while let Some(line) = lines.next_line().await? {
                if line == READER_READY {
                    return Ok(());
                }
            }
            anyhow::bail!("FIFO reader child exited before starting the observation");
        })
        .await
        .map_err(|_| anyhow::anyhow!("FIFO reader child did not start the observation"))??;
        let status = timeout(Duration::from_secs(1), reader.wait())
            .await
            .map_err(|_| anyhow::anyhow!("FIFO observation must finish without a writer"))??;
        anyhow::ensure!(status.success(), "FIFO observation failed: {status}");
        Ok(())
    }
    .await;
    if result.is_err() && reader.try_wait()?.is_none() {
        match reader.kill().await {
            Ok(()) => {}
            Err(error) if reader.try_wait()?.is_none() => return Err(error.into()),
            Err(_) => {}
        }
    }
    result
}

#[test]
fn hook_runtime_classifies_the_stamp_as_python_does() -> Result<()> {
    let home = tempfile::tempdir()?;
    let bin = home.path().join("bin");
    let stamp = bin.join(".ghook-runtime.json");
    let pin = ghook_pin();
    let stale = "Runtime stamp ghook_version must be a semantic version string.";
    let not_json = "Runtime stamp is not valid UTF-8 JSON.";
    let schema = "Runtime stamp schema_version must be a positive integer.";

    let absent = hook_runtime::read(home.path());
    assert_eq!(absent.to_json(), absent_hook_runtime(home.path()));
    assert!(!absent.is_degraded(), "absent is not degraded");

    std::fs::create_dir_all(&stamp)?;
    let unreadable = hook_runtime::read(home.path());
    assert_eq!(
        unreadable.to_json(),
        diagnostic(
            home.path(),
            "malformed",
            "Runtime stamp could not be read (IsADirectoryError).",
            Value::Null,
            Value::Null,
            Value::Null,
        )
    );
    assert!(unreadable.is_degraded());
    std::fs::remove_dir(&stamp)?;

    let compatible_detail =
        "ghook runtime stamp matches the daemon envelope schema and version policy.";
    let cases: Vec<(Vec<u8>, Value)> = vec![
        (
            vec![0xff, 0xfe, 0x7b],
            diagnostic(
                home.path(),
                "malformed",
                not_json,
                Value::Null,
                Value::Null,
                Value::Null,
            ),
        ),
        (
            b"{not json".to_vec(),
            diagnostic(
                home.path(),
                "malformed",
                not_json,
                Value::Null,
                Value::Null,
                Value::Null,
            ),
        ),
        (
            b"[1, 2]".to_vec(),
            diagnostic(
                home.path(),
                "malformed",
                "Runtime stamp must contain a JSON object.",
                Value::Null,
                Value::Null,
                Value::Null,
            ),
        ),
        (
            br#"{"schema_version": 0, "ghook_version": "1.0.0"}"#.to_vec(),
            diagnostic(
                home.path(),
                "malformed",
                schema,
                Value::Null,
                Value::Null,
                Value::Null,
            ),
        ),
        (
            br#"{"schema_version": true, "ghook_version": "1.0.0"}"#.to_vec(),
            diagnostic(
                home.path(),
                "malformed",
                schema,
                Value::Null,
                Value::Null,
                Value::Null,
            ),
        ),
        (
            br#"{"schema_version": 1.0, "ghook_version": "1.0.0"}"#.to_vec(),
            diagnostic(
                home.path(),
                "malformed",
                schema,
                Value::Null,
                Value::Null,
                Value::Null,
            ),
        ),
        (
            br#"{"schema_version": 1, "ghook_version": "one"}"#.to_vec(),
            diagnostic(
                home.path(),
                "malformed",
                stale,
                json!(1),
                Value::Null,
                Value::Null,
            ),
        ),
        (
            br#"{"schema_version": 2, "ghook_version": 7}"#.to_vec(),
            diagnostic(
                home.path(),
                "malformed",
                stale,
                json!(2),
                Value::Null,
                Value::Null,
            ),
        ),
        (
            br#"{"schema_version": 2, "ghook_version": "99.0.0",
                "response_capability": "hook-response.v1"}"#
                .to_vec(),
            diagnostic(
                home.path(),
                "schema_mismatch",
                "ghook envelope schema 2 does not match daemon schema 1.",
                json!(2),
                json!("99.0.0"),
                json!("hook-response.v1"),
            ),
        ),
        (
            br#"{"schema_version": 1, "ghook_version": " 0.0.1 ", "response_capability": ""}"#
                .to_vec(),
            diagnostic(
                home.path(),
                "stale_version",
                &format!("ghook 0.0.1 is below the managed minimum {pin} for envelope schema 1."),
                json!(1),
                json!("0.0.1"),
                Value::Null,
            ),
        ),
        (
            format!(r#"{{"schema_version": 1, "ghook_version": "{pin}"}}"#).into_bytes(),
            diagnostic(
                home.path(),
                "compatible",
                compatible_detail,
                json!(1),
                json!(pin),
                Value::Null,
            ),
        ),
        (
            br#"{"schema_version": 1, "ghook_version": "v99.0.0-rc.1",
                "response_capability": "hook-response.v1"}"#
                .to_vec(),
            diagnostic(
                home.path(),
                "compatible",
                compatible_detail,
                json!(1),
                json!("v99.0.0-rc.1"),
                json!("hook-response.v1"),
            ),
        ),
    ];
    std::fs::create_dir_all(&bin)?;
    for (contents, expected) in cases {
        std::fs::write(&stamp, &contents)?;
        let read = hook_runtime::read(home.path());
        let label = String::from_utf8_lossy(&contents).into_owned();
        let json = read.to_json();
        assert_eq!(json, expected, "{label}");
        let keys: Vec<&String> = json.as_object().expect("object").keys().collect();
        let python_keys: Vec<&String> = expected.as_object().expect("object").keys().collect();
        assert_eq!(keys, python_keys, "{label}: Python's key order");
        assert_eq!(
            read.is_degraded(),
            expected["state"] != json!("compatible"),
            "{label}: degraded"
        );
    }
    Ok(())
}

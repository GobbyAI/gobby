//! Task read routing through the real front door, against recorded Python answers.
//!
//! Every test builds its doors over the compiled `FAMILIES` plus the Tasks family, which the
//! activation commit registers in `FAMILIES`, with the `tasks` entry of the
//! `front_door.routes` map set as the case needs, a family context whose serve pool reads an
//! isolated, seeded run database, and a fake Python backend that answers the recorded Python
//! response and logs each request it receives. The doors are driven in-process with
//! `FrontDoor::handle`.
//!
//! Each test runs its setup, then its Proxy leg, which must answer the recording, then its native
//! leg. Native failures are collected per vector and reported together.
//!
//! The tests count three things without naming any Tasks symbol:
//! - requests that reached Python, from the fake backend's log;
//! - native reads, as the connections the door's dedicated serve pool opened. No other part of
//!   the door holds that pool, so a request that never reaches a native handler opens none;
//! - native MCP dispatches, as the passes of a recording dispatch policy.
//!
//! Compare legs are read from the compare log.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Request, Response};
use bytes::Bytes;
use gobby_core::admission::{AgentClaims, InternalCall, InternalCallError, OutboundRequest};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::capability_token::SESSION_TOKEN_KIND;
use gobby_core::family::lifecycle::start_families;
use gobby_core::family::{BackendStatus, ConfigEpoch, Extensions as ContextExtensions};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::browser::{
    BROWSER_COOKIE_PREFIX, BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
    SESSION_SECONDS,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::compare::{CompareLog, Outcome, Record, log_path};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::front_door::registry::activation_plan;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::compare::CompareBackend;
use gobby_daemon::mcp::compat_client::{
    CALL_REPLY_MAX_BYTES, COMPAT_CALL_PATH, CompatClient, LARGE_REPLY_PERMITS,
};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::proxy_backend::ProxyBackend;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_daemon::mcp::rest::CALL_PATH;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::mcp::runtime::NativeRuntime;
use gobby_daemon::mcp::session::OwnerKey;
use gobby_daemon::mcp::surface::GatewayMount;
#[cfg(unix)]
use gobby_test_support::credentials::{mint_session_token, write_capability_signing_key};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::fixture_database::migrated_database;
use crate::http_replay::normalize::{document_rules, sort_collections};
use crate::mcp_runtime::{ContextHandles, no_node_name};

#[path = "tasks_read/close_replay.rs"]
mod close_replay;

/// The `front_door.routes` key of the native Tasks family.
const TASKS: &str = "tasks";
/// The path prefix the Tasks family owns.
const TASKS_PREFIX: &str = "/api/tasks";
/// The MCP servers whose read tools the Tasks family contributes to the production registry.
const TASK_SERVERS: [&str; 3] = ["gobby-tasks", "gobby-tasks-ops", "gobby-hub"];

/// The route families this suite mounts: the compiled `FAMILIES` plus the Tasks family. The
/// activation commit registers the Tasks family in `FAMILIES` and drops this list; until then a
/// production door has no Tasks family, so its `/api/tasks` requests stay with Python.
fn task_families() -> Vec<&'static dyn RouteFamily<FrontDoorState>> {
    let mut families = FAMILIES.to_vec();
    families.push(&gobby_tasks::family::TASKS);
    families
}

/// The Host every request carries and the loopback peer it arrives from.
const HOST: &str = "127.0.0.1:60887";
const PEER: &str = "127.0.0.1:4100";
/// The origin a browser request sends, inside the default CORS list.
const ORIGIN: &str = "http://localhost:5173";

/// The capability signing key agent tokens are signed with.
#[cfg(unix)]
const SIGNING_KEY: [u8; 32] = [0x6b; 32];
/// The operator's API key seed: the hub key the recorder's `operator` credential stands for.
const OPERATOR_SEED: [u8; 32] = [0x3d; 32];
/// The user every browser cookie is minted for, and the machine every credential names.
const USER: &str = "7f000000-0000-4000-8000-000000000001";
const MACHINE: &str = "7f000000-0000-4000-8000-000000000002";
/// The session a browser cookie's capability belongs to, and one whose capability is revoked.
const CALLER_SESSION: &str = "7f000000-0000-4000-8000-000000000003";
const REVOKED_SESSION: &str = "7f000000-0000-4000-8000-000000000004";
/// The session an agent token is bound to.
const AGENT_SESSION: &str = "7f000000-0000-4000-8000-000000000005";
/// The lifetime of a minted credential, in seconds.
const TOKEN_TTL: i64 = 3600;

/// The projects each replayed case seeds, as the recorder seeded them: `uuid5(PILOT_NS, name)`
/// for the case project and `uuid5(PILOT_NS, "{name}/peer")` for an aliased peer
/// (tests/contracts/recorder_v3_seeds.py:34, :162-164, :247-251).
const CASE_PROJECTS: &[(&str, &str, Option<&str>)] = &[
    (
        "tasks_http_list_default",
        "2282fe52-484e-5551-9d2b-010980c997a3",
        None,
    ),
    (
        "tasks_http_list_page_2",
        "7368d55f-1dce-5459-8cb3-8dbb185aa114",
        None,
    ),
    (
        "tasks_http_list_unknown_project",
        "549c48e3-f25f-583e-9e9b-0e4b5e18ba35",
        None,
    ),
    (
        "tasks_http_list_limit_zero",
        "62f99484-7314-5a68-ae69-7b2abf9652a0",
        None,
    ),
    (
        "tasks_http_get_uuid",
        "0d1ba09c-adbb-5592-a7b5-53e7534b6ebc",
        None,
    ),
    (
        "tasks_http_get_numeric",
        "424ffcfd-f130-52e3-9337-b01ec22b9dd7",
        None,
    ),
    (
        "tasks_http_get_pct23_seq",
        "401eed9c-e7de-58f1-aa98-408261ae397a",
        None,
    ),
    (
        "tasks_http_get_dotted",
        "56c57bce-572e-5802-86c0-43d5519bb6f9",
        None,
    ),
    (
        "tasks_http_get_missing_uuid",
        "5633e157-e9dc-5c59-91f7-252cac971101",
        None,
    ),
    (
        "tasks_http_get_missing_seq",
        "6ddae86f-eee7-56ae-8f83-54b99f5cdbf5",
        None,
    ),
    (
        "tasks_http_get_seq_malformed",
        "5d129fb0-7c00-5d58-9653-4890bcb951f9",
        None,
    ),
    (
        "tasks_http_get_invalid_bearer_garbage",
        "728afb57-53e8-591a-a386-d6985f0b9c15",
        None,
    ),
    (
        "tasks_http_comments_list_paged_thread",
        "30d28cc9-aab0-50a4-95f5-f29e1a981353",
        None,
    ),
    (
        "tasks_http_comments_list_missing_task",
        "6dd9551b-537f-51cb-8773-60c96cc85667",
        None,
    ),
    (
        "tasks_http_comments_list_limit_501",
        "a424d52c-9d81-5949-b00d-66df779f4f8b",
        None,
    ),
    (
        "tasks_http_dependencies_list_both",
        "de430985-2bdf-5fe3-95c5-e390df1482e6",
        None,
    ),
    (
        "tasks_http_dependencies_list_truncated",
        "bacf3ef4-13b0-5e70-86e7-10e4a1df2f9e",
        None,
    ),
    (
        "tasks_http_dependencies_list_missing",
        "4c6c2831-2bec-50d3-8a3e-6a593c1e3881",
        None,
    ),
    (
        "tasks_http_dependencies_list_bad_direction",
        "eed5d72b-74a7-559d-a3d1-6f536abc9e19",
        None,
    ),
    (
        "tasks_http_get_browser_cross_project",
        "27a9ecc6-0790-5318-bd3f-c0f528490f25",
        Some("004b28e0-e287-5e09-935e-9acac5e66015"),
    ),
    (
        "tasks_http_list_browser_omitted_project",
        "c21b430f-d17d-54ce-b54c-57d76c2a34c6",
        Some("f9722aaa-f2e0-5195-b03b-67fb4ab1005f"),
    ),
    (
        "tasks_http_dependencies_list_browser",
        "07690fce-45a6-5c6e-85d0-5f9824d674d9",
        None,
    ),
    (
        "tasks_http_authority_foreign_project_get",
        "bc48e571-478e-54ce-8a0d-f835cb390524",
        Some("d633078b-9f75-5b9d-bf64-7b1a313c3543"),
    ),
    (
        "tasks_http_list_preflight",
        "056b8fa4-e462-5cc7-8201-4397449985ac",
        None,
    ),
    (
        "tasks_http_get_preflight",
        "7f2276a1-d4fd-5c1b-aee3-cec3b2926942",
        None,
    ),
    (
        "tasks_http_comments_list_preflight",
        "7b9092c4-7811-56c6-92f3-d632258b4939",
        None,
    ),
    (
        "tasks_http_dependencies_list_preflight",
        "6c3439b7-ea4a-5441-938b-00b1733fce7f",
        None,
    ),
    (
        "tasks_http_close_preflight",
        "08c871fb-2676-526e-8386-1c93a12a21f2",
        None,
    ),
    (
        "tasks_http_preflight_disallowed_origin",
        "f3a97c5f-f584-5b61-8cdf-428a616261f9",
        None,
    ),
    (
        "tasks_mcp_suggest_next_task_ok",
        "da5768aa-fdab-52ab-83a0-a11818c9e9d9",
        None,
    ),
];

// ---------------------------------------------------------------------------------------------
// Recordings
// ---------------------------------------------------------------------------------------------

fn v3_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

/// The recording file of `case`.
fn recording(case: &str) -> Value {
    let path = v3_dir().join(format!("{case}.json"));
    let bytes = std::fs::read(&path).unwrap_or_else(|error| panic!("{case} is recorded: {error}"));
    serde_json::from_slice(&bytes).expect("a recording is JSON")
}

/// The case project and the aliased peer project `case` seeds.
fn case_projects(case: &str) -> (&'static str, Option<&'static str>) {
    CASE_PROJECTS
        .iter()
        .find(|(name, _, _)| *name == case)
        .map(|(_, project, peer)| (*project, *peer))
        .unwrap_or_else(|| panic!("{case} names its seeded projects in CASE_PROJECTS"))
}

/// One recorded HTTP request and the answer Python gave it.
#[derive(Clone)]
struct Exchange {
    case: String,
    method: Method,
    /// The path and query, as a client sends them.
    target: String,
    headers: Vec<(String, String)>,
    body: Option<Value>,
    status: u16,
    response_headers: Vec<(String, String)>,
    response_body: Value,
    /// The collections the recording declares `unordered`, with the field each is sorted by.
    unordered: Vec<(String, String)>,
}

impl Exchange {
    /// The recorded exchange of `case`.
    fn recorded(case: &str) -> Self {
        let recorded = recording(case);
        Self::from_recording(case, &recorded)
    }

    fn from_recording(case: &str, recorded: &Value) -> Self {
        let request = &recorded["request"];
        let response = &recorded["response"];
        assert_eq!(
            recorded["mask"],
            json!([]),
            "{case} is compared whole, so it carries no mask"
        );
        let declared = recorded["normalizers"].as_object().into_iter().flatten();
        let (unordered, fields) = document_rules(declared).expect("the recording's normalizers");
        assert!(
            fields.is_empty(),
            "{case} is compared whole, so it normalizes no field"
        );
        let mut target = request["path"]
            .as_str()
            .expect("a recorded path")
            .to_owned();
        let query: Vec<String> = request["query"]
            .as_object()
            .map(|query| {
                query
                    .iter()
                    .map(|(name, value)| {
                        format!("{name}={}", value.as_str().expect("a query value"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !query.is_empty() {
            target = format!("{target}?{}", query.join("&"));
        }
        Self {
            case: case.to_owned(),
            method: Method::from_bytes(request["method"].as_str().expect("a method").as_bytes())
                .expect("an HTTP method"),
            target,
            headers: pairs(&request["headers"]),
            body: Some(request["body"].clone()).filter(|body| !body.is_null()),
            status: u16::try_from(response["status"].as_u64().expect("a recorded status"))
                .expect("a status code"),
            response_headers: pairs(&response["headers"]),
            response_body: response["body"].clone(),
            unordered,
        }
    }

    /// An exchange the recorder did not capture: Python's answer as its source states it.
    fn cited(case: &str, method: Method, target: &str, status: u16, body: Value) -> Self {
        Self {
            case: case.to_owned(),
            method,
            target: target.to_owned(),
            headers: Vec::new(),
            body: None,
            status,
            response_headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            response_body: body,
            unordered: Vec::new(),
        }
    }

    /// `body` with the collections the recording declares `unordered` sorted by their key, as the
    /// recorder sorted them: Python reads them without an ORDER BY
    /// (`storage/task_dependencies.py:107-121`).
    fn normalized(&self, body: &Value) -> Result<Value, String> {
        let mut document = json!({"response": {"body": body}});
        sort_collections(&mut document, &self.unordered).map_err(|error| error.to_string())?;
        Ok(document["response"]["body"].take())
    }

    /// The same exchange sent with `headers` in place of the recorded request headers.
    fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
    }

    /// The recorded response as the fake Python sends it.
    fn canned(&self) -> Canned {
        let body = match &self.response_body {
            Value::String(text) => Bytes::from(text.clone()),
            other => Bytes::from(other.to_string()),
        };
        Canned {
            status: self.status,
            headers: self.response_headers.clone(),
            body,
        }
    }
}

/// The string pairs of a recorded header object.
fn pairs(headers: &Value) -> Vec<(String, String)> {
    headers
        .as_object()
        .map(|headers| {
            headers
                .iter()
                .map(|(name, value)| {
                    (
                        name.clone(),
                        value.as_str().expect("a header value").to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// The run database
// ---------------------------------------------------------------------------------------------

/// A fresh run database with the schema applied.
fn run_database() -> RunDatabase {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => panic!("DATABASE_URL must name the isolated test hub"),
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    migrated_database(&guard).expect("start a migrated run database")
}

/// A run database seeded with each of `cases`, as the recorder seeded it.
fn seeded(cases: &[&str]) -> RunDatabase {
    let run = run_database();
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    for case in cases {
        seed_case(&mut client, case);
    }
    run
}

/// Inserts `case`'s projects, then runs its recorded seed SQL.
fn seed_case(client: &mut postgres::Client, case: &str) {
    let (project, peer) = case_projects(case);
    insert_project(client, project, case);
    if let Some(peer) = peer {
        insert_project(client, peer, &format!("{case}-peer"));
    }
    for step in recording(case)["seed"].as_array().into_iter().flatten() {
        if let Some(file) = step["sql"].as_str() {
            let sql = std::fs::read_to_string(v3_dir().join("seeds").join(file))
                .unwrap_or_else(|error| panic!("{case} seed {file} is readable: {error}"));
            client
                .batch_execute(&sql)
                .unwrap_or_else(|error| panic!("{case} seed {file} applies: {error}"));
        }
    }
}

/// Read the durable contents of each application table in one consistent snapshot.
fn database_contents(url: &str) -> BTreeMap<String, Value> {
    let mut client = connect_readwrite_without_grant(url).expect("connect the run database");
    let mut transaction = client
        .build_transaction()
        .isolation_level(postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .expect("begin a read-only census");
    let tables = transaction
        .query(
            "SELECT tablename, quote_ident(tablename) FROM pg_tables WHERE schemaname = 'public'",
            &[],
        )
        .expect("list application tables");
    let contents = tables
        .into_iter()
        .map(|table| {
            let name: String = table.get(0);
            let quoted: String = table.get(1);
            let statement = format!(
                "SELECT coalesce(jsonb_agg(item ORDER BY item), '[]'::jsonb)::text \
                 FROM (SELECT to_jsonb(entry) AS item FROM public.{quoted} AS entry) AS entries"
            );
            let rows: String = transaction
                .query_one(&statement, &[])
                .unwrap_or_else(|error| panic!("take a census of {name}: {error}"))
                .get(0);
            (
                name,
                serde_json::from_str(&rows).expect("PostgreSQL returned JSON"),
            )
        })
        .collect();
    transaction.commit().expect("finish the census");
    contents
}

fn changed_entries<K: Ord + Clone, V: PartialEq>(
    before: &BTreeMap<K, V>,
    after: &BTreeMap<K, V>,
) -> Vec<K> {
    before
        .keys()
        .chain(after.keys())
        .filter(|key| before.get(*key) != after.get(*key))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[derive(PartialEq, Eq)]
enum FileState {
    Directory,
    Link(PathBuf),
    File(Vec<u8>),
}

fn file_contents(root: &Path) -> BTreeMap<PathBuf, FileState> {
    fn collect(root: &Path, directory: &Path, state: &mut BTreeMap<PathBuf, FileState>) {
        for entry in std::fs::read_dir(directory).expect("read isolated state directory") {
            let entry = entry.expect("read isolated state entry");
            let path = entry.path();
            let kind = entry.file_type().expect("read isolated state entry type");
            let contents = if kind.is_dir() {
                collect(root, &path, state);
                FileState::Directory
            } else if kind.is_symlink() {
                FileState::Link(std::fs::read_link(&path).expect("read isolated state symlink"))
            } else {
                FileState::File(std::fs::read(&path).expect("read isolated state file"))
            };
            state.insert(
                path.strip_prefix(root)
                    .expect("an owned relative path")
                    .to_owned(),
                contents,
            );
        }
    }

    let mut state = BTreeMap::new();
    collect(root, root, &mut state);
    state
}

fn insert_project(client: &mut postgres::Client, id: &str, name: &str) {
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, $2)",
            &[&id, &name],
        )
        .unwrap_or_else(|error| panic!("insert project {name}: {error}"));
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

// ---------------------------------------------------------------------------------------------
// The fake Python backend
// ---------------------------------------------------------------------------------------------

/// An answer the fake Python gives.
#[derive(Clone)]
struct Canned {
    status: u16,
    headers: Vec<(String, String)>,
    body: Bytes,
}

/// The method, target and body of one request the fake Python received.
type Relayed = (String, String, Bytes);

type Answers = Arc<Mutex<Vec<(String, String, Canned)>>>;

/// The status the fake Python answers a request it has no answer for.
const UNANSWERED: u16 = 418;

/// A Python backend that answers each request from its table and logs it.
struct Python {
    addr: SocketAddr,
    relayed: Arc<Mutex<Vec<Relayed>>>,
    answers: Answers,
    task: JoinHandle<()>,
}

impl Drop for Python {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Python {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake Python");
        let addr = listener.local_addr().expect("the fake Python's address");
        let relayed: Arc<Mutex<Vec<Relayed>>> = Arc::default();
        let answers: Answers = Arc::default();
        let (log, table) = (Arc::clone(&relayed), Arc::clone(&answers));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (log, table) = (Arc::clone(&log), Arc::clone(&table));
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let (log, table) = (Arc::clone(&log), Arc::clone(&table));
                        async move {
                            let (parts, body) = request.into_parts();
                            let body = body
                                .collect()
                                .await
                                .map(|body| body.to_bytes())
                                .unwrap_or_default();
                            Ok::<_, Infallible>(python_answer(&parts, body, &log, &table))
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self {
            addr,
            relayed,
            answers,
            task,
        }
    }

    /// Python answers `method target` with `canned`.
    fn answer(&self, method: &Method, target: &str, canned: Canned) {
        self.answers
            .lock()
            .expect("answers")
            .push((method.to_string(), target.to_owned(), canned));
    }

    /// Python answers the exchange's request with its recorded response.
    fn answer_exchange(&self, exchange: &Exchange) {
        self.answer(&exchange.method, &exchange.target, exchange.canned());
    }

    fn count(&self) -> usize {
        self.relayed.lock().expect("relays").len()
    }

    fn calls_to(&self, target: &str) -> usize {
        self.relayed
            .lock()
            .expect("the Python relay log")
            .iter()
            .filter(|(_, path, _)| path == target)
            .count()
    }

    /// The body of the last request the fake Python received, if any.
    fn last_body(&self) -> Option<Bytes> {
        self.relayed
            .lock()
            .expect("relays")
            .last()
            .map(|(_, _, body)| body.clone())
    }
}

fn python_answer(
    parts: &axum::http::request::Parts,
    body: Bytes,
    log: &Mutex<Vec<Relayed>>,
    table: &Mutex<Vec<(String, String, Canned)>>,
) -> Response<Full<Bytes>> {
    let method = parts.method.to_string();
    let target = parts.uri.path_and_query().map_or_else(
        || parts.uri.path().to_owned(),
        |target| target.as_str().to_owned(),
    );
    log.lock()
        .expect("relays")
        .push((method.clone(), target.clone(), body));
    let canned = table
        .lock()
        .expect("answers")
        .iter()
        .find(|(answer_method, answer_target, _)| {
            *answer_method == method && *answer_target == target
        })
        .map(|(_, _, canned)| canned.clone());
    let canned = canned.unwrap_or_else(|| Canned {
        status: UNANSWERED,
        headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
        body: Bytes::from(format!(
            "the fake Python has no answer for {method} {target}"
        )),
    });
    let mut response = Response::builder().status(canned.status);
    for (name, value) in &canned.headers {
        response = response.header(name.as_str(), value.as_str());
    }
    response
        .body(Full::new(canned.body))
        .expect("a fake Python answer")
}

// ---------------------------------------------------------------------------------------------
// Hub state and credentials
// ---------------------------------------------------------------------------------------------

/// The hub's liveness for agent tokens and browser cookie capabilities: every session is live
/// except [`REVOKED_SESSION`], and every session reference resolves to itself.
struct Hub;

fn live(claims: &AgentClaims) -> bool {
    claims.session_id != REVOKED_SESSION
}

impl AgentAuthority for Hub {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(live(claims)) })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move { Ok(Some(reference.to_owned())) })
    }
}

impl CapabilityLiveness for Hub {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(live(claims)) })
    }
}

/// Resolves the operator's key, and no other, to the operator.
struct OperatorKeys {
    hash: String,
}

impl KeyResolver for OperatorKeys {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((key_hash == self.hash).then(|| KeyIdentity {
                user_id: USER.to_owned(),
                machine_id: MACHINE.to_owned(),
                key_id: "tasks-read-operator".to_owned(),
            }))
        })
    }
}

fn operator_key() -> String {
    api_key_format::encode(&OPERATOR_SEED)
}

fn now_seconds() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_secs(),
    )
    .expect("the clock fits in an i64")
}

fn header(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

/// A dispatch policy that allows every call and counts each pass.
struct CountingPolicy {
    passes: Arc<Mutex<usize>>,
}

impl PreDispatch for CountingPolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            *self.passes.lock().expect("passes") += 1;
            Ok(PolicyOutcome::Allow)
        })
    }
}

/// Resolves no caller session reference.
struct NoSessions;

impl CallerSessions for NoSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async { None })
    }
}

/// The gateway session an MCP-session door holds for the operator's API key.
const MCP_SESSION: &str = "tasks-read-mcp-session";

/// The MCP protocol version the SDK sends on every request after the handshake.
const MCP_PROTOCOL: &str = "2025-06-18";

/// The owner of a session the operator's API key opened.
fn operator_owner() -> OwnerKey {
    OwnerKey::ApiKey {
        user_id: USER.to_owned(),
        machine_id: MACHINE.to_owned(),
        key_id: "tasks-read-operator".to_owned(),
    }
}

/// Resolves [`AGENT_SESSION`] to itself in `project`, or in the project the call names when
/// that is `project`; any other reference resolves to nothing.
struct CaseSessions {
    project: &'static str,
}

impl CallerSessions for CaseSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            (reference == AGENT_SESSION && project.is_none_or(|project| project == self.project))
                .then(|| CallContext::new(AGENT_SESSION, Some(self.project.to_owned())))
        })
    }
}

/// An internal caller that answers each session probe's `ping` with a result, so a held
/// session stays servable. It never reaches the fake Python.
struct PingAnswered;

impl InternalCall for PingAnswered {
    fn forward<'a>(
        &'a self,
        _inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            let bytes = outbound
                .body
                .collect()
                .await
                .map(|body| body.to_bytes())
                .unwrap_or_default();
            let ping: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let id = ping.get("id").cloned().unwrap_or(Value::Null);
            let answer = json!({"jsonrpc": "2.0", "id": id, "result": {}});
            Ok(Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(Body::from(answer.to_string()))
                .expect("a ping answer"))
        })
    }
}

// ---------------------------------------------------------------------------------------------
// The harness
// ---------------------------------------------------------------------------------------------

/// What every door of one test shares: the fake Python, the run database, the Gobby home that
/// holds the signing key, and the class B registry with its clock.
struct Harness {
    python: Python,
    db_url: String,
    home: tempfile::TempDir,
    registry: Arc<BrowserTestingRegistry>,
    /// Seconds added to the wall clock the class B registry reads.
    clock_offset: Arc<AtomicI64>,
}

/// One front door and what its native side touched.
struct TaskDoor {
    door: FrontDoor,
    /// The door's dedicated serve pool, which only native Tasks reads use.
    pool: Arc<Pool>,
    /// The native MCP dispatch passes.
    passes: Arc<Mutex<usize>>,
    /// The Gobby home the door's compare log is written under.
    log_home: tempfile::TempDir,
    /// The backend status an MCP-session door's session table watches, held open for the
    /// door's life.
    _status: Option<watch::Sender<BackendStatus>>,
}

/// A status, its headers and its body.
struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Bytes,
}

impl Answer {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    }

    fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }

    fn describe(&self) -> String {
        format!(
            "{} {}",
            self.status,
            String::from_utf8_lossy(&self.body)
                .chars()
                .take(400)
                .collect::<String>()
        )
    }
}

impl Harness {
    async fn new(run: &RunDatabase) -> Self {
        Self::with_database(run.url()).await
    }

    async fn with_database(url: &str) -> Self {
        let home = tempfile::tempdir().expect("a Gobby home");
        #[cfg(unix)]
        write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write the signing key");
        let clock_offset = Arc::new(AtomicI64::new(0));
        let offset = Arc::clone(&clock_offset);
        let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(move || {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |elapsed| elapsed.as_secs_f64());
            now + offset.load(Ordering::SeqCst) as f64
        })));
        Self {
            python: Python::start().await,
            db_url: url.to_owned(),
            home,
            registry,
            clock_offset,
        }
    }

    /// The operator's credential headers.
    fn operator(&self) -> Vec<(String, String)> {
        vec![header(
            "Authorization",
            &format!("Bearer {}", operator_key()),
        )]
    }

    /// The headers of a browser-testing cookie confined to `project` for `session`.
    fn cookie_for(&self, project: &str, session: &str) -> Vec<(String, String)> {
        let claims = AgentClaims {
            kind: SESSION_TOKEN_KIND.to_owned(),
            session_id: session.to_owned(),
            project_id: project.to_owned(),
            machine_id: MACHINE.to_owned(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: now_seconds(),
            exp: now_seconds() + TOKEN_TTL,
        };
        let token = self.registry.mint(USER, &claims);
        vec![
            header("Cookie", &format!("gobby_session={token}")),
            header("Origin", ORIGIN),
        ]
    }

    /// A live browser-testing cookie confined to `project`.
    fn cookie(&self, project: &str) -> Vec<(String, String)> {
        self.cookie_for(project, CALLER_SESSION)
    }

    /// A browser-testing cookie confined to `project` that expired before it is sent.
    fn expired_cookie(&self, project: &str) -> Vec<(String, String)> {
        let back = -(2.0 * SESSION_SECONDS) as i64;
        self.clock_offset.store(back, Ordering::SeqCst);
        let cookie = self.cookie(project);
        self.clock_offset.store(0, Ordering::SeqCst);
        cookie
    }

    /// The headers of a valid session token bound to `project` and [`AGENT_SESSION`].
    #[cfg(unix)]
    fn agent(&self, project: &str) -> Vec<(String, String)> {
        self.agent_for(AGENT_SESSION, project, MACHINE)
    }

    #[cfg(unix)]
    fn agent_for(&self, session: &str, project: &str, machine: &str) -> Vec<(String, String)> {
        let token = mint_session_token(
            &SIGNING_KEY,
            session,
            project,
            machine,
            now_seconds(),
            TOKEN_TTL,
        );
        vec![
            header("Authorization", &format!("Bearer {token}")),
            header("X-Gobby-Session-Id", session),
            header("X-Gobby-Project-Id", project),
        ]
    }

    /// A front door over the compiled families under `mount`, with the `tasks` route set to
    /// `tasks` (absent leaves the routes map empty), proxying to the fake Python. Its family
    /// context's serve pool reads the run database, and the activation entries of the `tasks`
    /// key run their `start` hook over that context before the table is built, as the daemon
    /// starts its families (`family_start.rs:168-169`). The native mount's runtime holds the
    /// production tool registry over the same pool, with every listed tool routed Native.
    async fn door(&self, tasks: Option<RouteBackend>, mount: GatewayMount) -> TaskDoor {
        self.build(tasks, mount, None, None).await
    }

    /// A native-mount door with native task routing whose gateway holds [`MCP_SESSION`] for
    /// the operator's API key, and whose caller sessions resolve [`AGENT_SESSION`] in
    /// `project`: an admitted API-key `/mcp` call meets every interception condition.
    async fn mcp_door(&self, project: &'static str) -> TaskDoor {
        self.build(
            Some(RouteBackend::Native),
            GatewayMount::Native,
            Some(project),
            None,
        )
        .await
    }

    async fn mcp_door_for(&self, project: &'static str, tool: &str, backend: Backend) -> TaskDoor {
        self.build(
            Some(RouteBackend::Native),
            GatewayMount::Native,
            Some(project),
            Some((ToolKey::new(TASK_SERVERS[0], tool), backend)),
        )
        .await
    }

    async fn build(
        &self,
        tasks: Option<RouteBackend>,
        mount: GatewayMount,
        mcp_project: Option<&'static str>,
        selection: Option<(ToolKey, Backend)>,
    ) -> TaskDoor {
        let new_pool = || {
            Arc::new(
                Pool::build(
                    &self.db_url,
                    PoolSettings {
                        max_size: 4,
                        application_name: "gobby-gdaemon-tasks-read-test".into(),
                        acquire_timeout: Duration::from_secs(5),
                    },
                )
                .expect("a run database pool"),
            )
        };
        let pool = new_pool();
        // Keep REST context, liveness and metrics queries out of the tool-read count.
        let tool_pool = if selection.is_some() && mcp_project.is_none() {
            new_pool()
        } else {
            Arc::clone(&pool)
        };
        let passes: Arc<Mutex<usize>> = Arc::default();
        let resolver: Arc<dyn KeyResolver> = Arc::new(OperatorKeys {
            hash: api_key_format::hash(&operator_key()),
        });
        let auth = Arc::new(
            AuthState::new(
                "tasks-read-front-door".into(),
                Some(resolver),
                PathBuf::new(),
            )
            .expect("auth state"),
        );
        let log_home = tempfile::tempdir().expect("a compare log home");
        let compare = Arc::new(CompareLog::open(log_home.path()).expect("the compare log"));
        // An MCP-session door's session table watches a running backend and probes it through
        // an internal caller that answers every ping.
        let (status, receiver) = match mcp_project {
            Some(_) => {
                let (status, receiver) = watch::channel(BackendStatus::Starting { pid: 100 });
                (Some(status), Some(receiver))
            }
            None => (None, None),
        };
        let mut handles = ContextHandles::new(receiver, ConfigEpoch::unpublished());
        handles.serve_pool = Some(Arc::clone(&pool));
        let context = match mount {
            GatewayMount::Proxy => handles.context(ContextExtensions::new()),
            GatewayMount::Native => {
                let mut extensions = ContextExtensions::new();
                let registry = production_registry(&mut ServeDeps {
                    composer_release: None,
                    pool: Arc::clone(&tool_pool),
                    services: &mut extensions,
                    #[cfg(unix)]
                    worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                        tokio::sync::watch::channel(None).1,
                    ),
                })
                .expect("the production registry composes");
                let per_tool = selection.is_some();
                let entries = match selection {
                    Some(entry) => vec![entry],
                    None => registry
                        .servers()
                        .flat_map(|(server, _)| {
                            registry.tools(server).map(move |tool| {
                                (ToolKey::new(server, tool.name()), Backend::Native)
                            })
                        })
                        .collect(),
                };
                let policy: Arc<dyn PreDispatch> = Arc::new(CountingPolicy {
                    passes: Arc::clone(&passes),
                });
                let table = BackendTable::new(entries, Some(Arc::clone(&policy)))
                    .expect("Native entries with a bound policy build");
                let sessions: Arc<dyn CallerSessions> = match mcp_project {
                    Some(project) => Arc::new(CaseSessions { project }),
                    None => Arc::new(NoSessions),
                };
                let mut tools = NativeTools::new(registry, table, sessions);
                if per_tool && mcp_project.is_none() {
                    let internal = InternalCaller::new(FrontDoorState::new(
                        self.python.addr,
                        BackendState::Down,
                        Arc::clone(&auth),
                    ));
                    let client =
                        CompatClient::new(internal, CALL_REPLY_MAX_BYTES, LARGE_REPLY_PERMITS);
                    tools = tools
                        .with_proxy(Arc::new(ProxyBackend::new(policy, client)))
                        .with_compare(CompareBackend::new(Arc::clone(&compare)));
                }
                extensions.insert(tools);
                if mcp_project.is_some() {
                    extensions.insert(Arc::new(PingAnswered) as Arc<dyn InternalCall>);
                }
                let context = handles
                    .install(extensions, GatewayMount::Native, no_node_name())
                    .await;
                if mcp_project.is_some() {
                    let table = context
                        .extension::<NativeRuntime>()
                        .and_then(|runtime| runtime.sessions().cloned())
                        .expect("the native mount holds a session table");
                    let snapshot = table.snapshot();
                    table
                        .admit(MCP_SESSION, operator_owner(), &snapshot)
                        .expect("the operator's MCP session is admitted");
                }
                context
            }
        };
        let context = Arc::new(context);
        let hub = Arc::new(Hub);
        let mut state = FrontDoorState {
            context: Arc::clone(&context),
            ..FrontDoorState::new(self.python.addr, BackendState::Down, auth)
        }
        .with_credential_home(self.home.path().to_owned())
        .with_agent_authority(hub.clone())
        .with_browser_testing(BrowserTestingOwner::Native, Arc::clone(&self.registry), hub);
        state.compare_log = Some(compare);
        let routes: BTreeMap<String, RouteBackend> = tasks
            .map(|backend| (TASKS.to_owned(), backend))
            .into_iter()
            .collect();
        let families = mount.families(&task_families());
        let tasks_entries: Vec<_> = activation_plan(&families, &routes)
            .into_iter()
            .filter(|entry| entry.family.name() == TASKS)
            .collect();
        if let Err(failure) = start_families(&tasks_entries, &context, Duration::from_secs(5)).await
        {
            panic!(
                "the {} family starts over the test context: {}",
                failure.family, failure.message
            );
        }
        let table = RouteTable::new(&families, &routes, &state);
        TaskDoor {
            door: FrontDoor::new(state, table),
            pool: tool_pool,
            passes,
            log_home,
            _status: status,
        }
    }
}

impl TaskDoor {
    async fn send(
        &self,
        method: &Method,
        target: &str,
        headers: &[(String, String)],
        body: Option<&Value>,
    ) -> Answer {
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(target)
            .header("host", HOST);
        for (name, value) in headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let body = match body {
            Some(body) => {
                builder = builder.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let request = builder.body(body).expect("a request");
        let peer: SocketAddr = PEER.parse().expect("a loopback peer");
        let response = self.door.handle(request, peer, false).await;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("a readable answer")
            .to_bytes();
        Answer {
            status,
            headers,
            body,
        }
    }

    /// Sends the exchange's request with its headers and `credential`.
    async fn exchange(&self, exchange: &Exchange, credential: &[(String, String)]) -> Answer {
        let mut headers = exchange.headers.clone();
        headers.extend_from_slice(credential);
        self.send(
            &exchange.method,
            &exchange.target,
            &headers,
            exchange.body.as_ref(),
        )
        .await
    }

    /// The connections the native side opened on the door's serve pool.
    fn native_reads(&self) -> usize {
        self.pool.status().size
    }

    fn dispatches(&self) -> usize {
        *self.passes.lock().expect("passes")
    }

    fn records(&self) -> Vec<Record> {
        std::fs::read_to_string(log_path(self.log_home.path()))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a compare record"))
            .collect()
    }
}

/// How `answer` differs from the exchange's Python answer: status, content type, the
/// `access-control-` headers when the recording carries any, and the body (JSON-equal under the
/// normalizers the recording declares, or byte-equal text).
fn answers_exchange(answer: &Answer, exchange: &Exchange) -> Result<(), String> {
    if answer.status != exchange.status {
        return Err(format!(
            "status {} where Python answered {}: {}",
            answer.status,
            exchange.status,
            answer.describe()
        ));
    }
    let recorded = |name: &str| {
        exchange
            .response_headers
            .iter()
            .find(|(recorded, _)| recorded.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    for name in ["content-type", "allow"] {
        if let Some(value) = recorded(name)
            && answer.header(name).as_deref() != Some(value.as_str())
        {
            return Err(format!(
                "{name} {:?} where Python answered {value:?}",
                answer.header(name)
            ));
        }
    }
    let cors_recorded: BTreeMap<String, String> = exchange
        .response_headers
        .iter()
        .filter(|(name, _)| name.to_ascii_lowercase().starts_with("access-control-"))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect();
    if !cors_recorded.is_empty() {
        let cors_answered: BTreeMap<String, String> = answer
            .headers
            .iter()
            .filter(|(name, _)| name.as_str().starts_with("access-control-"))
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    value.to_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        if cors_answered != cors_recorded {
            return Err(format!(
                "CORS headers {cors_answered:?} where Python answered {cors_recorded:?}"
            ));
        }
    }
    let same_body = match &exchange.response_body {
        Value::String(text) => answer.body == text.as_bytes(),
        expected => match answer.json() {
            Some(body) => exchange.normalized(&body)? == exchange.normalized(expected)?,
            None => false,
        },
    };
    if !same_body {
        return Err(format!(
            "body {} where Python answered {}",
            answer.describe(),
            exchange.response_body
        ));
    }
    Ok(())
}

/// The Proxy leg: the request reaches Python once and its answer is Python's. A failure here is
/// a harness fault, so it panics.
async fn proxy_leg(
    harness: &Harness,
    door: &TaskDoor,
    exchange: &Exchange,
    credential: &[(String, String)],
) {
    let before = harness.python.count();
    let answer = door.exchange(exchange, credential).await;
    assert_eq!(
        harness.python.count(),
        before + 1,
        "{}: the Proxy leg relays the request to Python once",
        exchange.case
    );
    if let Err(difference) = answers_exchange(&answer, exchange) {
        panic!(
            "{}: the Proxy leg answers as Python did: {difference}",
            exchange.case
        );
    }
}

/// The native leg: Python is not reached, and the answer is `expected`.
async fn native_leg(
    harness: &Harness,
    door: &TaskDoor,
    expected: &Exchange,
    credential: &[(String, String)],
) -> Result<Answer, String> {
    let before = harness.python.count();
    let answer = door.exchange(expected, credential).await;
    let relayed = harness.python.count() - before;
    if relayed != 0 {
        return Err(format!(
            "the request reached Python ({relayed} relay); no native tasks route served it"
        ));
    }
    answers_exchange(&answer, expected)?;
    Ok(answer)
}

/// The native leg of a request the front door must refuse before any handler: Python is not
/// reached, no native read runs, and the answer is `expected`.
async fn refused_leg(
    harness: &Harness,
    door: &TaskDoor,
    expected: &Exchange,
    credential: &[(String, String)],
) -> Result<(), String> {
    native_leg(harness, door, expected, credential).await?;
    match door.native_reads() {
        0 => Ok(()),
        reads => Err(format!(
            "{reads} native read(s) ran for a request refused before its handler"
        )),
    }
}

/// Records `result` under `name`.
fn check(failures: &mut Vec<String>, name: &str, result: Result<(), String>) {
    if let Err(error) = result {
        failures.push(format!("{name}: {error}"));
    }
}

fn report(failures: &[String], what: &str) {
    assert!(failures.is_empty(), "{what}:\n{}", failures.join("\n"));
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

/// The owned GETs, each replayed with the operator's key against its recorded seed.
const OWNED_GETS: &[&str] = &[
    "tasks_http_list_default",
    "tasks_http_list_page_2",
    "tasks_http_list_unknown_project",
    "tasks_http_list_limit_zero",
    "tasks_http_get_uuid",
    "tasks_http_get_numeric",
    "tasks_http_get_pct23_seq",
    "tasks_http_get_missing_seq",
    "tasks_http_get_seq_malformed",
    "tasks_http_comments_list_paged_thread",
    "tasks_http_comments_list_missing_task",
    "tasks_http_comments_list_limit_501",
    "tasks_http_dependencies_list_both",
    "tasks_http_dependencies_list_truncated",
    "tasks_http_dependencies_list_missing",
    "tasks_http_dependencies_list_bad_direction",
];

/// Each owned GET answers its recording through Proxy, then through the native `tasks` route
/// without reaching Python; a recorded 422 answers natively with the same body and 400.
#[test]
fn tasks_native_replays_owned_gets() {
    let mut failures = Vec::new();
    for &case in OWNED_GETS {
        let run = seeded(&[case]);
        runtime().block_on(async {
            let harness = Harness::new(&run).await;
            let exchange = Exchange::recorded(case);
            harness.python.answer_exchange(&exchange);
            let operator = harness.operator();

            let proxy = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &proxy, &exchange, &operator).await;

            // A recorded 422 is answered natively with the same body and the `Validation`
            // class's 400 (docs/contracts/domain-errors.md:121-124), under the waivers in
            // crates/gtasks/tests/fixtures/tasks_validation_waivers.json.
            let mut native_exchange = exchange.clone();
            if native_exchange.status == 422 {
                native_exchange.status = 400;
            }
            let native = harness
                .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                .await;
            check(
                &mut failures,
                case,
                native_leg(&harness, &native, &native_exchange, &operator)
                    .await
                    .map(drop),
            );
        });
        run.teardown().expect("drop the run database");
    }
    report(
        &failures,
        "every owned task GET is served by the native tasks route as Python recorded it, \
         a refused query with the Validation class's 400",
    );
}

/// The GETs replayed under Compare.
const COMPARED_GETS: &[&str] = &[
    "tasks_http_list_default",
    "tasks_http_get_uuid",
    "tasks_http_comments_list_paged_thread",
    "tasks_http_dependencies_list_both",
];

/// Under Compare the caller receives Python's answer, Python is reached once, and the native
/// read leg runs and matches it, as one compare record of the `tasks` family.
///
/// The compare log matches bodies in order, and Python has no order of its own for a collection
/// the recording declares `unordered`. So the fake Python answers such a collection in the order
/// the seeded database gives the native read, once that read matched the recording.
#[test]
fn tasks_compare_serves_proxy_and_runs_read_legs() {
    let mut failures = Vec::new();
    for &case in COMPARED_GETS {
        let run = seeded(&[case]);
        runtime().block_on(async {
            let harness = Harness::new(&run).await;
            let mut exchange = Exchange::recorded(case);
            let operator = harness.operator();
            if !exchange.unordered.is_empty() {
                let native = harness
                    .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                    .await;
                match native_leg(&harness, &native, &exchange, &operator).await {
                    Ok(answer) => exchange.response_body = answer.json().expect("a JSON body"),
                    Err(error) => failures.push(format!("{case}: the native order: {error}")),
                }
            }
            harness.python.answer_exchange(&exchange);

            let compare = harness
                .door(Some(RouteBackend::Compare), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &compare, &exchange, &operator).await;

            let records: Vec<Record> = compare
                .records()
                .into_iter()
                .filter(|record| record.family == TASKS)
                .collect();
            let result = match records.as_slice() {
                [record]
                    if record.outcome == Outcome::Match
                        && record.method == "GET"
                        && record.native_status == Some(exchange.status)
                        && record.proxied_status == Some(exchange.status) =>
                {
                    Ok(())
                }
                [record] => Err(format!(
                    "the compare record is {:?} (native {:?}, proxied {:?}, detail {:?}), \
                     not a matching read leg",
                    record.outcome, record.native_status, record.proxied_status, record.detail
                )),
                [] => Err("no compare record of the tasks family: no native read leg ran".into()),
                many => Err(format!("{} compare records for one GET", many.len())),
            };
            check(&mut failures, case, result);
            if compare.native_reads() == 0 {
                failures.push(format!("{case}: the native read leg opened no connection"));
            }
        });
        run.teardown().expect("drop the run database");
    }
    report(
        &failures,
        "Compare serves Python's answer and runs a matching native read leg",
    );
}

fn http_observations(
    url: &str,
    case: &str,
    request_case: &Value,
    python_response: &Value,
) -> Value {
    let confined = request_case["credential"].as_str() == Some("browser:caller");
    let supplemental = request_case["waiver"].is_string();
    let mut exchange = Exchange::from_recording(case, request_case);
    exchange.status = python_response["status"]
        .as_u64()
        .and_then(|status| u16::try_from(status).ok())
        .expect("Python returned an HTTP status");
    exchange.response_headers = pairs(&python_response["headers"]);
    exchange.response_body = python_response["body"].clone();
    let mut observations = serde_json::Map::new();
    for (mode, backend) in [
        ("native", Some(RouteBackend::Native)),
        ("default", None),
        ("proxy", Some(RouteBackend::Proxy)),
        ("compare", Some(RouteBackend::Compare)),
    ] {
        let before = database_contents(url);
        let mut observation = runtime().block_on(async {
            let harness = Harness::with_database(url).await;
            let credential = if confined {
                let project = request_case["request"]["headers"]["X-Gobby-Project-Id"]
                    .as_str()
                    .expect("the confined recording names its project");
                harness.cookie(project)
            } else {
                harness.operator()
            };
            harness.python.answer_exchange(&exchange);
            let door = harness.door(backend, GatewayMount::Proxy).await;
            let home_before = file_contents(harness.home.path());
            let answer = door.exchange(&exchange, &credential).await;
            let raw_body = answer.json().expect("the task GET returned JSON");
            if mode == "native" && !exchange.unordered.is_empty() && !supplemental {
                // The Compare log compares wire order. These corpus collections explicitly
                // leave order unspecified, so align only their order after verifying parity.
                answers_exchange(&answer, &exchange).expect("the declared unordered body matches");
                exchange.response_body = raw_body.clone();
            }
            let body = exchange
                .normalized(&raw_body)
                .expect("normalize the read body");
            let headers: BTreeMap<_, _> = exchange
                .response_headers
                .iter()
                .filter_map(|(name, _)| answer.header(name).map(|value| (name, value)))
                .collect();
            let records = door.records();
            json!({
                "response": {"status": answer.status, "headers": headers, "body": body},
                "relays": harness.python.count(),
                "native_reads": door.native_reads(),
                "compare_matched": matches!(records.as_slice(), [record]
                    if record.family == TASKS && record.outcome == Outcome::Match),
                "compare_native_status": records.first().and_then(|record| record.native_status),
                "compare_diff": matches!(records.as_slice(), [record]
                    if record.family == TASKS && record.outcome == Outcome::Diff),
                "side_effects": changed_entries(&home_before, &file_contents(harness.home.path())),
            })
        });
        let changed = changed_entries(&before, &database_contents(url));
        assert!(
            changed.is_empty(),
            "{case} {mode} changed tables: {changed:?}"
        );
        observation["db_delta"] = json!(changed);
        observations.insert(mode.to_owned(), observation);
    }
    Value::Object(observations)
}

fn recorder_database(url: &str) -> &str {
    let base_url = database_url_for_tests().expect("the isolated test hub URL");
    check_test_hub(Some(&base_url), &|name| std::env::var(name).ok(), None)
        .expect("the configured hub is isolated");
    let base: postgres::Config = base_url.parse().expect("parse the isolated test hub URL");
    let run: postgres::Config = url.parse().expect("parse the recorder run database URL");
    assert_eq!(
        base.get_hosts(),
        run.get_hosts(),
        "recorder stays on the test hub"
    );
    assert_eq!(
        base.get_ports(),
        run.get_ports(),
        "recorder stays on the test hub"
    );
    assert_eq!(
        base.get_user(),
        run.get_user(),
        "recorder uses the test hub role"
    );
    assert!(
        run.get_dbname()
            .is_some_and(|name| name.starts_with("gobby_harness_")),
        "the replay requires a recorder-owned database",
    );
    url
}

fn replay_json(body: &Value) -> Canned {
    Canned {
        status: 200,
        headers: vec![header("content-type", "application/json")],
        body: Bytes::from(body.to_string()),
    }
}

fn take_tool_aggregate(
    database: &mut BTreeMap<String, Value>,
    project: &str,
    server: &str,
    tool: &str,
) -> Value {
    let rows = database
        .get_mut("tool_metrics")
        .and_then(Value::as_array_mut)
        .expect("census has tool metrics");
    let index = rows
        .iter()
        .position(|row| {
            row["project_id"] == project && row["server_name"] == server && row["tool_name"] == tool
        })
        .expect("the tool has a project metrics aggregate");
    rows.remove(index)
}

fn assert_native_tool_metrics(
    before: &mut BTreeMap<String, Value>,
    after: &mut BTreeMap<String, Value>,
    project: &str,
    session: &str,
    server: &str,
    tool: &str,
) {
    // Python ran once on this seed before the Native request.
    let old = take_tool_aggregate(before, project, server, tool);
    let new = take_tool_aggregate(after, project, server, tool);
    assert_eq!(old["id"], new["id"]);
    assert_eq!(old["created_at"], new["created_at"]);
    for (field, starting, ending) in [
        ("call_count", 1, 2),
        ("success_count", 1, 2),
        ("failure_count", 0, 0),
    ] {
        assert_eq!(old[field], starting, "Python {server}:{tool} {field}");
        assert_eq!(new[field], ending, "Native {server}:{tool} {field}");
    }

    let old_events = before["metrics_events"]
        .as_array()
        .expect("census has metrics events");
    let new_events = after
        .get_mut("metrics_events")
        .and_then(Value::as_array_mut)
        .expect("census has metrics events");
    let same_call = |event: &Value| {
        event["event_type"] == "tool_call"
            && event["project_id"] == project
            && event["session_id"] == session
            && event["server_name"] == server
            && event["name"] == tool
            && event["success"] == true
            && event["result"].is_null()
            && event["metadata_json"].is_null()
    };
    assert_eq!(
        old_events.iter().filter(|event| same_call(event)).count(),
        1,
        "Python {server}:{tool} event"
    );
    let index = new_events
        .iter()
        .position(|event| same_call(event) && !old_events.contains(event))
        .expect("Native recorded another event for the same tool and session");
    let event = new_events.remove(index);
    // PostgreSQL emits the shortest JSON decimal for each stored real. Decode as
    // real before comparing the independently rounded event and aggregates.
    let real = |value: &Value| f64::from(value.as_f64().expect("stored latency") as f32);
    let total = real(&old["total_latency_ms"]) + real(&event["latency_ms"]);
    for (field, expected) in [("total_latency_ms", total), ("avg_latency_ms", total / 2.0)] {
        let observed = real(&new[field]);
        let roundoff = expected.abs() * f64::from(f32::EPSILON);
        assert!(
            (observed - expected).abs() <= roundoff,
            "{server}:{tool} {field}: {observed} differs from {expected} beyond real precision"
        );
    }
}

#[cfg(unix)]
fn mcp_observations(url: &str, case: &str, python_response: &Value) -> Value {
    let record = recording(case);
    let invocation = &record["invocation"];
    let server = invocation["server"].as_str().expect("the recorded server");
    let tool = invocation["tool"].as_str().expect("the recorded tool");
    let arguments = &invocation["arguments"];
    let role = record["credential"]
        .as_str()
        .and_then(|credential| credential.strip_prefix("session:"))
        .expect("an isolated recorder session");
    let row = connect_readwrite_without_grant(url)
        .expect("connect the recorder run database")
        .query_one(
            "SELECT id::text, project_id::text FROM sessions WHERE external_id = $1",
            &[&format!("{case}/{role}")],
        )
        .expect("the Python replay seeded the calling session");
    let session: String = row.get(0);
    let project: String = row.get(1);
    let machine = gobby_core::machine::read_local_machine_id().expect("the recorder's machine ID");
    let context = json!({
        "compat": 1,
        "session_id": session,
        "project_id": project,
        "dispatch_project_id": project,
    });
    let python_call = json!({
        "compat": 1,
        "dispatched": true,
        "outcome_class": "executed",
        "server_name": server,
        "tool_name": tool,
        "arguments": arguments,
        "effective_session_id": session,
        "project_id": project,
        "result_type": "dict",
        "result": python_response["result"],
    });
    let request = json!({"server_name": server, "tool_name": tool, "arguments": arguments});
    let mut observations = serde_json::Map::new();
    for (mode, backend) in [
        ("default", None),
        ("proxy", Some(Backend::Proxy)),
        ("compare", Some(Backend::Compare)),
        ("native", Some(Backend::Native)),
    ] {
        let mut before = database_contents(url);
        let mut observation = runtime().block_on(async {
            let harness = Harness::with_database(url).await;
            let agent = harness.agent_for(&session, &project, &machine);
            harness.python.answer(&Method::POST, CALL_PATH, replay_json(python_response));
            harness.python.answer(&Method::POST, COMPAT_CALL_PATH, replay_json(&python_call));
            harness.python.answer(
                &Method::POST,
                "/api/internal/mcp-compat/tools/context",
                replay_json(&context),
            );
            let door = match backend {
                Some(backend) => harness.build(
                    None,
                    GatewayMount::Native,
                    None,
                    Some((ToolKey::new(server, tool), backend)),
                ).await,
                None => harness.door(None, GatewayMount::Proxy).await,
            };
            let home_before = file_contents(harness.home.path());
            let answer = door.send(&Method::POST, CALL_PATH, &agent, Some(&request)).await;
            assert_eq!(answer.status, 200, "{case} {mode}: {}", answer.describe());
            let compare_matched = if mode == "compare" {
                let records = tokio::time::timeout(Duration::from_secs(5), async {
                    let mut interval = tokio::time::interval(Duration::from_millis(10));
                    loop {
                        interval.tick().await;
                        let records = door.records();
                        if !records.is_empty() {
                            break records;
                        }
                    }
                }).await.expect("the MCP Compare shadow wrote a record");
                assert_eq!(records.len(), 1, "one Compare record for {case}");
                let observed = &records[0];
                assert_eq!(observed.family, "mcp");
                assert_eq!(observed.method, "POST");
                assert_eq!(observed.path, CALL_PATH);
                // Compare labels the REST transport. The single selected tool ties this
                // request to the tool's corpus key.
                assert_eq!(
                    observed.ledger_key.as_deref(),
                    Some("HTTP POST /api/mcp/tools/call")
                );
                assert_eq!(observed.outcome, Outcome::Match, "{case}: {observed:?}");
                true
            } else {
                assert!(door.records().is_empty(), "only Compare writes a compare record");
                false
            };
            json!({
                "response": answer.json().expect("the REST tool call returned JSON"),
                "relays": harness.python.calls_to(CALL_PATH) + harness.python.calls_to(COMPAT_CALL_PATH),
                "native_reads": door.native_reads(),
                "compare_matched": compare_matched,
                "side_effects": changed_entries(&home_before, &file_contents(harness.home.path())),
            })
        });
        let mut after = database_contents(url);
        if mode == "native" {
            assert_native_tool_metrics(&mut before, &mut after, &project, &session, server, tool);
        }
        let changed = changed_entries(&before, &after);
        assert!(
            changed.is_empty(),
            "{case} {mode} changed tables: {changed:?}"
        );
        observation["db_delta"] = json!(changed);
        observations.insert(mode.to_owned(), observation);
    }
    Value::Object(observations)
}

#[test]
#[ignore = "invoked by the Python contract test with an isolated recorder run on stdin"]
fn tasks_differential_observations() {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .expect("read recorder replay input");
    let input: Value = serde_json::from_str(&input).expect("decode recorder replay input");
    let case = input["case"].as_str().expect("the recorded case name");
    let url = recorder_database(
        input["database_url"]
            .as_str()
            .expect("the recorder database URL"),
    );
    let output = if case.starts_with("tasks_http_") {
        http_observations(url, case, &input["http_case"], &input["response"])
    } else {
        #[cfg(unix)]
        {
            mcp_observations(url, case, &input["response"])
        }
        #[cfg(not(unix))]
        {
            panic!("the recorded MCP session fixture requires Unix credential files");
        }
    };
    println!("B0-READ observations {output}");
}

/// The synthetic peer project holding a foreign blocker of the local dependency root.
const FOREIGN_BRANCH_PROJECT: &str = "7e000000-0000-4000-8000-000000000003";
/// The foreign blocker, and the comment on the peer task of the cross-project case.
const FOREIGN_BLOCKER: &str = "7e000000-0000-4000-8000-0000000000f3";
const PEER_COMMENT: &str = "7e000000-0000-4000-8000-0000000000c1";
/// Seeded task ids of the recorded browser cases.
const LOCAL_ROOT: &str = "c0c0e512-4a1b-4c2d-8e3f-000000003501";
const LOCAL_BLOCKER: &str = "c0c0e512-4a1b-4c2d-8e3f-000000003502";
const PEER_TASK: &str = "c0c0e512-4a1b-4c2d-8e3f-000000003201";
const LOCAL_TASK: &str = "b0e1ab70-1d2e-4b6a-8c90-5e1f2a3b4e31";

/// The approved H1 answer to a confined caller addressing a foreign object.
fn not_found() -> Value {
    json!({"detail": "Not Found"})
}

/// The browser cases, plus a foreign blocker on the local dependency root and a comment on the
/// peer task.
fn browser_database() -> RunDatabase {
    let run = seeded(&[
        "tasks_http_list_browser_omitted_project",
        "tasks_http_get_browser_cross_project",
        "tasks_http_dependencies_list_browser",
    ]);
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    insert_project(
        &mut client,
        FOREIGN_BRANCH_PROJECT,
        "tasks-read-foreign-branch",
    );
    client
        .execute(
            "INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, \
             category, review_fail_count, seq_num, path_cache, created_at, updated_at) \
             VALUES ($1::text::uuid, $2::text::uuid, 'Synthetic foreign blocker', 2, 'task', \
             'pending', 'code', 0, 1, '1', '2026-01-05T00:00:00Z', '2026-01-05T00:00:00Z')",
            &[&FOREIGN_BLOCKER, &FOREIGN_BRANCH_PROJECT],
        )
        .expect("insert the foreign blocker");
    client
        .execute(
            "INSERT INTO task_dependencies (task_id, depends_on, dep_type, created_at) \
             VALUES ($1::text::uuid, $2::text::uuid, 'blocks', '2026-01-05T00:00:00Z')",
            &[&LOCAL_ROOT, &FOREIGN_BLOCKER],
        )
        .expect("block the local root on the foreign task");
    client
        .execute(
            "INSERT INTO task_comments (id, task_id, author, author_type, body, created_at, \
             updated_at) VALUES ($1::text::uuid, $2::text::uuid, 'synthetic-peer', 'session', \
             'Synthetic peer comment', '2026-01-06T00:00:00Z', '2026-01-06T00:00:00Z')",
            &[&PEER_COMMENT, &PEER_TASK],
        )
        .expect("comment on the peer task");
    run
}

/// A confined browser caller is scoped by the shared admission seam: an omitted project lists
/// the cookie's project only, a foreign selector is refused by the seam, a foreign object answers
/// the approved 404, and a local dependency tree omits its foreign branch. The operator keeps the
/// foreign root and blocker, a bad cookie stops before any handler, and a confined write is
/// refused by the existing front door.
#[test]
fn tasks_browser_uses_shared_admission() {
    let run = browser_database();
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let (omitted_project, omitted_peer) =
            case_projects("tasks_http_list_browser_omitted_project");
        let omitted_peer = omitted_peer.expect("the omitted-project case seeds a peer");
        let (cross_project, _) = case_projects("tasks_http_get_browser_cross_project");
        let (dependency_project, _) = case_projects("tasks_http_dependencies_list_browser");
        let mut failures = Vec::new();

        // list_omitted_project_is_confined: Python's cookie-scoped list, recorded as V3.
        let listed = Exchange::recorded("tasks_http_list_browser_omitted_project");
        harness.python.answer_exchange(&listed);
        let cookie = harness.cookie(omitted_project);
        let proxy = harness
            .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
            .await;
        proxy_leg(&harness, &proxy, &listed, &cookie).await;
        let native = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        let result = native_leg(&harness, &native, &listed, &cookie).await;
        check(
            &mut failures,
            "list_omitted_project_is_confined",
            result.and_then(|_| match native.native_reads() {
                0 => Err("the native list opened no connection".to_owned()),
                _ => Ok(()),
            }),
        );

        // list_foreign_selector_is_refused: the outer seam refuses the explicit foreign
        // selector, as Python's middleware does
        // (tasks_http_browser_confinement_project_mismatch).
        let mismatch = Exchange::recorded("tasks_http_browser_confinement_project_mismatch");
        let selector = Exchange {
            target: format!("{TASKS_PREFIX}?project_id={omitted_peer}"),
            headers: Vec::new(),
            ..mismatch
        };
        let native = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        check(
            &mut failures,
            "list_foreign_selector_is_refused",
            refused_leg(&harness, &native, &selector, &cookie).await,
        );

        // foreign_detail_404: Python answered the peer task (recorded); native answers the
        // approved H1 404 (plan H1 table, GET /api/tasks/{task_id}).
        let cross_cookie = harness.cookie(cross_project);
        let python_detail = Exchange::recorded("tasks_http_get_browser_cross_project");
        harness.python.answer_exchange(&python_detail);
        let proxy = harness
            .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
            .await;
        proxy_leg(&harness, &proxy, &python_detail, &cross_cookie).await;
        let native_detail = Exchange {
            status: 404,
            response_body: not_found(),
            ..python_detail.clone()
        };
        let native = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        check(
            &mut failures,
            "foreign_detail_404",
            native_leg(&harness, &native, &native_detail, &cross_cookie)
                .await
                .map(drop),
        );

        // foreign_comments_404 and foreign_dependency_root_404: no Python recording addresses a
        // foreign task's comments or dependency root through a confined cookie; the native
        // answer is the approved H1 404 (plan H1 table).
        for (name, suffix) in [
            ("foreign_comments_404", "comments"),
            ("foreign_dependency_root_404", "dependencies"),
        ] {
            let expected = Exchange {
                case: name.to_owned(),
                target: format!("{TASKS_PREFIX}/{PEER_TASK}/{suffix}"),
                status: 404,
                response_body: not_found(),
                ..python_detail.clone()
            };
            let proxy = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            let before = harness.python.count();
            proxy.exchange(&expected, &cross_cookie).await;
            assert_eq!(
                harness.python.count(),
                before + 1,
                "{name}: the Proxy leg relays the confined read to Python"
            );
            let native = harness
                .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                .await;
            check(
                &mut failures,
                name,
                native_leg(&harness, &native, &expected, &cross_cookie)
                    .await
                    .map(drop),
            );
        }

        // local_dependency_tree_omits_foreign_branch: the recorded local tree is the confined
        // answer once the foreign blocker's edge is filtered out before traversal.
        let local_tree = Exchange::recorded("tasks_http_dependencies_list_browser");
        let dependency_cookie = harness.cookie(dependency_project);
        harness.python.answer_exchange(&local_tree);
        let proxy = harness
            .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
            .await;
        proxy_leg(&harness, &proxy, &local_tree, &dependency_cookie).await;
        let native = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        check(
            &mut failures,
            "local_dependency_tree_omits_foreign_branch",
            native_leg(&harness, &native, &local_tree, &dependency_cookie)
                .await
                .map(drop),
        );

        // operator_keeps_foreign_root_and_blocker: the operator is not confined. Python leaves
        // the owning project of an addressed task unchecked, so the recorded cross-project detail
        // is the operator's answer, and the dependency tree of a root foreign to the request's
        // project keeps its foreign blocker.
        let operator = harness.operator();
        let native = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        check(
            &mut failures,
            "operator_keeps_foreign_root_and_blocker",
            native_leg(&harness, &native, &python_detail, &operator)
                .await
                .map(drop),
        );
        let before = harness.python.count();
        let tree = native
            .send(
                &Method::GET,
                &format!("{TASKS_PREFIX}/{LOCAL_ROOT}/dependencies"),
                &[
                    operator.clone(),
                    vec![header("X-Gobby-Project-Id", FOREIGN_BRANCH_PROJECT)],
                ]
                .concat(),
                None,
            )
            .await;
        let blockers: Vec<String> = tree
            .json()
            .and_then(|body| body["blockers"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|node| node["id"].as_str().map(str::to_owned))
            .collect();
        let tree_result = if harness.python.count() != before {
            Err("the operator's dependency read reached Python".to_owned())
        } else if tree.status != 200
            || tree.json().map(|body| body["id"].clone()) != Some(json!(LOCAL_ROOT))
            || !blockers.iter().any(|id| id == LOCAL_BLOCKER)
            || !blockers.iter().any(|id| id == FOREIGN_BLOCKER)
        {
            Err(format!(
                "the operator's tree keeps the root and both blockers: {}",
                tree.describe()
            ))
        } else {
            Ok(())
        };
        check(
            &mut failures,
            "operator_keeps_foreign_root_and_blocker",
            tree_result,
        );

        // malformed_revoked_or_expired_credential_stops_before_handler: Python's refusal of an
        // invalid session cookie on a task read (tasks_http_get_cookie_revoked).
        let refused = Exchange::recorded("tasks_http_get_cookie_revoked");
        let local_read = Exchange {
            target: format!("{TASKS_PREFIX}/{LOCAL_TASK}"),
            headers: Vec::new(),
            ..refused
        };
        let malformed = vec![
            header(
                "Cookie",
                &format!("gobby_session={BROWSER_COOKIE_PREFIX}malformed"),
            ),
            header("Origin", ORIGIN),
        ];
        let revoked = harness.cookie_for(omitted_project, REVOKED_SESSION);
        let expired = harness.expired_cookie(omitted_project);
        for (label, credential) in [
            ("malformed", malformed),
            ("revoked", revoked),
            ("expired", expired),
        ] {
            let native = harness
                .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                .await;
            check(
                &mut failures,
                &format!("malformed_revoked_or_expired_credential_stops_before_handler ({label})"),
                refused_leg(&harness, &native, &local_read, &credential).await,
            );
        }

        // confined_mutation_refused_by_existing_front_door: a confined write is refused before
        // any family (tasks_http_create_browser).
        let create = Exchange::recorded("tasks_http_create_browser");
        let local_create = Exchange {
            headers: Vec::new(),
            body: Some(json!({"title": "Synthetic browser task", "project_id": omitted_project})),
            ..create
        };
        let native = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        check(
            &mut failures,
            "confined_mutation_refused_by_existing_front_door",
            refused_leg(&harness, &native, &local_create, &cookie).await,
        );

        report(
            &failures,
            "a confined browser caller is scoped by the shared admission seam",
        );
    });
    run.teardown().expect("drop the run database");
}

/// Python refuses a valid agent token on `GET /api/tasks`: no row of its agent route table covers
/// the path (`servers/auth_service.py:112-163`), so the answer is the 401 recorded in
/// `gateway_mcp_agent_run_rejected`, and no native read runs. The operator's key, with which both
/// cross-project reads were recorded, keeps them: a task of another project by UUID and an
/// explicit foreign project selector. Python's credential refusal still stops a bad bearer before
/// any handler.
///
/// No all-project HTTP vector exists: Python's list resolves an omitted selector to one project,
/// the request's project context or the daemon checkout's (tasks.py:127-132,
/// http.py:648-678), never all projects. The Hub read is MCP-only, and its recordings use the
/// REST transport (`/api/mcp/{server}/tools/{tool}`), a path no native route owns.
#[cfg(unix)]
#[test]
fn agent_token_cross_project_reads_match_python() {
    let run = seeded(&[
        "tasks_http_authority_foreign_project_get",
        "tasks_http_list_default",
    ]);
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let (agent_project, _) = case_projects("tasks_http_authority_foreign_project_get");
        let agent = harness.agent(agent_project);
        let operator = harness.operator();
        let mut failures = Vec::new();

        // The agent token on the list route, in its own project.
        let refusal = recording("gateway_mcp_agent_run_rejected")["response"].clone();
        let refused = Exchange::cited(
            "agent_token_list_refused",
            Method::GET,
            TASKS_PREFIX,
            u16::try_from(refusal["status"].as_u64().expect("a recorded status"))
                .expect("a status code"),
            refusal["body"].clone(),
        );
        let native = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        check(
            &mut failures,
            &refused.case,
            refused_leg(&harness, &native, &refused, &agent).await,
        );

        // A task of the peer project, addressed by UUID.
        let foreign_get =
            Exchange::recorded("tasks_http_authority_foreign_project_get").with_headers(Vec::new());
        // Another project's list, selected explicitly.
        let foreign_list = Exchange::recorded("tasks_http_list_default").with_headers(Vec::new());
        for exchange in [&foreign_get, &foreign_list] {
            harness.python.answer_exchange(exchange);
            let proxy = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &proxy, exchange, &operator).await;
            let native = harness
                .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                .await;
            check(
                &mut failures,
                &exchange.case,
                native_leg(&harness, &native, exchange, &operator)
                    .await
                    .map(drop),
            );
        }

        // Python's refusal of a garbage bearer on a task read.
        let garbage = Exchange::recorded("tasks_http_get_invalid_bearer_garbage");
        let bad_bearer = vec![header("Authorization", "Bearer tasks-read-garbage")];
        harness.python.answer_exchange(&garbage);
        let proxy = harness
            .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
            .await;
        proxy_leg(&harness, &proxy, &garbage, &bad_bearer).await;
        let native = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        check(
            &mut failures,
            "tasks_http_get_invalid_bearer_garbage",
            refused_leg(&harness, &native, &garbage, &bad_bearer).await,
        );

        report(
            &failures,
            "an agent token is refused and the operator reads across projects, as in Python",
        );
    });
    run.teardown().expect("drop the run database");
}

/// A task id no seed holds, used where only the route's method handling is exercised.
const ABSENT_TASK: &str = "d5f2a6c8-3b1e-4c7d-8e90-2b4c6d8eff23";

/// Python's 405 for a method a task route does not serve: Starlette answers the first route
/// whose path matches (`starlette/routing.py`, `Router.app` partial match) with
/// `HTTPException(405, headers={"Allow": ...})`, rendered by FastAPI as
/// `{"detail":"Method Not Allowed"}`. The GET route is the first registered on each path
/// (tasks.py:227, :334, tasks_comment_routes.py:41, tasks_dependency_routes.py:138), and FastAPI
/// adds no HEAD to it, so `Allow` is `GET`.
fn method_not_allowed() -> Value {
    json!({"detail": "Method Not Allowed"})
}

/// Numbers in another script's digits name the task Python's `int()` reads them as. A digit
/// `str.isdigit` takes and `int()` refuses answers `int()`'s own `ValueError` when bare
/// (`routes/tasks.py:134-145`, `storage/tasks/_id.py:61-67`).
#[test]
fn tasks_http_unicode_digit_refs_match_python() {
    let run = seeded(&["tasks_http_get_numeric"]);
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let operator = harness.operator();
        let mut failures = Vec::new();

        let numeric = Exchange::recorded("tasks_http_get_numeric");
        let named = |case: &str, reference: &str| {
            let mut exchange = numeric.clone();
            exchange.case = case.to_owned();
            exchange.target = format!("{TASKS_PREFIX}/{reference}");
            exchange
        };
        let refused = |case: &str, reference: &str, status: u16, detail: &str| {
            let target = format!("{TASKS_PREFIX}/{reference}");
            Exchange::cited(
                case,
                Method::GET,
                &target,
                status,
                json!({"detail": detail}),
            )
            .with_headers(numeric.headers.clone())
        };
        let literal = "invalid literal for int() with base 10: '\u{b2}'";
        let references = [
            named("bare_arabic_two", "%D9%A2"),
            named("hash_arabic_two", "%23%D9%A2"),
            refused("bare_superscript_two", "%C2%B2", 404, literal),
            refused(
                "hash_superscript_two",
                "%23%C2%B2",
                404,
                "Invalid seq_num format: #\u{b2}",
            ),
            refused("comments_superscript_two", "%C2%B2/comments", 400, literal),
        ];
        for exchange in &references {
            harness.python.answer_exchange(exchange);
            let proxy = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &proxy, exchange, &operator).await;
            let native = harness
                .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                .await;
            check(
                &mut failures,
                &exchange.case,
                native_leg(&harness, &native, exchange, &operator)
                    .await
                    .map(drop),
            );
        }
        report(
            &failures,
            "task references in any script's digits answer as Python does",
        );
    });
    run.teardown().expect("drop the run database");
}

/// Dotted and absent-UUID references answer each object path's Python error; HEAD and plain
/// OPTIONS answer 405 with `Allow: GET` and an actual preflight is answered by the shared CORS
/// layer, each on every one of the four paths, with no handler and no Python.
#[test]
fn tasks_http_refs_and_methods_match_python() {
    let run = seeded(&[
        "tasks_http_get_dotted",
        "tasks_http_get_missing_uuid",
        "tasks_http_comments_list_missing_task",
        "tasks_http_dependencies_list_missing",
    ]);
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let operator = harness.operator();
        let mut failures = Vec::new();

        // Reference vectors, per object path.
        let dotted = Exchange::recorded("tasks_http_get_dotted");
        let dotted_headers = dotted.headers.clone();
        let not_found_dotted = json!({"detail": "Task 1.2 not found"});
        let references = [
            dotted,
            Exchange::recorded("tasks_http_get_missing_uuid"),
            // The comments route renders the resolver's ValueError as 400
            // (tasks_comment_routes.py:48-72; plan H1 table).
            Exchange::cited(
                "comments_dotted",
                Method::GET,
                &format!("{TASKS_PREFIX}/1.2/comments"),
                400,
                not_found_dotted.clone(),
            )
            .with_headers(dotted_headers.clone()),
            Exchange::recorded("tasks_http_comments_list_missing_task"),
            // The dependencies route renders ValueError and TaskNotFoundError as 404
            // (tasks_dependency_routes.py:147-157; plan H1 table).
            Exchange::cited(
                "dependencies_dotted",
                Method::GET,
                &format!("{TASKS_PREFIX}/1.2/dependencies"),
                404,
                not_found_dotted,
            )
            .with_headers(dotted_headers),
            Exchange::recorded("tasks_http_dependencies_list_missing"),
        ];
        for exchange in &references {
            harness.python.answer_exchange(exchange);
            let proxy = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &proxy, exchange, &operator).await;
            let native = harness
                .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                .await;
            check(
                &mut failures,
                &exchange.case,
                native_leg(&harness, &native, exchange, &operator)
                    .await
                    .map(drop),
            );
        }

        // Method vectors, per path.
        let paths = [
            TASKS_PREFIX.to_owned(),
            format!("{TASKS_PREFIX}/{ABSENT_TASK}"),
            format!("{TASKS_PREFIX}/{ABSENT_TASK}/comments"),
            format!("{TASKS_PREFIX}/{ABSENT_TASK}/dependencies"),
        ];
        for path in &paths {
            for method in [Method::HEAD, Method::OPTIONS] {
                let body = if method == Method::HEAD {
                    Value::String(String::new())
                } else {
                    method_not_allowed()
                };
                let mut expected =
                    Exchange::cited(&format!("{method} {path}"), method.clone(), path, 405, body);
                // A HEAD answer carries no body, so only its `Allow` field is compared.
                if method == Method::HEAD {
                    expected.response_headers.clear();
                }
                expected.response_headers.push(header("allow", "GET"));
                harness.python.answer_exchange(&expected);
                let proxy = harness
                    .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                    .await;
                proxy_leg(&harness, &proxy, &expected, &operator).await;
                let native = harness
                    .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                    .await;
                check(
                    &mut failures,
                    &expected.case,
                    refused_leg(&harness, &native, &expected, &operator).await,
                );
            }
        }

        // Actual preflights: the shared CORS layer answers, as Python's outermost CORS layer
        // did (recorded per path, and the disallowed origin on the list path).
        for case in [
            "tasks_http_list_preflight",
            "tasks_http_get_preflight",
            "tasks_http_comments_list_preflight",
            "tasks_http_dependencies_list_preflight",
            "tasks_http_preflight_disallowed_origin",
        ] {
            let exchange = Exchange::recorded(case);
            harness.python.answer_exchange(&exchange);
            let proxy = harness
                .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
                .await;
            proxy_leg(&harness, &proxy, &exchange, &[]).await;
            let native = harness
                .door(Some(RouteBackend::Native), GatewayMount::Proxy)
                .await;
            check(
                &mut failures,
                case,
                refused_leg(&harness, &native, &exchange, &[]).await,
            );
        }

        report(
            &failures,
            "task references and methods answer as Python does, with no handler for 405s",
        );
    });
    run.teardown().expect("drop the run database");
}

#[test]
fn tasks_http_close_preflight_replays_without_a_database_delta() {
    let case = "tasks_http_close_preflight";
    let run = seeded(&[case]);
    let before = database_contents(run.url());
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let exchange = Exchange::recorded(case);
        harness.python.answer_exchange(&exchange);
        let proxy = harness
            .door(Some(RouteBackend::Proxy), GatewayMount::Proxy)
            .await;
        proxy_leg(&harness, &proxy, &exchange, &[]).await;
        let door = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        refused_leg(&harness, &door, &exchange, &[])
            .await
            .unwrap_or_else(|error| panic!("{case}: {error}"));
    });
    let changed = changed_entries(&before, &database_contents(run.url()));
    assert!(changed.is_empty(), "{case} changed tables: {changed:?}");
    run.teardown().expect("drop the run database");
}

#[test]
fn tasks_http_owned_write_preflights_match_python() {
    let run = run_database();
    let before = database_contents(run.url());
    let tasks: &dyn RouteFamily<FrontDoorState> = &gobby_tasks::family::TASKS;
    let mut cases = Vec::new();
    let mut methods = BTreeSet::new();
    for file in std::fs::read_dir(v3_dir()).expect("read the HTTP corpus") {
        let name = file.expect("corpus entry").file_name();
        let name = name.to_str().expect("UTF-8 corpus name");
        let Some(case) = name.strip_suffix(".json") else {
            continue;
        };
        if !case.starts_with("tasks_http_") || !case.ends_with("_preflight") {
            continue;
        }
        let recorded = recording(case);
        let request = &recorded["request"];
        let method = request["headers"]["Access-Control-Request-Method"]
            .as_str()
            .expect("recorded requested method");
        let parts = Request::builder()
            .method(method)
            .uri(request["path"].as_str().expect("recorded path"))
            .body(())
            .expect("recorded request")
            .into_parts()
            .0;
        if !matches!(parts.method, Method::GET | Method::HEAD) && tasks.claims(&parts) {
            methods.insert(method.to_owned());
            cases.push(Exchange::from_recording(case, &recorded));
        }
    }
    assert_eq!(
        methods,
        BTreeSet::from(["DELETE", "PATCH", "POST"].map(str::to_owned))
    );
    cases.sort_by(|left, right| left.case.cmp(&right.case));

    // The recorded forbidden-origin response applies before route dispatch.
    let denied_case = "tasks_http_preflight_disallowed_origin";
    let denied_origin = recording(denied_case)["request"]["headers"]["Origin"]
        .as_str()
        .expect("recorded disallowed origin")
        .to_owned();
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let native = harness
            .door(Some(RouteBackend::Native), GatewayMount::Proxy)
            .await;
        let mut failures = Vec::new();
        for allowed in &cases {
            check(
                &mut failures,
                &allowed.case,
                refused_leg(&harness, &native, allowed, &[]).await,
            );
            let mut denied = Exchange::recorded(denied_case);
            denied.case = format!("{} with disallowed origin", allowed.case);
            denied.target.clone_from(&allowed.target);
            denied.headers.clone_from(&allowed.headers);
            let (_, origin) = denied
                .headers
                .iter_mut()
                .find(|(name, _)| name.eq_ignore_ascii_case("origin"))
                .expect("recorded Origin header");
            origin.clone_from(&denied_origin);
            check(
                &mut failures,
                &denied.case,
                refused_leg(&harness, &native, &denied, &[]).await,
            );
        }
        report(&failures, "owned write preflights match the Python corpus");
    });
    let changed = changed_entries(&before, &database_contents(run.url()));
    assert!(
        changed.is_empty(),
        "write preflights changed tables: {changed:?}"
    );
    run.teardown().expect("drop the run database");
}

/// Regression invariant: a verified browser-testing cookie on a `POST /mcp` tool call is refused
/// on the native mount, with native task routing configured, exactly as on the compiled mount:
/// the same status, content type and body, no request to Python, no native read and no native
/// tool dispatch. Python refuses it the same way, since `browser_route_allowed` admits only GET,
/// HEAD and OPTIONS (browser_sessions.py:81-87, middleware/auth.py:197-208); its recorded answer
/// on the same middleware path is `callers_browser_tools_call`.
#[test]
fn tasks_mcp_browser_confined_post_refused_like_proxy() {
    let run = seeded(&["tasks_http_list_browser_omitted_project"]);
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let (project, _) = case_projects("tasks_http_list_browser_omitted_project");
        let refusal = recording("callers_browser_tools_call")["response"].clone();
        let headers = [
            harness.cookie(project),
            vec![header("accept", "application/json, text/event-stream")],
        ]
        .concat();
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "call_tool",
                "arguments": {
                    "server_name": TASK_SERVERS[0],
                    "tool_name": "list_tasks",
                    "arguments": {},
                },
            },
        });

        let mut answers = Vec::new();
        for (mount, tasks) in [
            (GatewayMount::Proxy, None),
            (GatewayMount::Native, Some(RouteBackend::Native)),
        ] {
            let door = harness.door(tasks, mount).await;
            let before = harness.python.count();
            let answer = door
                .send(&Method::POST, "/mcp", &headers, Some(&call))
                .await;
            assert_eq!(
                harness.python.count(),
                before,
                "{mount:?}: the confined tool call never reaches Python; answered {}",
                answer.describe()
            );
            assert_eq!(
                door.native_reads(),
                0,
                "{mount:?}: no native read runs for a confined tool call"
            );
            assert_eq!(
                door.dispatches(),
                0,
                "{mount:?}: no native tool dispatch runs for a confined tool call"
            );
            answers.push((answer.status, answer.header("content-type"), answer.json()));
        }
        assert_eq!(
            answers[0], answers[1],
            "the native mount refuses the confined tool call as the compiled mount does"
        );
        assert_eq!(
            (
                u64::from(answers[1].0),
                answers[1].1.as_deref(),
                answers[1].2.as_ref()
            ),
            (
                refusal["status"].as_u64().expect("a recorded status"),
                refusal["headers"]["content-type"].as_str(),
                Some(&refusal["body"]),
            ),
            "the refusal is Python's"
        );
    });
    run.teardown().expect("drop the run database");
}

/// The recorded suggestion read the admitted-caller MCP vectors replay.
const SUGGEST_CASE: &str = "tasks_mcp_suggest_next_task_ok";

/// The fake Python's answer to a relayed `/mcp` tool call: one SSE event no native answer
/// could produce.
fn relayed_mcp_answer() -> Canned {
    let reply = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {"content": [{"type": "text", "text": "answered by Python"}], "isError": false},
    });
    Canned {
        status: 200,
        headers: vec![header("content-type", "text/event-stream")],
        body: Bytes::from(format!("event: message\r\ndata: {reply}\r\n\r\n")),
    }
}

/// A `/mcp` `call_tool` of `suggest_next_task` with `arguments`, as [`AGENT_SESSION`].
fn suggest_call(arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "call_tool",
            "arguments": {
                "server_name": TASK_SERVERS[0],
                "tool_name": "suggest_next_task",
                "arguments": arguments,
                "session_id": AGENT_SESSION,
            },
        },
    })
}

/// `credential` with the headers the SDK sends on every request in [`MCP_SESSION`].
fn in_mcp_session(credential: &[(String, String)]) -> Vec<(String, String)> {
    [
        credential.to_vec(),
        vec![
            header("Origin", ORIGIN),
            header("accept", "application/json, text/event-stream"),
            header("mcp-session-id", MCP_SESSION),
            header("mcp-protocol-version", MCP_PROTOCOL),
        ],
    ]
    .concat()
}

/// The tool result a native `call_tool` answer carries: its one SSE event's text content,
/// read as JSON.
fn native_tool_result(answer: &Answer) -> Result<Value, String> {
    let body = String::from_utf8_lossy(&answer.body);
    let event: Value = body
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .and_then(|data| serde_json::from_str(data).ok())
        .ok_or_else(|| format!("no SSE event in {}", answer.describe()))?;
    let result = &event["result"];
    if result["isError"] != json!(false) {
        return Err(format!("an error result: {result}"));
    }
    result["content"][0]["text"]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .ok_or_else(|| format!("no JSON text content in {result}"))
}

/// Sends `call` in [`MCP_SESSION`] with `credential` and requires that it relays: Python
/// receives it once, as sent, and its answer is Python's, with no native read and no native
/// dispatch.
async fn relays_whole(
    harness: &Harness,
    door: &TaskDoor,
    credential: &[(String, String)],
    call: &Value,
) -> Result<(), String> {
    let before = harness.python.count();
    let answer = door
        .send(
            &Method::POST,
            "/mcp",
            &in_mcp_session(credential),
            Some(call),
        )
        .await;
    let relayed = harness.python.count() - before;
    let python = relayed_mcp_answer();
    if relayed != 1 || answer.status != python.status || answer.body != python.body {
        return Err(format!(
            "{relayed} relays and answer {} where the call relays once and Python answers",
            answer.describe()
        ));
    }
    // Python receives the call as sent, nested `arguments.session_id` included, so the
    // selection record it writes names the caller's session.
    let received: Option<Value> = harness
        .python
        .last_body()
        .and_then(|body| serde_json::from_slice(&body).ok());
    if received.as_ref() != Some(call) {
        return Err(format!(
            "Python received {received:?} where the call relays as sent: {call}"
        ));
    }
    match (door.native_reads(), door.dispatches()) {
        (0, 0) => Ok(()),
        (reads, dispatches) => Err(format!(
            "{reads} native reads and {dispatches} native dispatches for a relayed call"
        )),
    }
}

#[test]
fn tasks_owned_reads_have_backend_selection() {
    let run = seeded(&[SUGGEST_CASE]);
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let (project, _) = case_projects(SUGGEST_CASE);
        let operator = harness.operator();
        harness
            .python
            .answer(&Method::POST, "/mcp", relayed_mcp_answer());
        let selected = suggest_call(json!({}));
        let mut neighbor = selected.clone();
        neighbor["params"]["arguments"]["tool_name"] = json!("list_tasks");

        let door = harness
            .mcp_door_for(project, "suggest_next_task", Backend::Native)
            .await;
        let mut failures = Vec::new();
        check(
            &mut failures,
            "unselected_list_tasks",
            relays_whole(&harness, &door, &operator, &neighbor).await,
        );

        let relays_before = harness.python.count();
        let dispatches_before = door.dispatches();
        let answer = door
            .send(
                &Method::POST,
                "/mcp",
                &in_mcp_session(&operator),
                Some(&selected),
            )
            .await;
        assert_eq!(harness.python.count(), relays_before);
        assert_eq!(door.dispatches(), dispatches_before + 1);
        assert_eq!(
            native_tool_result(&answer).expect("selected tool returns a native result"),
            recording(SUGGEST_CASE)["response"]["result"],
        );
        report(
            &failures,
            "selecting one owned read leaves its neighbor on Proxy",
        );
    });
    run.teardown().expect("drop the run database");
}

/// Admitted callers on `/mcp`, with native task routing selected on the native mount
/// (plan option B, chunk rulings section 5):
/// - the operator's API key in a gateway session it owns is served natively, and the
///   suggestion it reads is the one Python recorded for the same seed. The compiled mount
///   relays the same request whole;
/// - a `suggest_next_task` that carries `session_id` relays whole to Python, which writes the
///   selection record, with no native read and no native dispatch;
/// - a valid agent token's tool call relays whole on the compiled mount, and the native mount
///   gives Python's own refusal (`gateway_mcp_agent_run_rejected`), since `/mcp` is outside
///   agent capability.
///
/// At plan commit 5 the production registry composes no task tool (`registry_hook.rs:21-23`),
/// so every task tool is a Proxy entry and the API key's call relays: that vector is red until
/// commit 6 registers the tools. The session-bearing relay holds already and stays pinned once
/// the tool is native.
#[test]
fn tasks_mcp_admitted_callers_and_session_suggestions() {
    let run = seeded(&[SUGGEST_CASE]);
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let (project, _) = case_projects(SUGGEST_CASE);
        let recorded = recording(SUGGEST_CASE)["response"]["result"].clone();
        harness
            .python
            .answer(&Method::POST, "/mcp", relayed_mcp_answer());
        let operator = harness.operator();
        #[cfg(unix)]
        let agent = harness.agent(project);
        let unscoped = suggest_call(json!({}));
        let scoped = suggest_call(json!({"session_id": AGENT_SESSION}));
        let mut failures = Vec::new();

        // The compiled mount relays every admitted caller's tool call whole.
        for (name, credential) in [
            ("API key", &operator),
            #[cfg(unix)]
            ("agent token", &agent),
        ] {
            let compiled = harness.door(None, GatewayMount::Proxy).await;
            if let Err(difference) = relays_whole(&harness, &compiled, credential, &unscoped).await
            {
                panic!("{name}: the compiled mount relays the tool call: {difference}");
            }
        }

        // The API key's session-less suggestion is served natively, as Python recorded it.
        let native = harness.mcp_door(project).await;
        let before = harness.python.count();
        let answer = native
            .send(
                &Method::POST,
                "/mcp",
                &in_mcp_session(&operator),
                Some(&unscoped),
            )
            .await;
        let served = if harness.python.count() != before || native.dispatches() != 1 {
            Err(format!(
                "{} relays and {} native dispatches where the call is served natively once: {}",
                harness.python.count() - before,
                native.dispatches(),
                answer.describe()
            ))
        } else {
            native_tool_result(&answer).and_then(|result| {
                (result == recorded)
                    .then_some(())
                    .ok_or_else(|| format!("result {result} where Python answered {recorded}"))
            })
        };
        check(&mut failures, "api_key_suggestion_served_natively", served);

        // The same caller's suggestion carrying `session_id` relays, on a fresh door.
        let native = harness.mcp_door(project).await;
        check(
            &mut failures,
            "session_suggestion_relays_to_python",
            relays_whole(&harness, &native, &operator, &scoped).await,
        );

        // An agent token's tool call is refused on the native mount as Python refuses it:
        // `/mcp` is outside agent capability (matrix.rs, Python's route table), recorded as
        // `gateway_mcp_agent_run_rejected`. Nothing reaches Python and nothing dispatches.
        #[cfg(unix)]
        {
            let refusal = recording("gateway_mcp_agent_run_rejected")["response"].clone();
            let native = harness.mcp_door(project).await;
            let before = harness.python.count();
            let answer = native
                .send(
                    &Method::POST,
                    "/mcp",
                    &in_mcp_session(&agent),
                    Some(&unscoped),
                )
                .await;
            let refused = (
                harness.python.count() - before,
                native.dispatches(),
                u64::from(answer.status),
                answer.json(),
            ) == (
                0,
                0,
                refusal["status"].as_u64().expect("a recorded status"),
                Some(refusal["body"].clone()),
            );
            check(
                &mut failures,
                "agent_token_call_refused_as_python",
                refused.then_some(()).ok_or_else(|| {
                    format!(
                        "answer {} where Python refuses with {refusal}",
                        answer.describe()
                    )
                }),
            );
        }
        report(
            &failures,
            "admitted MCP callers are served or relayed as Python routes them",
        );
    });
    run.teardown().expect("drop the run database");
}

/// Regression invariant: with no `tasks` route, and with `tasks` explicitly Proxy, a task read
/// reaches Python and runs no native read; every compiled family under the Tasks prefix defaults
/// to Proxy, and the production registry compiles every tool of the task servers to Proxy.
#[test]
fn tasks_default_routing_stays_proxy() {
    let run = seeded(&["tasks_http_get_uuid"]);
    runtime().block_on(async {
        let harness = Harness::new(&run).await;
        let exchange = Exchange::recorded("tasks_http_get_uuid");
        harness.python.answer_exchange(&exchange);
        let operator = harness.operator();
        for tasks in [None, Some(RouteBackend::Proxy)] {
            let door = harness.door(tasks, GatewayMount::Proxy).await;
            proxy_leg(&harness, &door, &exchange, &operator).await;
            assert_eq!(
                door.native_reads(),
                0,
                "{tasks:?}: a proxied task read runs no native read"
            );
            assert!(
                door.records().is_empty(),
                "{tasks:?}: a proxied task read writes no compare record"
            );
        }

        for family in task_families() {
            if family
                .prefixes()
                .iter()
                .any(|prefix| prefix.starts_with(TASKS_PREFIX))
            {
                assert_eq!(
                    family.default_backend(),
                    RouteBackend::Proxy,
                    "the {} family under {TASKS_PREFIX} defaults to Proxy",
                    family.name()
                );
            }
        }

        let door = harness.door(None, GatewayMount::Proxy).await;
        let mut services = ContextExtensions::new();
        let registry = production_registry(&mut ServeDeps {
            composer_release: None,
            pool: Arc::clone(&door.pool),
            services: &mut services,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
        })
        .expect("the production registry composes");
        let compiled = BackendTable::compiled_default(&registry);
        for (key, backend) in compiled.entries() {
            assert_eq!(
                backend,
                Backend::Proxy,
                "{key:?} compiles to Proxy by default"
            );
        }
        for server in TASK_SERVERS {
            for tool in registry.tools(server) {
                assert_eq!(
                    compiled.backend(server, tool.name()),
                    Backend::Proxy,
                    "{server}:{} compiles to Proxy by default",
                    tool.name()
                );
            }
        }
    });
    run.teardown().expect("drop the run database");
}

#[path = "tasks_read_activation.rs"]
mod activation;

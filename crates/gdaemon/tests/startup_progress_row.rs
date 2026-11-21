//! The native startup-progress row through an in-process front door whose route table lists the
//! row's family explicitly, routed native, over the process's one startup-progress state. Each
//! test reads and writes that shared state and relies on nextest running it in its own process.
//! No test opens a database: the families' start runs with no pool, and the backend target is a
//! refused loopback address.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::process::{Command, Output};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use bytes::Bytes;
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::{
    BackendStatus, ConfigEpoch, Extensions, FamilyContext, FramePublisher, LeaseState,
    PublishRefused, StartupRecorder,
};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::startup_step::{self, StepOutcome};
use gobby_daemon::family_start::{ConfigEpochSource, PrepareInputs, prepare};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::startup::family::StartupProgressFamily;
use gobby_daemon::startup::progress::{HOOK_STEP_FAILED, WORKER_PHASE_FAILED, shared};
use gobby_daemon::state::RuntimeState;
use gobby_test_support::full_daemon::checkout_python;
use http_body_util::{BodyExt, Empty};
use hyper::header::{CONTENT_TYPE, HeaderMap, RETRY_AFTER};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const ROW: &str = "/api/admin/startup-progress";
/// The backend target: a loopback port nothing listens on, the recorded refusal case's target.
const TARGET: &str = "127.0.0.1:1";
/// Text no public body may carry.
const SENTINELS: [&str; 6] = [
    "/Users/sentinel-home/.gobby/x",
    "sentinel-user-6f1c",
    "sentinel-pass-91ab",
    "qdrant-key-sentinel-7f3a",
    "postgresql://u:sentinel-pass-91ab@h/db?sslpassword=sentinel-query-3d",
    "sentinel-query-3d",
];

static ROW_FAMILY: StartupProgressFamily = StartupProgressFamily;

/// An in-process front door over the row's family, routed native, and the senders of the
/// backend status and lease state its runtime reads.
struct Door {
    door: Arc<FrontDoor>,
    backend: watch::Sender<BackendStatus>,
    lease: watch::Sender<LeaseState>,
}

impl Door {
    /// A door whose backend is `status` and whose lease is active.
    fn new(status: BackendStatus) -> Self {
        let (backend, backend_rx) = watch::channel(status);
        let (lease, lease_rx) = watch::channel(LeaseState::Active);
        let mut state = FrontDoorState::new(
            TARGET.parse().expect("the target parses"),
            BackendState::Down,
            Arc::new(
                AuthState::new("boot-secret".into(), None, Default::default())
                    .expect("an auth state"),
            ),
        );
        state.runtime = Some(Arc::new(RuntimeState {
            mode: RunMode::Hub,
            lease: None,
            lease_state: Some(lease_rx),
            backend: backend_rx,
            backend_wait: watch::channel(None).1,
            write_token: Default::default(),
            terminal_route: Default::default(),
        }));
        let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [&ROW_FAMILY];
        let table = RouteTable::new(&families, &native_routes(), &state);
        Self {
            door: Arc::new(FrontDoor::new(state, table)),
            backend,
            lease,
        }
    }

    /// A door whose backend is starting.
    fn starting() -> Self {
        Self::new(BackendStatus::Starting { pid: 42 })
    }

    /// The status, headers and body bytes the door answers `method` on `path` with, sent
    /// unauthenticated.
    async fn send(&self, method: Method, path: &str) -> (StatusCode, HeaderMap, Bytes) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .expect("a request");
        let response = self
            .door
            .handle(request, "127.0.0.1:1234".parse().expect("a peer"), false)
            .await;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("a body")
            .to_bytes();
        (status, headers, body)
    }

    /// Serves the door on a loopback listener the test binds, and returns its address.
    async fn serve(&self) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the door's listener");
        let address = listener.local_addr().expect("the listener's address");
        let door = Arc::clone(&self.door);
        tokio::spawn(async move {
            while let Ok((stream, peer)) = listener.accept().await {
                let door = Arc::clone(&door);
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                        let door = Arc::clone(&door);
                        async move {
                            let request = request.map(Body::new);
                            Ok::<_, std::convert::Infallible>(
                                door.handle(request, peer, false).await,
                            )
                        }
                    });
                    let _ = server_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        address
    }
}

fn native_routes() -> BTreeMap<String, RouteBackend> {
    BTreeMap::from([("startup_progress".to_owned(), RouteBackend::Native)])
}

/// An unauthenticated GET of `path` over a fresh connection to `address`: the status and body.
async fn socket_get(address: SocketAddr, path: &str) -> (StatusCode, String) {
    let stream = TcpStream::connect(address)
        .await
        .expect("connect to the door");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("an HTTP/1.1 handshake");
    tokio::spawn(connection);
    let request = Request::get(path)
        .header("host", address.to_string())
        .body(Empty::<Bytes>::new())
        .expect("a request");
    let response = sender.send_request(request).await.expect("a response");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("a body")
        .to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn json_of(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

/// The recorded startup-progress corpus.
fn corpus() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/startup_progress.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

/// The recorded case `name`.
fn case(name: &str) -> Value {
    corpus()["cases"]
        .as_array()
        .expect("cases is a list")
        .iter()
        .find(|case| case["name"] == json!(name))
        .cloned()
        .unwrap_or_else(|| panic!("the corpus records {name}"))
}

/// `body` as compact JSON in its own key order, with `elapsed_seconds` checked to be a number
/// and then masked.
fn masked(body: &str) -> String {
    let mut value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    assert!(
        value["elapsed_seconds"].is_f64(),
        "elapsed_seconds is a number: {body}"
    );
    value["elapsed_seconds"] = json!("@mask@");
    value.to_string()
}

/// The recorded case's body with each error text replaced by the hook-step fixed text, masked.
fn expected_body(name: &str) -> String {
    let case = case(name);
    let recorded = case["response"]["body_bytes"]
        .as_str()
        .expect("body_bytes is text");
    let mut value: Value = serde_json::from_str(recorded).expect("the recorded body is JSON");
    for entry in value["errors"].as_array_mut().expect("errors is a list") {
        entry["error"] = json!(HOOK_STEP_FAILED);
    }
    masked(&value.to_string())
}

fn names(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Records the recorded case's inputs on the shared state as a start hook would: each recorded
/// error is a failed step under its subsystem's name.
fn record_inputs(name: &str) {
    let case = case(name);
    let inputs = &case["inputs"];
    let progress = shared();
    for step in names(&inputs["completed"]) {
        progress.record_step("fixture_corpus", &step, StepOutcome::Completed.as_str());
    }
    for step in names(&inputs["scheduled"]) {
        progress.record_step("fixture_corpus", &step, StepOutcome::Scheduled.as_str());
    }
    for error in inputs["errors"].as_array().expect("errors is a list") {
        let subsystem = error["subsystem"].as_str().expect("subsystem is text");
        progress.record_step("fixture_corpus", subsystem, StepOutcome::Failed.as_str());
    }
}

/// The standby 503 the front door answers while the lease is not active.
fn standby_body() -> Value {
    json!({
        "error": "standby",
        "status": "unavailable",
        "state": "standby",
        "backend": {"state": "standby", "target": TARGET},
    })
}

/// The refusal 503 body for `reason`.
fn refused_body(reason: &str) -> Value {
    json!({
        "error": "backend_refused",
        "status": "unavailable",
        "backend": {"state": "refused", "refusal": reason, "target": TARGET},
    })
}

/// An epoch source that finds no stored row.
struct Unpublished;

impl ConfigEpochSource for Unpublished {
    fn read(&self) -> Pin<Box<dyn Future<Output = anyhow::Result<ConfigEpoch>> + Send + '_>> {
        Box::pin(async { Ok(ConfigEpoch::unpublished()) })
    }
}

struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(&self, _filter: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// A family whose start hook records `steps` through the typed helper.
struct RecordingFamily {
    name: &'static str,
    steps: &'static [(&'static str, StepOutcome)],
}

impl RouteFamily<FrontDoorState> for RecordingFamily {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            let Some(recorder) = ctx.startup() else {
                return Err(HookError::Fatal {
                    message: "the family context carries no startup recorder".to_owned(),
                    relaunch_could_clear: false,
                });
            };
            for (step, outcome) in self.steps {
                startup_step::record(recorder.as_ref(), self.name, step, *outcome);
            }
            Ok(())
        })
    }
}

static CONTENT_RECORDER: RecordingFamily = RecordingFamily {
    name: "fixture_content_recorder",
    steps: &[
        ("startup_content", StepOutcome::Completed),
        ("fixture step", StepOutcome::Completed),
    ],
};

static SERVICES_RECORDER: RecordingFamily = RecordingFamily {
    name: "fixture_services_recorder",
    steps: &[
        ("runtime_services", StepOutcome::Scheduled),
        ("config_runtime", StepOutcome::Failed),
    ],
};

/// Runs the family start over `family` with the shared state as its startup recorder, as the
/// worker form wires it, with no pool and a temporary home.
async fn start_recording(family: &'static RecordingFamily) {
    let home = TempDir::new().expect("a temporary home");
    let recorder: Arc<dyn StartupRecorder> = shared().clone();
    let families: Vec<&'static dyn RouteFamily<FrontDoorState>> = vec![family];
    let started = prepare(PrepareInputs {
        serve_pool: None,
        home: home.path().to_path_buf(),
        routes: BTreeMap::from([(family.name.to_owned(), RouteBackend::Native)]),
        publisher: Arc::new(NoFrames),
        backend: None,
        lease: None,
        epoch_source: Arc::new(Unpublished),
        cpu_count: 8,
        families,
        extensions: Extensions::new(),
        startup: Some(recorder),
    })
    .await;
    assert!(
        started.is_ok(),
        "the recording family starts: {:?}",
        started.err()
    );
}

#[tokio::test]
async fn native_row_answers_pythons_body_shape_while_starting() {
    let door = Door::starting();

    let (status, headers, body) = door.send(Method::GET, ROW).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "the row answers while the backend starts: {}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(headers[CONTENT_TYPE], "application/json");
    assert_eq!(
        masked(&String::from_utf8_lossy(&body)),
        expected_body("starting"),
        "a fresh state is the recorded starting body"
    );

    record_inputs("steps_and_error");
    let (status, _, body) = door.send(Method::GET, ROW).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        masked(&String::from_utf8_lossy(&body)),
        expected_body("steps_and_error"),
        "recorded steps give the recorded shape and safe fields, each error the fixed text"
    );
}

#[tokio::test]
async fn starting_backend_answers_the_row_and_503_starting_elsewhere() {
    let door = Door::starting();

    let (status, _, body) = door.send(Method::GET, ROW).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the row answers from the native state: {}",
        String::from_utf8_lossy(&body)
    );

    let (status, headers, body) = door.send(Method::GET, "/api/tasks").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[RETRY_AFTER], "1");
    assert_eq!(
        json_of(&body),
        json!({"status": "unavailable", "backend": {"state": "starting", "target": TARGET}}),
        "a proxied row answers the typed starting 503"
    );
}

#[tokio::test]
async fn row_shows_only_public_text_for_sentinel_failures() {
    let door = Door::starting();
    let progress = shared();
    for sentinel in SENTINELS {
        progress.record_step(sentinel, sentinel, sentinel);
    }
    progress.record_phase_failed("config_runtime");
    let address = door.serve().await;

    let (status, body) = socket_get(address, ROW).await;

    assert_eq!(status, StatusCode::OK, "the row answers: {body}");
    for sentinel in SENTINELS {
        assert!(!body.contains(sentinel), "{sentinel} in {body}");
    }
    let value: Value = serde_json::from_str(&body).expect("the body is JSON");
    let unnamed: Vec<Value> = SENTINELS
        .iter()
        .map(|_| json!({"subsystem": "unnamed step", "error": HOOK_STEP_FAILED}))
        .chain([json!({"subsystem": "config_runtime", "error": WORKER_PHASE_FAILED})])
        .collect();
    assert_eq!(value["errors"], json!(unnamed), "only fixed text: {body}");
    assert_eq!(value["steps_completed"], json!([]));
    assert_eq!(value["steps_scheduled"], json!([]));

    let reason = "worker phase config_runtime refused the start; see the daemon log";
    door.backend.send_replace(BackendStatus::Refused {
        reason: reason.to_owned(),
    });
    let (status, body) = socket_get(address, ROW).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap_or(Value::Null),
        refused_body(reason),
        "a refused backend answers the refusal before the row"
    );

    door.backend
        .send_replace(BackendStatus::Starting { pid: 42 });
    door.lease.send_replace(LeaseState::Standby);
    let (status, body) = socket_get(address, ROW).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap_or(Value::Null),
        standby_body(),
        "a standby lease answers standby before the row"
    );
}

#[tokio::test]
async fn native_row_needs_no_credential() {
    let door = Door::starting();
    let request = Request::get(ROW).body(Body::empty()).expect("a request");
    assert!(
        request.headers().get("authorization").is_none(),
        "the request carries no credential"
    );

    let response = door
        .door
        .handle(request, "127.0.0.1:1234".parse().expect("a peer"), false)
        .await;

    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("a body")
        .to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "the row answers without a credential: {}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(
        masked(&String::from_utf8_lossy(&body)),
        expected_body("starting")
    );
}

#[tokio::test]
async fn row_claims_exact_get_only() {
    let door = Door::starting();
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [&ROW_FAMILY];
    let state = FrontDoorState::new(
        TARGET.parse().expect("the target parses"),
        BackendState::Down,
        Arc::new(
            AuthState::new("boot-secret".into(), None, Default::default()).expect("an auth state"),
        ),
    );
    let table = RouteTable::new(&families, &native_routes(), &state);

    assert_eq!(
        table.claim_owner(&Method::GET, ROW, false),
        Some("startup_progress"),
        "GET on the exact path is claimed"
    );
    for (method, path) in [
        (Method::POST, ROW),
        (Method::HEAD, ROW),
        (Method::GET, "/api/admin/startup-progress/x"),
    ] {
        assert_eq!(
            table.claim_owner(&method, path, false),
            None,
            "{method} {path} is not claimed"
        );
    }
    let (status, _, _) = door.send(Method::POST, ROW).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "an unclaimed POST is proxied to the absent backend"
    );
}

#[tokio::test]
async fn refused_backend_answers_503_backend_refused_before_the_row() {
    let case = case("refused_503");
    let reason = case["inputs"]["reason"].as_str().expect("a reason");
    assert_eq!(case["inputs"]["target"], json!(TARGET));
    let door = Door::new(BackendStatus::Refused {
        reason: reason.to_owned(),
    });

    let (status, headers, body) = door.send(Method::GET, ROW).await;

    assert_eq!(status.as_u16(), case["response"]["status"]);
    assert_eq!(headers[CONTENT_TYPE], "application/json");
    assert_eq!(headers[RETRY_AFTER], "1");
    assert_eq!(
        String::from_utf8_lossy(&body),
        case["response"]["body_bytes"]
            .as_str()
            .expect("body_bytes is text"),
        "the refusal's bytes are the recorded ones"
    );
}

#[tokio::test]
async fn standby_answers_standby_before_the_row() {
    let door = Door::starting();
    door.lease.send_replace(LeaseState::Standby);

    let (status, headers, body) = door.send(Method::GET, ROW).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[RETRY_AFTER], "1");
    assert_eq!(json_of(&body), standby_body());
}

#[tokio::test]
async fn start_hook_recorded_step_shows_on_the_row() {
    let door = Door::starting();
    start_recording(&CONTENT_RECORDER).await;

    let (status, _, body) = door.send(Method::GET, ROW).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "the row answers: {}",
        String::from_utf8_lossy(&body)
    );
    let value = json_of(&body);
    assert_eq!(
        value["steps_completed"],
        json!(["startup_content", "unnamed step"]),
        "a public name shows as itself and any other as the fixed name"
    );
    assert_eq!(value["errors"], json!([]));
}

#[tokio::test]
async fn spawn_records_reset_and_process_records_persist_on_the_row() {
    let door = Door::starting();
    let progress = shared();
    progress.record_hub_step();
    progress.record_step(
        "fixture_family",
        "startup_content",
        StepOutcome::Completed.as_str(),
    );
    progress.record_phase_failed("config_runtime");
    progress.finish();

    progress.begin_spawn();
    let (status, _, body) = door.send(Method::GET, ROW).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "the row answers: {}",
        String::from_utf8_lossy(&body)
    );
    let value = json_of(&body);
    assert_eq!(
        value["steps_completed"],
        json!(["PostgreSQL hub initialized", "startup_content"]),
        "process records persist across a spawn"
    );
    assert_eq!(value["errors"], json!([]), "spawn records reset");
    assert_eq!(value["done"], json!(false), "done resets at a spawn");
}

/// Runs the checkout's `_poll_startup_progress` against `port` with `max_wait=20`.
const POLL_SCRIPT: &str = "import sys\n\
from gobby.cli.daemon_start import _poll_startup_progress\n\
sys.exit(0 if _poll_startup_progress(int(sys.argv[1]), max_wait=20) else 1)\n";

/// Runs the poll in a child with a cleared environment inside `home`.
fn run_poll(python: &Path, home: &Path, port: u16) -> Output {
    Command::new(python)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("GOBBY_HOME", home)
        .env("GOBBY_TEST_PROTECT", "1")
        .current_dir(home)
        .args(["-I", "-c", POLL_SCRIPT, &port.to_string()])
        .output()
        .expect("run the poll child")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pythons_poll_shows_a_step_error_from_the_native_row() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let python = checkout_python(&repo_root);
    assert!(python.is_file(), "run uv sync first");
    let door = Door::starting();
    shared().record_hub_step();
    start_recording(&SERVICES_RECORDER).await;
    shared().finish();
    let address = door.serve().await;
    let home = TempDir::new().expect("a temporary home for the poll");
    let home_path = home.path().to_path_buf();

    let poll = tokio::task::spawn_blocking(move || run_poll(&python, &home_path, address.port()))
        .await
        .expect("the poll child's task");

    let stdout = String::from_utf8_lossy(&poll.stdout);
    let stderr = String::from_utf8_lossy(&poll.stderr);
    assert_eq!(
        poll.status.code(),
        Some(0),
        "the poll passes against the native row\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    for line in [
        "  + PostgreSQL hub initialized",
        "Background tasks:",
        "  ~ runtime_services",
    ] {
        assert!(
            stdout.lines().any(|printed| printed == line),
            "stdout has {line:?}: {stdout}"
        );
    }
    let error = format!("  ! config_runtime: {HOOK_STEP_FAILED}");
    assert!(
        stderr.lines().any(|printed| printed == error),
        "stderr has {error:?}: {stderr}"
    );
}

//! Startup readiness with an isolated recorder and synthetic provider.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use bytes::Bytes;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::startup::schedule;
use gobby_ai::{AiFamily, AiState};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::{
    ActivationEntry, StopMode, activate_families, deactivate_families,
};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, StartupRecorder, config_channel,
};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tower_service::Service;

#[path = "startup/composition.rs"]
mod composition;

const BASE: &str = "http://127.0.0.1:9/v1";
const LMS: &str = "http://127.0.0.1:1234/v1";

const AI_ROUTES: [(Method, &str, &str, bool); 6] = [
    (Method::POST, "/api/embeddings", "embed", true),
    (Method::GET, "/api/embeddings/status", "embed", false),
    (Method::GET, "/api/embeddings/doctor", "embed", false),
    (Method::GET, "/api/llm/status", "text_generate", false),
    (Method::POST, "/api/llm/generate", "text_generate", true),
    (Method::POST, "/api/llm/chat/completions", "tool_chat", true),
];

#[test]
fn ai_family_declares_six_runtime_grant_rows() {
    let family = AiFamily::new(state(None, Host::new(Health::Ready, false)));
    let ai: &dyn RouteFamily<()> = &family;
    let requirements = ai.grant_requirements();
    assert_eq!(requirements.len(), AI_ROUTES.len());
    for (method, path, capability, effectful) in AI_ROUTES {
        let row = requirements
            .iter()
            .find(|row| row.method == method && row.path == path)
            .expect("AI route declares a runtime grant");
        assert_eq!(row.required.name, capability, "{method} {path}");
        assert_eq!(row.required.mode, Some("daemon"), "{method} {path}");
        assert_eq!(row.required.operation, None, "{method} {path}");
        assert_eq!(row.effectful, effectful, "{method} {path}");
    }
}

#[tokio::test]
async fn ai_family_claims_five_native_routes_without_voice() {
    let host = Host::new(Health::Ready, false);
    let family: &'static dyn RouteFamily<()> =
        Box::leak(Box::new(AiFamily::new(state(None, host.clone()))));
    let ctx = FamilyContext::unconfigured();
    let budget = Duration::from_secs(1);
    let paths: Vec<_> = AI_ROUTES
        .into_iter()
        .map(|(method, path, _, _)| {
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .expect("synthetic AI route")
                .into_parts()
                .0
        })
        .collect();
    assert!(paths.iter().all(|parts| !family.claims(parts)));
    let entry = [ActivationEntry {
        family,
        backend: RouteBackend::Native,
    }];
    activate_families(&entry, &ctx, budget)
        .await
        .expect("native activation succeeds");
    let ownership: Vec<_> = paths.iter().map(|parts| family.claims(parts)).collect();
    let failures = deactivate_families(&entry, StopMode::Stop, Instant::now() + budget).await;
    assert!(failures.is_empty());
    assert!(paths.iter().all(|parts| !family.claims(parts)));
    assert_eq!(ownership, [true, true, true, false, true, true]);
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    assert!(host.commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ai_family_owns_generation_only_during_native_activation() {
    static FAMILY: OnceLock<AiFamily> = OnceLock::new();
    let host = Host::new(Health::Ready, false);
    let family: &'static dyn RouteFamily<()> =
        FAMILY.get_or_init(|| AiFamily::new(state(None, host.clone())));
    let ctx = FamilyContext::unconfigured();
    let budget = Duration::from_secs(1);
    let (parts, body) = Request::post("/api/llm/generate")
        .body(Body::from("{}"))
        .expect("synthetic generation request")
        .into_parts();

    assert_eq!(family.name(), "ai");
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    assert!(!family.claims(&parts), "the constructed owner is inert");
    for backend in [RouteBackend::Proxy, RouteBackend::Compare] {
        activate_families(&[ActivationEntry { family, backend }], &ctx, budget)
            .await
            .expect("non-native lifecycle succeeds");
        assert!(!family.claims(&parts), "only Native owns the effectful row");
    }

    let native = [ActivationEntry {
        family,
        backend: RouteBackend::Native,
    }];
    activate_families(&native, &ctx, budget)
        .await
        .expect("native lifecycle succeeds");
    assert!(family.claims(&parts), "Native claims its generation row");
    let (other, _) = Request::post("/api/embeddings/switch")
        .body(Body::empty())
        .expect("synthetic neighboring route")
        .into_parts();
    assert!(!family.claims(&other), "the switch is a separate family");

    let mut router = family.router();
    let response = router
        .call(Request::from_parts(parts.clone(), body))
        .await
        .expect("native family route replies");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    assert!(host.commands.lock().unwrap().is_empty());

    let failures = deactivate_families(&native, StopMode::Stop, Instant::now() + budget).await;
    assert!(failures.is_empty(), "native teardown succeeds");
    assert!(!family.claims(&parts), "teardown releases generation");
}

#[derive(Default)]
struct Recorder(Mutex<Vec<(String, String, String)>>);

impl StartupRecorder for Recorder {
    fn record_step(&self, family: &str, step: &str, outcome: &str) {
        self.0
            .lock()
            .unwrap()
            .push((family.into(), step.into(), outcome.into()));
    }
}

impl Recorder {
    fn assert_outcome(&self, outcome: &str) {
        assert_eq!(
            *self.0.lock().unwrap(),
            [(
                "ai".to_owned(),
                "embedding_check".to_owned(),
                outcome.to_owned()
            )]
        );
    }
}

struct Publisher;
impl FramePublisher for Publisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        panic!("embedding startup does not broadcast frames")
    }
}

fn context(recorder: Arc<Recorder>) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: Arc::new(Publisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: Some(recorder),
        extensions: Extensions::new(),
    })
}

struct NoSecrets;
impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("ordinary fixture has no sealed values")
    }
    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("ordinary fixture has no secrets")
    }
}

enum Health {
    Ready,
    Unavailable,
    ConnectFailure,
    Blocked,
}

struct Host {
    health: Health,
    cli: bool,
    calls: AtomicUsize,
    commands: Mutex<Vec<Vec<String>>>,
    entered: Notify,
    release: Notify,
}

impl Host {
    fn new(health: Health, cli: bool) -> Arc<Self> {
        Arc::new(Self {
            health,
            cli,
            calls: AtomicUsize::new(0),
            commands: Mutex::default(),
            entered: Notify::new(),
            release: Notify::new(),
        })
    }
}

fn response(status: StatusCode, value: Value) -> HostResponse {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    HostResponse {
        status,
        headers,
        body: Bytes::from(value.to_string()),
    }
}

impl AiHost for Host {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if request.method == Method::GET {
                assert!(request.url.ends_with("/models"));
                return Ok(response(StatusCode::OK, json!({"data":[]})));
            }
            assert_eq!(request.method, Method::POST);
            assert!(request.url.ends_with("/embeddings"));
            match self.health {
                Health::Blocked => {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                Health::Ready => {}
                Health::Unavailable => {
                    return Ok(response(
                        StatusCode::BAD_REQUEST,
                        json!({"error":{"message":"ordinary failure"}}),
                    ));
                }
                Health::ConnectFailure => {
                    return Err(TransportError::Connect(
                        "synthetic connection failure".into(),
                    ));
                }
            }
            Ok(response(
                StatusCode::OK,
                json!({"data":[{"index":0,"embedding":[0.25,0.5]}]}),
            ))
        })
    }
    fn run(&self, argv: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        self.commands
            .lock()
            .unwrap()
            .push(argv.iter().map(|s| (*s).to_owned()).collect());
        let stdout = if argv == ["lms", "server", "status"] {
            "running"
        } else {
            ""
        };
        Box::pin(async move {
            Ok(CommandOutput {
                code: Some(0),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        })
    }
    fn which(&self, name: &str) -> Option<PathBuf> {
        self.cli.then(|| PathBuf::from(name))
    }
    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

fn state(base: Option<&str>, host: Arc<Host>) -> Arc<AiState> {
    let mut values = json!({"ai.embeddings.model":"synthetic-embed", "ai.embeddings.dim":2});
    if let Some(base) = base {
        values["ai.embeddings.api_base"] = json!(base);
    }
    let snapshot = AiConfigSnapshot::from_active(ActiveState {
        revision: 1,
        document: serde_json::from_value(json!({
            "desired_values":{}, "active_values":values, "desired_overrides":{},
            "pending_restart_keys":[], "failed_live_keys":{}, "desired_bindings":{}, "active_bindings":{},
        })).unwrap(),
    }, "startup-fixture").expect("valid synthetic config");
    let (_, config) = watch::channel(Some(Arc::new(snapshot)));
    AiState::new(config, Arc::new(NoSecrets), host)
}

#[tokio::test(start_paused = true)]
async fn native_embedding_check_is_once_and_off_admission_path() {
    let host = Host::new(Health::Blocked, false);
    let record = Arc::new(Recorder::default());
    let ctx = context(record.clone());
    let worker = schedule(&ctx, state(Some(BASE), host.clone()))
        .expect("native startup schedules readiness");
    tokio::time::timeout(Duration::from_secs(1), host.entered.notified())
        .await
        .expect("background worker entered provider");
    assert!(!worker.is_finished());
    assert!(record.0.lock().unwrap().is_empty());
    host.release.notify_one();
    worker.await.expect("startup worker completes");
    record.assert_outcome("completed");
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
    assert!(host.commands.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn embedding_startup_records_step_and_keyword_warning() {
    let host = Host::new(Health::Ready, false);
    let record = Arc::new(Recorder::default());
    if let Some(worker) = schedule(&context(record.clone()), state(None, host.clone())) {
        worker.await.unwrap();
    }
    assert!(record.0.lock().unwrap().is_empty());
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);

    for (base, health, outcome, calls) in [
        (LMS, Health::Ready, "LM Studio CLI not found on PATH", 0),
        (
            BASE,
            Health::Unavailable,
            "unreachable at http://127.0.0.1:9/v1",
            1,
        ),
    ] {
        let host = Host::new(health, false);
        let record = Arc::new(Recorder::default());
        schedule(&context(record.clone()), state(Some(base), host.clone()))
            .expect("configured startup schedules readiness")
            .await
            .unwrap();
        record.assert_outcome(outcome);
        assert_eq!(host.calls.load(Ordering::SeqCst), calls);
        assert!(host.commands.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn request_and_startup_share_local_recovery_guard() {
    let host = Host::new(Health::ConnectFailure, true);
    let record = Arc::new(Recorder::default());
    schedule(&context(record.clone()), state(Some(LMS), host.clone()))
        .expect("native startup schedules readiness")
        .await
        .unwrap();
    record.assert_outcome("LM Studio final health check failed at http://127.0.0.1:1234/v1");
    let commands = host.commands.lock().unwrap();
    assert_eq!(
        commands.len(),
        3,
        "health retries must not recursively start readiness"
    );
    assert_eq!(commands[0], ["lms", "server", "status"]);
    assert_eq!(commands[1], ["lms", "ps"]);
    assert_eq!(
        commands[2],
        ["lms", "load", "qwen/qwen3-embedding-0.6b@q8_0", "-y"]
    );
}

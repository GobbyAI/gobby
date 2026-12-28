//! The public health contract at the actual front door, without a worker or pool.

use std::io::{Read, Seek};
use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use gobby_core::{
    api_key_format,
    bootstrap::{RouteBackend, RunMode},
    family::{
        BackendStatus, ConfigEpoch, ContextParts, Extensions, FamilyContext, LeaseState, StartForm,
        config_channel,
    },
};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{BackendState, HealthFamily, SERVED_BY_HEADER, not_found};
use crate::{
    front_door::{
        FrontDoor, FrontDoorState,
        auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture},
        proxy::client_for,
        routes::RouteTable,
        worker_admission::AdmissionWriter,
    },
    startup::progress::StartupProgress,
    state::RuntimeState,
};

const TARGET: &str = "127.0.0.1:9";
const WAIT: &str = "waiting for the active daemon lease";

#[test]
fn pipeline_decision_fallback_redacts_tokens_in_logs() {
    let mut log = tempfile::tempfile().expect("isolated log capture");
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(log.try_clone().expect("clone log writer"))
        .finish();
    let token = "synthetic-approval-token-that-must-not-be-logged";
    let _rebuild_all = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    tracing::subscriber::with_default(subscriber, || {
        for action in ["approve", "%72eject"] {
            let request = Request::post(format!("/api/pipelines/{action}/{token}"))
                .body(())
                .expect("decision target");
            assert_eq!(not_found(&request).status(), StatusCode::NOT_FOUND);
        }
    });
    log.rewind().expect("rewind captured log");
    let mut captured = String::new();
    log.read_to_string(&mut captured)
        .expect("read captured log");
    assert_eq!(captured.matches("no route claims this request").count(), 2);
    assert!(!captured.contains(token), "approval token reached the log");
    assert_eq!(captured.matches("method=POST").count(), 2);
    assert!(captured.contains("path=/api/pipelines/approve/<redacted>"));
    assert!(captured.contains("path=/api/pipelines/reject/<redacted>"));
}

struct FixtureKey(String);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((hash == self.0).then(|| KeyIdentity {
                user_id: "fixture-user".into(),
                machine_id: "fixture-machine".into(),
                key_id: "fixture-key".into(),
            }))
        })
    }
}

struct Fixture {
    home: tempfile::TempDir,
    state: FrontDoorState,
    startup: Arc<StartupProgress>,
    writer: AdmissionWriter,
    lease: watch::Sender<LeaseState>,
    backend: watch::Sender<BackendStatus>,
    wait: watch::Sender<Option<String>>,
    key: String,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("isolated home");
        let target = TARGET.parse().expect("backend target");
        let key = api_key_format::encode(&[7; 32]);
        let auth = AuthState::new(
            "test-front-door-secret".into(),
            Some(Arc::new(FixtureKey(api_key_format::hash(&key)))),
            Default::default(),
        )
        .expect("fixture authorization");
        let mut state = FrontDoorState::new(target, BackendState::Starting, Arc::new(auth));
        state.client = client_for(StartForm::NoWorker);
        let (writer, admission) = AdmissionWriter::new();
        writer.reset(1);
        state.admission = Some(admission);
        let (backend, backend_rx) = watch::channel(BackendStatus::Starting { pid: 1 });
        let (lease, lease_rx) = watch::channel(LeaseState::Active);
        let (wait, backend_wait) = watch::channel(None);
        state.runtime = Some(Arc::new(RuntimeState {
            mode: RunMode::Hub,
            lease: None,
            lease_state: Some(lease_rx.clone()),
            backend: backend_rx.clone(),
            backend_wait,
            write_token: Default::default(),
            terminal_route: Default::default(),
        }));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let startup = Arc::new(StartupProgress::new());
        let mut extensions = Extensions::new();
        extensions.insert_shared(startup.clone());
        extensions.insert(
            gobby_obs::hook_runtime::Observer::start(home.path()).expect("fixture stamp observer"),
        );
        state.context = Arc::new(FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: Some(backend_rx),
            lease: Some(lease_rx),
            budget: None,
            serve_pool: None,
            config,
            home: home.path().to_path_buf(),
            degraded: Default::default(),
            config_publisher,
            startup: Some(startup.clone()),
            extensions,
        }));
        Self {
            home,
            state,
            startup,
            writer,
            lease,
            backend,
            wait,
            key,
        }
    }

    fn door(&self, selected: Option<RouteBackend>) -> FrontDoor {
        let routes = selected
            .into_iter()
            .map(|backend| ("health".into(), backend))
            .collect();
        let table = RouteTable::new(&[&HealthFamily], &routes, &self.state);
        FrontDoor::new(self.state.clone(), table)
    }

    async fn health(
        &self,
        door: &FrontDoor,
        authenticated: bool,
        expected_status: StatusCode,
    ) -> Value {
        let mut request = Request::get("/api/health");
        if authenticated {
            request = request.header(header::AUTHORIZATION, format!("Bearer {}", self.key));
        }
        let peer = SocketAddr::from(([192, 0, 2, 9], 49152));
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            door.handle(
                request.body(Body::empty()).expect("health request"),
                peer,
                false,
            ),
        )
        .await
        .expect("health must answer without blocking on startup or worker I/O");
        assert_eq!(response.status(), expected_status);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = to_bytes(response.into_body(), 4096)
            .await
            .expect("health body");
        serde_json::from_slice(&bytes).expect("JSON health body")
    }

    fn stamp_path(&self) -> std::path::PathBuf {
        self.home.path().join("bin").join(".ghook-runtime.json")
    }

    async fn wait_for_stamp(&self, expected: &Value) {
        use std::time::Duration;

        tokio::time::timeout(Duration::from_secs(5), async {
            while gobby_obs::hook_runtime::snapshot(&self.state.context).to_json() != *expected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture stamp observation");
    }

    fn diagnostics(&self, stamp: Value) -> Value {
        let minimum = include_str!("../../../../../src/gobby/install/version_pins.py")
            .lines()
            .find_map(|line| line.trim().strip_prefix("\"ghook\": \""))
            .and_then(|line| line.strip_suffix("\","))
            .expect("Python oracle's managed hook version floor");
        let mut result = json!({
            "stamp_path": self.stamp_path(),
            "expected_schema_version": 1,
            "minimum_ghook_version": minimum,
            "schema_version": null,
            "ghook_version": null,
            "response_capability": null,
            "compatible": null,
        });
        result
            .as_object_mut()
            .unwrap()
            .extend(stamp.as_object().unwrap().clone());
        result
    }

    fn admission_report(&self) -> Value {
        self.state.admission.as_ref().unwrap().snapshot().report()
    }
}

#[tokio::test]
async fn native_health_port_answers_startup_with_recovery_pending_and_no_worker() {
    let fixture = Fixture::new();
    fixture.startup.begin_spawn();
    fixture.startup.mark_recovery_pending();
    let door = fixture.door(Some(RouteBackend::Native));

    let body = fixture.health(&door, false, StatusCode::OK).await;

    assert_eq!(body["restart_recovery_pending"], true);
    assert_eq!(body["install_dir"], Value::Null);
    assert_eq!(body["gdaemon"]["admission"]["state"], "unbound");
    assert!(body.get("gterm_host").is_none());

    fixture.startup.finish();
    let ready = fixture.health(&door, false, StatusCode::OK).await;
    assert_eq!(ready["restart_recovery_pending"], false);
    assert_eq!(ready["install_dir"], Value::Null);
}

#[tokio::test]
async fn native_health_port_reads_worker_recovery_without_contacting_the_worker() {
    let mut fixture = Fixture::new();
    fixture.state.client = client_for(StartForm::Worker);
    fixture.writer.bound(1);
    fixture.startup.finish();
    let door = fixture.door(Some(RouteBackend::Native));

    let pending = fixture.health(&door, false, StatusCode::OK).await;
    assert_eq!(pending["restart_recovery_pending"], true);

    fixture.startup.mark_recovery_ready();
    let ready = fixture.health(&door, false, StatusCode::OK).await;
    assert_eq!(ready["restart_recovery_pending"], false);
}

#[tokio::test]
async fn native_health_port_matches_ready_and_degraded_python_fields_for_each_caller() {
    let fixture = Fixture::new();
    fixture.writer.bound(1);
    fixture.startup.mark_recovery_ready();
    let install_dir = fixture.home.path().join("installed/gobby");
    fixture
        .startup
        .set_install_dir(install_dir.to_str().expect("fixture path"));
    let door = fixture.door(Some(RouteBackend::Native));
    let mut expected = json!({
        "status": "ok",
        "mode": "hub",
        "degraded_services": [],
        "hook_runtime": fixture.diagnostics(json!({
            "state": "absent",
            "detail": "Runtime stamp is absent; compatibility has not been observed.",
        })),
        "install_dir": install_dir,
        "restart_recovery_pending": false,
        "gdaemon": {"admission": fixture.admission_report(), "degraded": [], "periodic": null},
    });

    fixture.wait_for_stamp(&expected["hook_runtime"]).await;
    for authenticated in [false, true] {
        assert_eq!(
            fixture.health(&door, authenticated, StatusCode::OK).await,
            expected
        );
    }

    let absent = expected["hook_runtime"].clone();
    let stamp = fixture.stamp_path();
    std::fs::create_dir(stamp.parent().expect("stamp directory")).expect("fixture bin directory");
    std::fs::write(
        &stamp,
        r#"{"schema_version":2,"ghook_version":"99.0.0","response_capability":"hook-response.v1","private":"must not escape"}"#,
    )
    .expect("fixture hook stamp");
    expected["status"] = json!("degraded");
    expected["hook_runtime"] = fixture.diagnostics(json!({
        "state": "schema_mismatch",
        "detail": "ghook envelope schema 2 does not match daemon schema 1.",
        "schema_version": 2,
        "ghook_version": "99.0.0",
        "response_capability": "hook-response.v1",
        "compatible": false,
    }));
    fixture.wait_for_stamp(&expected["hook_runtime"]).await;
    assert_eq!(fixture.health(&door, false, StatusCode::OK).await, expected);

    std::fs::remove_file(stamp).expect("remove the fixture stamp");
    expected["hook_runtime"] = absent;
    fixture.state.context.degraded().mark("z-service");
    fixture.state.context.degraded().mark("a-service");
    expected["degraded_services"] = json!(["a-service", "z-service"]);
    expected["gdaemon"]["degraded"] = expected["degraded_services"].clone();
    fixture.wait_for_stamp(&expected["hook_runtime"]).await;
    assert_eq!(fixture.health(&door, false, StatusCode::OK).await, expected);
}

#[cfg(unix)]
#[tokio::test]
async fn native_health_port_reports_a_read_error_without_publishing_the_io_cause() {
    let fixture = Fixture::new();
    let stamp = fixture.stamp_path();
    std::fs::create_dir_all(&stamp).expect("directory instead of a stamp file");
    let raw_error = std::fs::read(stamp)
        .expect_err("reading the fixture stamp fails")
        .to_string();
    let door = fixture.door(Some(RouteBackend::Native));
    let diagnostic = fixture.diagnostics(json!({
        "state": "malformed",
        "detail": "Runtime stamp could not be read (IsADirectoryError).",
        "compatible": false,
    }));
    fixture.wait_for_stamp(&diagnostic).await;

    let body = fixture.health(&door, false, StatusCode::OK).await;

    assert_eq!(body["status"], "degraded");
    assert_eq!(body["hook_runtime"], diagnostic);
    assert!(!body.to_string().contains(&raw_error));
}

#[tokio::test]
async fn native_health_port_reports_standby_and_lost_lease_as_unavailable() {
    let fixture = Fixture::new();
    let door = fixture.door(Some(RouteBackend::Native));
    fixture.wait.send_replace(Some(WAIT.into()));
    for lease in [LeaseState::Standby, LeaseState::Lost] {
        fixture.lease.send_replace(lease);
        fixture.backend.send_replace(BackendStatus::Standby);
        let response = fixture
            .health(&door, false, StatusCode::SERVICE_UNAVAILABLE)
            .await;
        let report = fixture.admission_report();
        #[cfg(unix)]
        let expected = json!({
            "error": "standby",
            "status": "unavailable",
            "state": "standby",
            "backend": {"state": "standby", "target": TARGET, "wait": WAIT},
            "gdaemon": {"admission": report, "degraded": [], "periodic": null},
        });
        #[cfg(windows)]
        let expected = json!({
            "status": "unavailable",
            "backend": {
                "state": "starting", "target": TARGET, "wait": WAIT, "admission": report,
            },
            "gdaemon": {"admission": report, "degraded": [], "periodic": null},
        });
        assert_eq!(
            response, expected,
            "{lease:?} must preserve the client readiness wait contract",
        );
    }
}

#[tokio::test]
async fn native_health_port_default_selection_remains_proxy() {
    let mut fixture = Fixture::new();
    fixture.state.client = client_for(StartForm::Worker);
    let door = fixture.door(None);
    let response = door
        .handle(
            Request::get("/api/health").body(Body::empty()).unwrap(),
            SocketAddr::from(([127, 0, 0, 1], 49152)),
            false,
        )
        .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response.headers().contains_key(SERVED_BY_HEADER));
}

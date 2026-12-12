use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, RETRY_AFTER};
use axum::http::{Request, StatusCode};
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::lifecycle::stop::control::{StopControl, StopIntent, StopRequest, StopRequests};
use gobby_daemon::lifecycle::worker_handshake::RunnerMode;
use gobby_daemon::startup::StartForm;
use serde_json::{Value, json};

use super::seat::{seat_bearer, with_credentials};
use super::support::{
    Failure, Script, context, key, native_door, peer, ports, request, state, write_w1_marker,
};
use super::{RESTART_PATH, response_json, signed};

pub(super) const FORCE: &str = "/api/admin/restart?force=true";
const MARKERS: [&str; 2] = ["shutdown_source.json", "shutdown_intent_active.json"];

pub(super) struct Restart {
    pub(super) home: tempfile::TempDir,
    pub(super) stop: StopControl,
    pub(super) door: FrontDoor,
    pub(super) script: Arc<Script>,
}

impl Restart {
    pub(super) fn new(script: Script) -> (Self, StopRequests) {
        Self::with_ports(script, |_| {})
    }

    pub(super) fn with_ports(
        script: Script,
        configure: impl FnOnce(&mut gobby_daemon::admin_lifecycle::ports::AdminLifecyclePorts),
    ) -> (Self, StopRequests) {
        let home = tempfile::tempdir().unwrap();
        let (stop, requests) = StopControl::new();
        let script = Arc::new(script);
        let mut bindings = ports(script.clone(), stop.clone());
        configure(&mut bindings);
        let mut state = state(
            peer(),
            context(home.path(), RunnerMode::Rust, Some(bindings)),
        );
        state.client = client_for(StartForm::NoWorker);
        let state = with_credentials(state, home.path());
        let door = native_door(state, FAMILIES);
        (
            Self {
                home,
                stop,
                door,
                script,
            },
            requests,
        )
    }

    pub(super) async fn send(&self, path: &str, status: StatusCode) -> Value {
        self.check(key_request(path), status).await
    }

    pub(super) async fn check(&self, request: Request<Body>, status: StatusCode) -> Value {
        let response = self.door.handle(request, peer(), false).await;
        assert_eq!(response.status(), status);
        if status == StatusCode::SERVICE_UNAVAILABLE {
            assert_eq!(response.headers()[RETRY_AFTER], "1");
        }
        response_json(response).await
    }

    pub(super) fn assert_preflight_calls(&self, counts: [usize; 3]) {
        assert_eq!(
            [
                self.script.protected_calls.load(Ordering::Relaxed),
                self.script.proof_calls.load(Ordering::Relaxed),
                self.script.handoff_calls.load(Ordering::Relaxed),
            ],
            counts,
        );
    }

    async fn assert_restart_after_refusal(&self, requests: &mut StopRequests) {
        self.assert_no_stop(requests);
        self.script
            .preflight_recovered
            .store(true, Ordering::Relaxed);
        let body = self.send(RESTART_PATH, StatusCode::OK).await;
        assert_eq!(body["status"], "restarting");
        assert!(requests.try_recv().is_some(), "follow-up restart committed");
    }

    pub(super) fn assert_no_stop(&self, requests: &mut StopRequests) {
        assert!(!self.stop.in_progress());
        assert!(requests.try_recv().is_none());
        self.assert_no_marker();
    }

    fn assert_no_marker(&self) {
        for marker in MARKERS {
            assert!(!self.home.path().join(marker).exists(), "{marker}");
        }
    }
}

pub(super) fn key_request(path: &str) -> Request<Body> {
    request(path)
        .header(AUTHORIZATION, format!("Bearer {}", key()))
        .body(Body::empty())
        .unwrap()
}

pub(super) fn typed_unavailable() -> Value {
    json!({"status":"unavailable","backend":{"state":"down","target":peer().to_string()}})
}

async fn unavailable(script: Script) {
    let (fixture, mut requests) = Restart::new(script);
    let body = fixture
        .send(RESTART_PATH, StatusCode::SERVICE_UNAVAILABLE)
        .await;
    assert_eq!(body, typed_unavailable());
    fixture.assert_restart_after_refusal(&mut requests).await;
}

#[tokio::test]
async fn protected_runs_non_200_answers_typed_503_and_stops_nothing() {
    unavailable(Script {
        protected: Err(Failure::OddAnswer),
        ..Script::default()
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn protected_runs_deadline_answers_typed_503() {
    unavailable(Script {
        protected: Err(Failure::Deadline),
        ..Script::default()
    })
    .await;
}

#[tokio::test]
async fn protected_runs_scripted_409_and_force_bypass() {
    let protected = vec![json!({"job_name": "run in progress", "elapsed_seconds": 10.0})];
    let (fixture, mut requests) = Restart::new(Script {
        protected: Ok(protected.clone()),
        ..Script::default()
    });
    let body = fixture.send(RESTART_PATH, StatusCode::CONFLICT).await;
    assert_eq!(
        body,
        json!({
            "status":"restart_protected",
            "message":"Restart blocked by active protected cron runs",
            "protected_runs": protected
        })
    );
    fixture.assert_no_stop(&mut requests);
    assert_eq!(
        fixture.send(FORCE, StatusCode::OK).await["status"],
        "restarting"
    );
    assert_eq!(
        requests.try_recv().unwrap().request.intent,
        StopIntent::Restart
    );
}

async fn proof_refusal(message: &str) {
    let (fixture, mut requests) = Restart::new(Script {
        proof: Ok(Some(message.to_owned())),
        ..Script::default()
    });
    let body = fixture.send(FORCE, StatusCode::CONFLICT).await;
    assert_eq!(body, json!({"status": "start_refused", "message": message}));
    fixture.assert_restart_after_refusal(&mut requests).await;
}

#[tokio::test]
async fn proof_op_past_bound_answers_start_refused() {
    proof_refusal("start proof did not finish within 60s").await;
}

#[tokio::test]
async fn proof_op_failed_answers_start_refused_with_message() {
    proof_refusal("schema plan refused by scripted worker").await;
}

#[tokio::test]
async fn proof_not_serving_answers_typed_503() {
    unavailable(Script {
        proof: Err(Failure::Unreachable),
        ..Script::default()
    })
    .await;
}

#[tokio::test]
async fn proof_aborted_reply_answers_typed_503() {
    unavailable(Script {
        proof: Err(Failure::OddAnswer),
        ..Script::default()
    })
    .await;
}

#[tokio::test]
async fn signed_aborted_reply_is_never_admitted() {
    let (fixture, mut requests) = Restart::new(Script {
        managed: Err(Failure::OddAnswer),
        ..Script::default()
    });
    let aborted = signed(request(FORCE)).body(Body::empty()).unwrap();
    let body = fixture
        .check(aborted, StatusCode::SERVICE_UNAVAILABLE)
        .await;
    assert_eq!(body, typed_unavailable());
    fixture.assert_no_stop(&mut requests);
    assert_eq!(
        fixture.send(FORCE, StatusCode::OK).await["status"],
        "restarting"
    );
    assert!(requests.try_recv().is_some());
}

#[tokio::test]
async fn restart_answers_200_after_commit_before_the_marker() {
    let (fixture, mut requests) = Restart::new(Script::default());
    let body = fixture.send(RESTART_PATH, StatusCode::OK).await;
    assert_eq!(body["status"], "restarting");
    assert!(body["backend_pid"].is_null());
    assert!(body["response_time_ms"].is_number());
    fixture.assert_no_marker();
    let committed = requests
        .try_recv()
        .expect("stop committed when HTTP answered");
    assert_eq!(committed.request.intent, StopIntent::Restart);
    write_w1_marker(fixture.home.path(), &fixture.stop, committed).await;
    let python = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    let mut command = tokio::process::Command::new(python);
    command
        .kill_on_drop(true)
        .args([
            "-c",
            "
from pathlib import Path
import sys
from gobby.shutdown_intent import read_shutdown_intent
intent = read_shutdown_intent(home=Path(sys.argv[1]), consume=False)
print(intent.intent.value, intent.source)
",
        ])
        .arg(fixture.home.path());
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), command.output())
        .await
        .expect("Python marker reader deadline")
        .expect("run the Python marker reader");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"restart http_restart\n");
}

#[tokio::test]
async fn vanished_receiver_answers_typed_503_and_writes_nothing() {
    let (fixture, requests) = Restart::new(Script::default());
    drop(requests);
    let body = fixture.send(FORCE, StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(body, typed_unavailable());
    fixture.assert_no_marker();
    assert!(!fixture.stop.in_progress());
    let old = fixture.home.path().join(MARKERS[1]);
    std::fs::write(&old, b"previous CLI intent").unwrap();
    let body = fixture.send(FORCE, StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(body, typed_unavailable());
    assert_eq!(std::fs::read(old).unwrap(), b"previous CLI intent");
    assert!(!fixture.home.path().join(MARKERS[0]).exists());
    assert!(!fixture.stop.in_progress());
    assert!(fixture.stop.exit_intent().borrow().is_none());
}

#[tokio::test]
async fn dropped_request_after_commit_still_stops() {
    let (fixture, mut requests) = Restart::new(Script::default());
    let mut http = Box::pin(fixture.door.handle(key_request(FORCE), peer(), false));
    let response = http.as_mut().await;
    drop(http);
    let status = response.status();
    drop(response);
    assert_eq!(status, StatusCode::OK);
    let committed = requests.try_recv().expect("HTTP request committed a stop");
    write_w1_marker(fixture.home.path(), &fixture.stop, committed).await;
    assert!(fixture.home.path().join(MARKERS[0]).exists());
}

pub(super) async fn assert_holder_bearer_stop() {
    let (fixture, mut requests) = Restart::new(Script::default());
    let bearer = seat_bearer(request(RESTART_PATH))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        fixture.check(bearer, StatusCode::OK).await["status"],
        "restarting"
    );
    assert_eq!(
        requests.try_recv().unwrap().request.intent,
        StopIntent::Restart
    );
}

#[derive(Default)]
struct PausedProof(tokio::sync::Notify);

impl gobby_daemon::admin_lifecycle::ports::StartProofPort for PausedProof {
    fn refusal(
        &self,
    ) -> futures_util::future::BoxFuture<
        '_,
        Result<Option<String>, gobby_daemon::admin_lifecycle::ports::PortUnavailable>,
    > {
        Box::pin(async {
            self.0.notified().await;
            Ok(None)
        })
    }
}

#[tokio::test]
async fn already_restarting_then_shutdown_in_progress_until_the_generation_ends() {
    let proof = Arc::new(PausedProof::default());
    let (fixture, mut requests) = Restart::with_ports(Script::default(), |ports| {
        ports.start_proof = proof.clone();
    });
    let mut first = Box::pin(fixture.door.handle(key_request(FORCE), peer(), false));
    assert!(futures_util::poll!(first.as_mut()).is_pending());
    let second = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        fixture.send(FORCE, StatusCode::OK),
    )
    .await
    .expect("a duplicate request must not enter the pending proof");
    assert_eq!(
        second,
        json!({
            "status": "already_restarting", "message": "Restart already in progress"
        })
    );
    assert!(!fixture.stop.in_progress());
    assert!(requests.try_recv().is_none());

    proof.0.notify_one();
    let first_response = first.await;
    assert_eq!(first_response.status(), StatusCode::OK);
    assert_eq!(response_json(first_response).await["status"], "restarting");
    let committed = requests.try_recv().expect("first restart committed");
    let refusal = fixture.door.handle(key_request(FORCE), peer(), false).await;
    assert_eq!(refusal.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response_json(refusal).await["code"], "shutdown_in_progress");
    assert!(requests.try_recv().is_none());

    requests.finish_generation();
    drop(committed);
    proof.0.notify_one();
    assert_eq!(
        fixture.send(FORCE, StatusCode::OK).await["status"],
        "restarting"
    );
    assert!(requests.try_recv().is_some());
}

#[tokio::test]
async fn restart_commits_terminal_flag_and_source() {
    for (path, terminals) in [
        (RESTART_PATH, false),
        ("/api/admin/restart?terminals=true", true),
    ] {
        let (fixture, mut requests) = Restart::new(Script::default());
        assert_eq!(
            fixture.send(path, StatusCode::OK).await["status"],
            "restarting"
        );
        let committed = requests.try_recv().expect("restart committed");
        assert_eq!(committed.request.intent, StopIntent::Restart);
        assert_eq!(committed.request.drain_terminals, terminals);
        assert_eq!(committed.request.source, "http_restart");
    }
}

#[tokio::test]
async fn protected_runs_refusal_precedes_start_proof() {
    let runs = vec![json!({"job_name": "protected fixture"})];
    let (fixture, mut requests) = Restart::new(Script {
        protected: Ok(runs.clone()),
        proof: Ok(Some("scripted proof refusal".into())),
        ..Script::default()
    });
    let body = fixture.send(RESTART_PATH, StatusCode::CONFLICT).await;
    assert_eq!(body["status"], "restart_protected");
    assert_eq!(body["protected_runs"], json!(runs));
    fixture.assert_preflight_calls([1, 0, 0]);
    fixture.assert_restart_after_refusal(&mut requests).await;
}

#[tokio::test]
async fn start_proof_refusal_precedes_handoff() {
    let (fixture, mut requests) = Restart::new(Script {
        proof: Ok(Some("scripted proof refusal".into())),
        blocked_handoff: Some("scripted handoff refusal".into()),
        ..Script::default()
    });
    let body = fixture.send(RESTART_PATH, StatusCode::CONFLICT).await;
    assert_eq!(
        body,
        json!({"status": "start_refused", "message": "scripted proof refusal"})
    );
    fixture.assert_preflight_calls([1, 1, 0]);
    fixture.assert_restart_after_refusal(&mut requests).await;
}

#[tokio::test]
async fn handoff_refusal_releases_the_restart_gate() {
    let (fixture, mut requests) = Restart::new(Script {
        blocked_handoff: Some("scripted handoff refusal".into()),
        ..Script::default()
    });
    let body = fixture.send(RESTART_PATH, StatusCode::CONFLICT).await;
    assert_eq!(
        body,
        json!({"status": "handoff_pending", "message": "scripted handoff refusal"})
    );
    fixture.assert_preflight_calls([1, 1, 1]);
    fixture.assert_restart_after_refusal(&mut requests).await;
}

#[tokio::test]
async fn handoff_unavailable_answers_typed_503_and_releases_the_restart_gate() {
    unavailable(Script {
        handoff_unavailable: true,
        ..Script::default()
    })
    .await;
}

#[tokio::test]
async fn stop_busy_after_preflight_releases_the_restart_gate() {
    let proof = Arc::new(PausedProof::default());
    let (fixture, mut requests) = Restart::with_ports(Script::default(), |ports| {
        ports.start_proof = proof.clone();
    });
    let mut first = Box::pin(fixture.door.handle(key_request(FORCE), peer(), false));
    assert!(futures_util::poll!(first.as_mut()).is_pending());
    let reservation = fixture.stop.begin(tokio::time::Instant::now()).unwrap();
    assert!(
        reservation
            .hand_off(StopRequest {
                intent: StopIntent::Stop,
                drain_terminals: false,
                source: "signal",
                marker: None,
            })
            .is_ok()
    );

    proof.0.notify_one();
    let refusal = first.await;
    assert_eq!(refusal.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response_json(refusal).await["code"], "shutdown_in_progress");
    let winner = requests.try_recv().expect("signal stop committed");
    assert_eq!(winner.request.source, "signal");
    assert!(requests.try_recv().is_none());
    fixture.assert_no_marker();

    requests.finish_generation();
    proof.0.notify_one();
    assert_eq!(
        fixture.send(FORCE, StatusCode::OK).await["status"],
        "restarting"
    );
    assert!(requests.try_recv().is_some());
}

#[tokio::test]
async fn dropped_restart_during_preflight_releases_the_restart_gate() {
    let proof = Arc::new(PausedProof::default());
    let (fixture, mut requests) = Restart::with_ports(Script::default(), |ports| {
        ports.start_proof = proof.clone();
    });
    let mut first = Box::pin(fixture.door.handle(key_request(FORCE), peer(), false));
    assert!(futures_util::poll!(first.as_mut()).is_pending());
    drop(first);
    fixture.assert_no_stop(&mut requests);

    proof.0.notify_one();
    assert_eq!(
        fixture.send(FORCE, StatusCode::OK).await["status"],
        "restarting"
    );
    assert!(requests.try_recv().is_some());
}

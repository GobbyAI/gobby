use std::sync::Arc;
use std::task::Poll;

use axum::body::{Body, to_bytes};
use axum::http::header::AUTHORIZATION;
use axum::http::{Response, StatusCode};
use futures_util::future::BoxFuture;
use tokio::sync::{Barrier, Notify};

use super::*;
use crate::admin_lifecycle::ports::{
    AdminLifecyclePorts, BlockerCounts, Blockers, GuardRefusal, HandoffGuard, HandoffGuardPort,
    PortUnavailable,
};
use crate::admin_lifecycle::tests::marker_oracle::{marker_pair, marker_values};
use crate::admin_lifecycle::tests::support::{
    Script, context_with_backend, key, native_door, peer, ports, request, state,
};
use crate::admin_lifecycle::{LEASE_HANDOFF_PATH, RESTART_PATH, SHUTDOWN_PATH};
use crate::front_door::FrontDoor;
use crate::front_door::registry::FAMILIES;
use crate::front_door::worker_admission::{AdmissionHandle, AdmissionWriter};
use crate::lifecycle::shutdown_intent::ExitReadHold;
use crate::lifecycle::stop::control::BeginError;

#[path = "guard_hub.rs"]
mod guard_hub;
#[path = "guard_release.rs"]
mod guard_release;
#[path = "signed_admission.rs"]
mod signed_admission;

struct AdminRun {
    home: tempfile::TempDir,
    supervisor: BackendSupervisor,
    admission: AdmissionHandle,
    door: FrontDoor,
    stop: StopControl,
    life: Lifetime,
}

impl AdminRun {
    fn new(configure: impl FnOnce(&mut AdminLifecyclePorts)) -> Self {
        Self::with_worker(json!({"periodic_groups": [FREE_A, FREE_B]}), configure)
    }

    fn with_worker(script: Value, configure: impl FnOnce(&mut AdminLifecyclePorts)) -> Self {
        let home = tempfile::tempdir().expect("test home");
        let (writer, admission) = AdmissionWriter::new();
        let driver = Arc::try_unwrap(recovery_driver(Vec::new()))
            .ok()
            .expect("fresh recovery driver")
            .with_admission(writer);
        let mut config = stop_config(home.path(), &script);
        config.command[1] = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/admin_restart_worker.py")
            .into_os_string();
        let probe = LeaseProbe::new(free_groups());
        let supervisor =
            BackendSupervisor::with_runner(None, claim(home.path()), config, RunnerMode::Rust)
                .with_periodic(probe.builder(), HUB)
                .with_recovery(Arc::new(driver));
        let stop = supervisor.stop_control();
        let mut lifecycle_ports = ports(Arc::new(Script::default()), stop.clone());
        configure(&mut lifecycle_ports);
        let mut state = state(
            peer(),
            context_with_backend(
                home.path(),
                RunnerMode::Rust,
                Some(lifecycle_ports),
                Some(supervisor.subscribe()),
            ),
        );
        state.admission = Some(admission.clone());
        let door = native_door(state, FAMILIES);
        Self {
            home,
            supervisor,
            admission,
            door,
            stop,
            life: Lifetime::new(),
        }
    }
}

async fn send(door: &FrontDoor, path: &str) -> Response<Body> {
    door.handle(
        request(path)
            .header(AUTHORIZATION, format!("Bearer {}", key()))
            .body(Body::empty())
            .unwrap(),
        peer(),
        false,
    )
    .await
}

async fn response_code(response: Response<Body>) -> Option<String> {
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice::<Value>(&body).ok()?["code"]
        .as_str()
        .map(str::to_owned)
}

struct PausedHandoff {
    entered: Notify,
    release: Notify,
}

impl HandoffGuardPort for PausedHandoff {
    fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        let fixture = Script::default();
        let machine_id = machine_id.to_owned();
        Box::pin(async move {
            self.entered.notify_one();
            self.release.notified().await;
            fixture.try_guard(&machine_id).await
        })
    }
}

async fn signal_race(signal_first: bool) {
    let pause = Arc::new(PausedHandoff {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let AdminRun {
        home,
        mut supervisor,
        admission,
        door,
        stop,
        life,
    } = AdminRun::new(|ports| ports.handoff = pause.clone());
    let ops = supervisor.worker_ops();
    let status = supervisor.subscribe();
    let lines = logs();
    let since = std::time::Instant::now();
    let http_t0 = std::sync::OnceLock::new();
    let (exit, observed) = life
        .run(&mut supervisor, async {
            if let Err(state) =
                serving_generation(&life, home.path(), 1, &status, &admission, &ops, None).await
            {
                return Err(format!("generation 1 did not open {state}"));
            }
            let mut http = Box::pin(send(&door, RESTART_PATH));
            if futures_util::poll!(http.as_mut()).is_ready() {
                return Err("HTTP restart did not wait at handoff preflight".to_owned());
            }
            tokio::time::timeout(SPAWN_WAIT, pause.entered.notified())
                .await
                .map_err(|_| "HTTP restart did not enter handoff preflight".to_owned())?;
            if signal_first {
                life.signal();
                if !life
                    .wait(SPAWN_WAIT, || sigterm_of(home.path(), 1).is_some())
                    .await
                {
                    return Err("supervisor did not signal the first worker".to_owned());
                }
                pause.release.notify_one();
                let response = http.await;
                let status = response.status();
                let code = response_code(response).await;
                if status != StatusCode::SERVICE_UNAVAILABLE
                    || code.as_deref() != Some("shutdown_in_progress")
                {
                    return Err(format!("signal winner: HTTP replied {status}, {code:?}"));
                }
                return Ok(());
            }
            pause.release.notify_one();
            let response = http.await;
            if response.status() != StatusCode::OK {
                return Err(format!("HTTP winner: replied {}", response.status()));
            }
            let Some(budget) = *stop.exit_intent().borrow() else {
                return Err("HTTP restart answered before committing its stop".to_owned());
            };
            if !stop.in_progress() {
                return Err("HTTP restart answered without its reservation".to_owned());
            }
            http_t0.get_or_init(|| budget.t0);
            // serve.rs ends the front door on SIGTERM and then latches this watch.
            // The concurrent signal loses the reservation, while the process still exits.
            life.signal();
            if !life
                .wait(SPAWN_WAIT, || sigterm_of(home.path(), 1).is_some())
                .await
            {
                return Err("HTTP winner did not reach its worker drain".to_owned());
            }
            let markers = marker_values(home.path()).await;
            if markers != marker_pair("http_restart", "restart", false, None) {
                return Err(format!("HTTP winner wrote unexpected markers: {markers}"));
            }
            Ok(())
        })
        .await;
    assert!(observed.is_ok(), "{observed:?}");
    assert_eq!(exit.unwrap(), SupervisorExit::Stopped);
    assert_eq!(sigterms(home.path()).len(), 1);
    assert_eq!(
        lines
            .phases_since(since)
            .iter()
            .filter(|phase| phase.as_str() == "stop phase admission_closed")
            .count(),
        1,
        "one committed stop closed admission"
    );
    if signal_first {
        assert_eq!(marker_values(home.path()).await, json!([null, null]));
        assert!(matches!(
            stop.begin(Instant::now()),
            Err(BeginError::StopBusy)
        ));
    } else {
        assert_eq!(lines.phases_since(since), STOPPED_PHASES);
        // stop.rs::stop_end's committed Restart arm finishes the generation and returns
        // Respawn. The latched signal then reserves its own markerless stop between workers
        // (monitor.rs::signal_without_worker), so the reservation at exit is a fresh one.
        let last = stop.exit_intent().borrow().map(|budget| budget.t0);
        assert!(
            stop.in_progress(),
            "the signal's stop holds the reservation"
        );
        assert!(
            last.is_some() && last != http_t0.get().copied(),
            "W5 chose the restart's Respawn outcome"
        );
        assert!(!admission.is_open());
        assert!(ops.current().is_none());
        assert!(
            records(home.path())
                .iter()
                .all(|record| record["spawn"] != 2)
        );
        assert_eq!(
            marker_values(home.path()).await,
            marker_pair("http_restart", "restart", false, None)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_stop_racing_signal_reserves_once() {
    signal_race(true).await;
    signal_race(false).await;
}

struct ParallelPreflight(Barrier);

impl HandoffGuardPort for ParallelPreflight {
    fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        let machine_id = machine_id.to_owned();
        Box::pin(async move {
            self.0.wait().await;
            Script::default().try_guard(&machine_id).await
        })
    }
}

impl BlockerCounts for ParallelPreflight {
    fn counts(&self, machine_id: &str) -> BoxFuture<'_, Result<Blockers, PortUnavailable>> {
        let machine_id = machine_id.to_owned();
        Box::pin(async move {
            self.0.wait().await;
            Script::default().counts(&machine_id).await
        })
    }
}

struct HttpStopCase {
    path: &'static str,
    marker: Value,
    exit: Option<SupervisorExit>,
}

struct ParkedMarkerRead {
    held: watch::Sender<bool>,
    parked: Arc<Notify>,
}

impl ParkedMarkerRead {
    fn install(supervisor: &mut BackendSupervisor) -> Self {
        let (held, receiver) = watch::channel(true);
        let parked = Arc::new(Notify::new());
        supervisor.hold_exit_reads(ExitReadHold {
            held: receiver,
            parked: parked.clone(),
        });
        Self { held, parked }
    }

    async fn check(self, home: &Path, expected: &Value) -> Result<(), String> {
        tokio::time::timeout(SPAWN_WAIT, self.parked.notified())
            .await
            .map_err(|_| "committed stop did not reach the W5 marker read".to_owned())?;
        let markers = marker_values(home).await;
        if markers != *expected {
            return Err(format!("unexpected markers before W5: {markers}"));
        }
        // W5 is parked after the worker's exit. The worker recorded both
        // files at SIGTERM, so a marker published after SIGTERM cannot pass.
        let signal = sigterm_of(home, 1).ok_or("worker did not record SIGTERM")?;
        let at_sigterm = &signal["marker"];
        let actual = json!([
            at_sigterm["source"],
            at_sigterm["intent"],
            at_sigterm["drain_terminals"],
            at_sigterm["restart_scope"],
            at_sigterm["stale"],
        ]);
        let expected_at_sigterm = &expected[0].as_array().unwrap()[..5];
        if actual != json!(expected_at_sigterm)
            || !at_sigterm["active_sha"].is_string()
            || at_sigterm["active_sha"] != at_sigterm["source_sha"]
        {
            return Err(format!("unexpected marker at worker SIGTERM: {at_sigterm}"));
        }
        self.held.send_replace(false);
        Ok(())
    }
}

async fn assert_markers_after_w5(home: &Path, mut expected: Value) {
    if expected[0][1] == "stop" {
        expected[0] = Value::Null;
    }
    assert_eq!(marker_values(home).await, expected);
}

async fn race_http(first: HttpStopCase, second: HttpStopCase) {
    let preflight = Arc::new(ParallelPreflight(Barrier::new(3)));
    let AdminRun {
        home,
        mut supervisor,
        admission,
        door,
        stop,
        life,
    } = AdminRun::new(|ports| {
        ports.handoff = preflight.clone();
        ports.blockers = preflight.clone();
    });
    let parked = ParkedMarkerRead::install(&mut supervisor);
    let ops = supervisor.worker_ops();
    let status = supervisor.subscribe();
    let lines = logs();
    let since = std::time::Instant::now();
    let (exit, observed) = life
        .run(&mut supervisor, async {
            let (pid, _) =
                serving_generation(&life, home.path(), 1, &status, &admission, &ops, None)
                    .await
                    .map_err(|state| format!("generation 1 did not open {state}"))?;
            let mut a = Box::pin(send(&door, first.path));
            let mut b = Box::pin(send(&door, second.path));
            if let Poll::Ready(response) = futures_util::poll!(a.as_mut()) {
                return Err(format!(
                    "{} answered {} before preflight",
                    first.path,
                    response.status()
                ));
            }
            if let Poll::Ready(response) = futures_util::poll!(b.as_mut()) {
                return Err(format!(
                    "{} answered {} before preflight",
                    second.path,
                    response.status()
                ));
            }
            let (a, b, _) =
                tokio::time::timeout(SPAWN_WAIT, async { tokio::join!(a, b, preflight.0.wait()) })
                    .await
                    .map_err(|_| "concurrent stops did not complete preflight".to_owned())?;
            let (success, rejected, winner) = if a.status() == StatusCode::OK {
                (a, b, first)
            } else {
                (b, a, second)
            };
            let accepted_status = success.status();
            let rejected_status = rejected.status();
            let code = response_code(rejected).await;
            if accepted_status != StatusCode::OK
                || rejected_status != StatusCode::SERVICE_UNAVAILABLE
                || code.as_deref() != Some("shutdown_in_progress")
            {
                return Err(format!(
                    "overlap replied {accepted_status} and {rejected_status} {code:?}"
                ));
            }
            if stop.exit_intent().borrow().is_none()
                || !matches!(stop.begin(Instant::now()), Err(BeginError::StopBusy))
            {
                return Err(
                    "winning HTTP request answered without a committed reservation".to_owned(),
                );
            }
            parked.check(home.path(), &winner.marker).await?;
            if winner.exit.is_none() {
                if let Err(state) =
                    serving_generation(&life, home.path(), 2, &status, &admission, &ops, Some(pid))
                        .await
                {
                    return Err(format!("restart winner did not open a successor {state}"));
                }
            } else if !life.wait(SPAWN_WAIT, || life.exited()).await {
                return Err("stop winner did not end the lifetime".to_owned());
            }
            if lines
                .phases_since(since)
                .iter()
                .filter(|phase| phase.as_str() == "stop phase admission_closed")
                .count()
                != 1
            {
                return Err("overlapping HTTP requests committed more than one stop".to_owned());
            }
            Ok(winner)
        })
        .await;
    let winner = observed.unwrap_or_else(|error| panic!("{error}"));
    let exit = exit.unwrap();
    if let Some(expected) = winner.exit {
        assert_eq!(exit, expected);
    }
    assert_markers_after_w5(home.path(), winner.marker).await;
    assert_eq!(
        sigterms(home.path())
            .iter()
            .filter(|signal| signal["spawn"] == 1)
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_restart_and_shutdown_with_different_flags_write_only_the_winner() {
    race_http(
        HttpStopCase {
            path: "/api/admin/restart?terminals=true",
            marker: marker_pair("http_restart", "restart", true, None),
            exit: None,
        },
        HttpStopCase {
            path: "/api/admin/shutdown?restart_supervisor=true",
            marker: marker_pair("http_shutdown", "restart", false, Some("supervisor")),
            exit: Some(SupervisorExit::Stopped),
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_shutdown_terminals_and_lease_handoff_write_only_the_winner() {
    race_http(
        HttpStopCase {
            path: "/api/admin/shutdown?terminals=true",
            marker: marker_pair("http_shutdown", "stop", true, None),
            exit: Some(SupervisorExit::StopTerminals),
        },
        HttpStopCase {
            path: LEASE_HANDOFF_PATH,
            marker: marker_pair("lease_handoff", "stop", false, None),
            exit: Some(SupervisorExit::Stopped),
        },
    )
    .await;
}

async fn stopping_http_case(
    path: &str,
    before: impl FnOnce(&Path),
    expected: Value,
    marker: Value,
) {
    let AdminRun {
        home,
        mut supervisor,
        admission,
        door,
        life,
        ..
    } = AdminRun::new(|_| {});
    let parked = ParkedMarkerRead::install(&mut supervisor);
    let ops = supervisor.worker_ops();
    let status = supervisor.subscribe();
    let (exit, observed) = life
        .run(&mut supervisor, async {
            if let Err(state) =
                serving_generation(&life, home.path(), 1, &status, &admission, &ops, None).await
            {
                return Err(format!("generation 1 did not open {state}"));
            }
            before(home.path());
            let response = send(&door, path).await;
            if response.status() != StatusCode::OK {
                return Err(format!("{path}: HTTP {}", response.status()));
            }
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let response = serde_json::from_slice::<Value>(&bytes).unwrap();
            parked.check(home.path(), &marker).await?;
            if !life.wait(SPAWN_WAIT, || life.exited()).await {
                return Err("committed stop did not end the lifetime".to_owned());
            }
            Ok(response)
        })
        .await;
    let response = observed.unwrap_or_else(|error| panic!("{error}"));
    let response_obj = response.as_object().unwrap();
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(response_obj.get(key), Some(value));
    }
    assert_eq!(exit.unwrap(), SupervisorExit::Stopped);
    assert_markers_after_w5(home.path(), marker).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_handoff_accepted_writes_marker_at_w1_and_stops() {
    stopping_http_case(
        LEASE_HANDOFF_PATH,
        |home| assert_eq!(marker_files(home), [None, None]),
        json!({"handoff": "accepted"}),
        marker_pair("lease_handoff", "stop", false, None),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_supervisor_writes_restart_marker_with_stop_intent() {
    stopping_http_case(
        "/api/admin/shutdown?restart_supervisor=true",
        |home| assert_eq!(marker_files(home), [None, None]),
        json!({"status": "shutting_down"}),
        marker_pair("http_shutdown", "restart", false, Some("supervisor")),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_stop_overwrites_cli_marker() {
    stopping_http_case(
        SHUTDOWN_PATH,
        |home| {
            python_write(
                home,
                "cli_fixture",
                "restart",
                &json!({"drain_terminals": true}),
            )
        },
        json!({"status": "shutting_down"}),
        marker_pair("http_shutdown", "stop", false, None),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_write_then_signal_during_http_stop_is_last_writer() {
    let AdminRun {
        home,
        mut supervisor,
        admission,
        door,
        life,
        ..
    } = AdminRun::with_worker(
        json!({"periodic_groups": [FREE_A, FREE_B], "on_sigterm": {"exit_after_ms": 1500}}),
        |_| {},
    );
    let ops = supervisor.worker_ops();
    let status = supervisor.subscribe();
    let (exit, observed) = life
        .run(&mut supervisor, async {
            if let Err(state) =
                serving_generation(&life, home.path(), 1, &status, &admission, &ops, None).await
            {
                return Err(format!("generation 1 did not open {state}"));
            }
            let response = send(&door, SHUTDOWN_PATH).await;
            if response.status() != StatusCode::OK {
                return Err(format!("shutdown replied {}", response.status()));
            }
            if !life
                .wait(SPAWN_WAIT, || sigterm_of(home.path(), 1).is_some())
                .await
            {
                return Err("committed HTTP stop did not signal the worker".to_owned());
            }
            python_write(
                home.path(),
                "cli_fixture",
                "restart",
                &json!({"drain_terminals": true}),
            );
            life.signal();
            if !life.wait(SPAWN_WAIT, || life.exited()).await {
                return Err("committed HTTP stop did not end the lifetime".to_owned());
            }
            Ok(())
        })
        .await;
    assert!(observed.is_ok(), "{observed:?}");
    assert_eq!(exit.unwrap(), SupervisorExit::Stopped);
    assert_eq!(
        marker_values(home.path()).await,
        marker_pair("cli_fixture", "restart", true, None)
    );
    assert_eq!(sigterms(home.path()).len(), 1);
}

use axum::body::Body;
use axum::http::StatusCode;
use gobby_daemon::lifecycle::stop::control::StopIntent;

use super::marker_oracle::{marker_pair, marker_values};
use super::restart::{Restart, key_request, typed_unavailable};
use super::seat::seat_bearer;
use super::support::{Failure, Script, join_w1_writer, peer, request, write_w1_marker};
use super::{LEASE_HANDOFF_PATH, RESTART_PATH, RESTART_SUPERVISOR, response_json};

const FORCE_SHUTDOWN: &str = "/api/admin/shutdown?force=true";

#[tokio::test]
async fn failed_blocker_read_answers_typed_503_never_zero() {
    let (fixture, mut requests) = Restart::new(Script {
        blockers: Err(Failure::Unreachable),
        ..Script::default()
    });
    let response = fixture
        .send(LEASE_HANDOFF_PATH, StatusCode::SERVICE_UNAVAILABLE)
        .await;
    assert_eq!(response, typed_unavailable());
    fixture.assert_no_stop(&mut requests);
}

#[tokio::test]
async fn request_during_running_stop_answers_shutdown_in_progress_and_keeps_intent() {
    let (fixture, mut requests) = Restart::new(Script::default());
    assert_eq!(
        fixture.send(RESTART_SUPERVISOR, StatusCode::OK).await["status"],
        "shutting_down"
    );
    let winner = requests.try_recv().expect("supervisor stop committed");
    let losing = fixture
        .door
        .handle(key_request(RESTART_PATH), peer(), false)
        .await;
    assert_eq!(losing.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response_json(losing).await["code"], "shutdown_in_progress");
    assert!(requests.try_recv().is_none());
    assert_eq!(winner.request.intent, StopIntent::Stop);
    write_w1_marker(fixture.home.path(), &fixture.stop, winner).await;
    assert_eq!(
        marker_values(fixture.home.path()).await,
        marker_pair("http_shutdown", "restart", false, Some("supervisor"))
    );
}

#[tokio::test]
async fn holder_bearer_restart_supervisor_commits_stop_through_port() {
    let (fixture, mut requests) = Restart::new(Script::default());
    let request = seat_bearer(request(RESTART_SUPERVISOR))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        fixture.check(request, StatusCode::OK).await["status"],
        "shutting_down"
    );
    let committed = requests.try_recv().expect("supervisor shutdown committed");
    assert_eq!(committed.request.intent, StopIntent::Stop);
    assert_eq!(committed.request.source, "http_shutdown");
    assert!(!committed.request.drain_terminals);
}

#[tokio::test]
async fn dropped_shutdown_request_after_commit_still_stops() {
    let (fixture, mut requests) = Restart::new(Script::default());
    let mut http = Box::pin(
        fixture
            .door
            .handle(key_request(FORCE_SHUTDOWN), peer(), false),
    );
    let response = http.as_mut().await;
    drop(http);
    let status = response.status();
    drop(response);
    assert_eq!(status, StatusCode::OK);
    let committed = requests.try_recv().expect("shutdown committed");
    assert_eq!(committed.request.intent, StopIntent::Stop);
    write_w1_marker(fixture.home.path(), &fixture.stop, committed).await;
    assert_eq!(
        marker_values(fixture.home.path()).await,
        marker_pair("http_shutdown", "stop", false, None)
    );
}

#[tokio::test]
async fn forced_shutdown_needs_no_worker_op() {
    let (fixture, mut requests) = Restart::new(Script {
        protected: Err(Failure::Unreachable),
        proof: Err(Failure::Unreachable),
        blocked_handoff: Some("fixture handoff".into()),
        blockers: Err(Failure::Unreachable),
        ..Script::default()
    });
    assert_eq!(
        fixture.send(FORCE_SHUTDOWN, StatusCode::OK).await["status"],
        "shutting_down"
    );
    fixture.assert_preflight_calls([0, 0, 0]);
    assert_eq!(
        requests.try_recv().unwrap().request.intent,
        StopIntent::Stop
    );
}

#[tokio::test]
async fn losing_request_writes_no_marker() {
    let (fixture, mut requests) = Restart::new(Script::default());
    assert_eq!(
        fixture.send(RESTART_SUPERVISOR, StatusCode::OK).await["status"],
        "shutting_down"
    );
    let winner = requests.try_recv().expect("stop committed");
    write_w1_marker(fixture.home.path(), &fixture.stop, winner).await;
    let losing = fixture
        .door
        .handle(
            key_request("/api/admin/restart?terminals=true"),
            peer(),
            false,
        )
        .await;
    assert_eq!(losing.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response_json(losing).await["code"], "shutdown_in_progress");
    assert!(requests.try_recv().is_none());
    assert_eq!(
        marker_values(fixture.home.path()).await,
        marker_pair("http_shutdown", "restart", false, Some("supervisor"))
    );
}

/// The stop budget bounds the supervisor's own W1 write, which treats a miss as handled. A
/// marker the test writes on the blocking pool lands however long the disk takes to flush it.
#[tokio::test]
async fn a_w1_marker_write_slower_than_its_stop_budget_still_lands() {
    use gobby_daemon::lifecycle::shutdown_intent::Published;
    use gobby_daemon::lifecycle::stop::budget::MARKER_IO;

    let writer = tokio::task::spawn_blocking(|| {
        std::thread::sleep(MARKER_IO * 2);
        Ok(Published::Renamed)
    });
    join_w1_writer(writer).await;
}

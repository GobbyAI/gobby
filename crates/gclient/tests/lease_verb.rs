//! `gobby lease`.

use serde_json::{json, Value};

use crate::config_verb::{assert_exit, text, OperatorProgram};
use crate::mock_daemon::MockDaemon;

const OPERATOR: &str = "lease-fixture-operator";
const STATUS: &str = "/api/admin/lease/status";
const PROMOTE: &str = "/api/admin/lease/promote";
const RECOVER: &str = "/api/admin/lease/recover";

#[tokio::test]
async fn status_answers_on_a_standby() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    for mode in ["active", "standby"] {
        let status = json!({
            "mode": mode, "held": true, "owner_pid": 42,
            "owner_application_name": "fixture-owner", "heartbeat_age_seconds": 1.25
        });
        daemon.enqueue("GET", STATUS, 200, status.clone());
        let output = program
            .run(daemon.url(), Some(OPERATOR), &["lease", "status", "--json"])
            .await;
        assert_exit(&output, 0);
        let value: Value = serde_json::from_slice(&output.stdout).expect("lease JSON");
        assert_eq!(value, status);
    }
    let requests = daemon.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, STATUS);
        assert!(
            request.authorization.as_deref() == Some("Bearer lease-fixture-operator"),
            "synthetic authorization missing"
        );
    }
}

#[tokio::test]
async fn recover_needs_confirmation() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    let output = program
        .run(
            daemon.url(),
            None,
            &["lease", "recover", "--stale-after", "45"],
        )
        .await;
    assert_exit(&output, 2);
    assert!(text(&output.stderr).contains("--yes"));
    assert!(
        daemon.requests().is_empty(),
        "unconfirmed recovery must send nothing"
    );
    let output = program
        .run("invalid-daemon-url", None, &["lease", "recover"])
        .await;
    assert_exit(&output, 2);
    assert!(text(&output.stderr).contains("--yes"));

    daemon.enqueue(
        "POST",
        RECOVER,
        200,
        json!({"promoting": true, "recovered": true}),
    );
    let output = program
        .run(
            daemon.url(),
            Some(OPERATOR),
            &["lease", "recover", "--stale-after", "45", "--yes", "--json"],
        )
        .await;
    assert_exit(&output, 0);
    let value: Value = serde_json::from_slice(&output.stdout).expect("recovery JSON");
    assert_eq!(value, json!({"promoting": true, "recovered": true}));
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].target,
        format!("{RECOVER}?stale_after_seconds=45")
    );
    assert_eq!(requests[0].body, None);
}

#[tokio::test]
async fn lease_usage_sends_no_request() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    for args in [
        &["lease", "handoff"][..],
        &["lease", "status", "--yes"],
        &["lease", "recover", "--yes", "--stale-after", "NaN"],
        &["lease", "recover", "--yes", "--stale-after", "0"],
        &["lease", "recover", "--yes", "--stale-after", "86401"],
    ] {
        let output = program.run(daemon.url(), Some(OPERATOR), args).await;
        assert_exit(&output, 2);
    }
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn promote_uses_the_lease_admin_route() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    daemon.enqueue("POST", PROMOTE, 200, json!({"promoting": true}));
    let output = program
        .run(daemon.url(), Some(OPERATOR), &["lease", "promote"])
        .await;
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("promoting"));
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, PROMOTE);
    assert_eq!(requests[0].body, None);
}

#[tokio::test]
async fn promoting_an_active_daemon_reports_its_existing_state() {
    let program = OperatorProgram::new();
    let daemon = MockDaemon::start(OPERATOR).await;
    daemon.enqueue(
        "POST",
        PROMOTE,
        200,
        json!({"promoting": false, "mode": "active"}),
    );
    let output = program
        .run(daemon.url(), Some(OPERATOR), &["lease", "promote"])
        .await;
    assert_exit(&output, 0);
    assert!(text(&output.stdout).contains("already active"));
    assert_eq!(daemon.requests().len(), 1);
}

#[tokio::test]
async fn lease_mutation_refusals_report_the_daemon_reason_once() {
    let program = OperatorProgram::new();
    for (args, path, body, reason) in [
        (
            &["lease", "promote"][..],
            PROMOTE,
            json!({"detail": {"message": "active-daemon lease is held", "owner_pid": 42}}),
            "active-daemon lease is held",
        ),
        (
            &["lease", "recover", "--yes"][..],
            RECOVER,
            json!({"detail": "lease owner is already active"}),
            "lease owner is already active",
        ),
    ] {
        let daemon = MockDaemon::start(OPERATOR).await;
        daemon.enqueue("POST", path, 409, body);
        let output = program.run(daemon.url(), Some(OPERATOR), args).await;
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        assert!(text(&output.stderr).contains(reason));
        let requests = daemon.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
    }
}

#[tokio::test]
async fn incomplete_lease_acknowledgements_are_never_retried() {
    let program = OperatorProgram::new();
    for (verb, route, reply) in [
        ("promote", PROMOTE, json!({})),
        ("promote", PROMOTE, json!({"promoting": false})),
        ("recover", RECOVER, json!({"promoting": true})),
        ("recover", RECOVER, json!({"recovered": true})),
    ] {
        for flags in [&[][..], &["--json"][..]] {
            let daemon = MockDaemon::start(OPERATOR).await;
            daemon.enqueue("POST", route, 200, reply.clone());
            let mut args = vec!["lease", verb];
            if verb == "recover" {
                args.push("--yes");
            }
            args.extend(flags);
            let output = program.run(daemon.url(), Some(OPERATOR), &args).await;
            assert_exit(&output, 1);
            assert!(output.stdout.is_empty());
            assert!(text(&output.stderr).contains("outcome unknown"));
            let requests = daemon.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "POST");
            assert_eq!(requests[0].target, route);
        }
    }
}

#[tokio::test]
async fn lost_lease_mutation_answers_are_never_retried() {
    let program = OperatorProgram::new();
    let promote = MockDaemon::start(OPERATOR).await;
    let recover = MockDaemon::start(OPERATOR).await;
    let _promote_reply = promote.enqueue_held("POST", PROMOTE, 200, json!({"promoting": true}));
    let _recover_reply = recover.enqueue_held("POST", RECOVER, 200, json!({"recovered": true}));

    let (promotion, recovery) = tokio::join!(
        program.run(promote.url(), Some(OPERATOR), &["lease", "promote"]),
        program.run(
            recover.url(),
            Some(OPERATOR),
            &["lease", "recover", "--yes"]
        ),
    );
    for (output, daemon) in [(promotion, &promote), (recovery, &recover)] {
        assert_exit(&output, 1);
        assert!(output.stdout.is_empty());
        assert!(text(&output.stderr).contains("outcome unknown"));
        assert_eq!(daemon.requests().len(), 1);
    }
}

#[tokio::test]
async fn an_agent_token_exits_three() {
    const AGENT: &str = "fixture-agent";
    let program = OperatorProgram::new();
    for (args, method, path) in [
        (&["lease", "status"][..], "GET", STATUS),
        (&["lease", "promote"][..], "POST", PROMOTE),
        (&["lease", "recover", "--yes"][..], "POST", RECOVER),
        (
            &["config", "get", "code_index.limit"][..],
            "GET",
            "/api/config/values",
        ),
        (
            &["config", "set", "code_index.limit", "20"][..],
            "GET",
            "/api/config/values",
        ),
    ] {
        let daemon = MockDaemon::start(AGENT).await;
        daemon.enqueue(
            method,
            path,
            401,
            json!({"error": "Request rejected", "code": "route_not_permitted"}),
        );
        let output = program.run(daemon.url(), Some(AGENT), args).await;
        assert_exit(&output, 3);
        assert!(text(&output.stderr).contains("route_not_permitted: Request rejected"));
        let requests = daemon.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, method);
        assert_eq!(requests[0].target.split('?').next(), Some(path));
        assert!(
            requests[0].authorization.as_deref() == Some("Bearer fixture-agent"),
            "synthetic authorization missing"
        );
    }
}

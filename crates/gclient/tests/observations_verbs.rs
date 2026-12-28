//! Observations command parity through the public operator entry point.

#[path = "support/cli_golden.rs"]
mod cli_golden;

use self::cli_golden::CliGolden;
use crate::config_verb::{assert_exit, text, OperatorProgram};
use crate::mock_daemon::MockDaemon;
use serde_json::json;
use std::process::Output;

const ROUTE: &str = "/api/observations/unmodeled";
const TOKEN: &str = "observations-fixture-operator";
const COUNT_SEMANTICS: &str = "retention-window distinct transcript occurrences; hourly last-seen display/sort precision with matching pruning grace";
const FIRST_SEEN: &str = "2026-01-01T00:00:00+00:00";
const LAST_SEEN: &str = "2026-01-01T00:00:01+00:00";

async fn invoke(daemon: &MockDaemon, args: &[&str]) -> Output {
    OperatorProgram::new()
        .run(daemon.url(), Some(TOKEN), args)
        .await
}

async fn replay(daemon: &MockDaemon, name: &str) {
    let golden = CliGolden::load(name).expect("recorded observations case");
    assert!(golden.invocation.cwd.is_none());
    assert!(golden.invocation.stdin.is_none());
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    let output = invoke(daemon, &args).await;
    let stdout = text(&output.stdout)
        .replace(FIRST_SEEN, "@ts:1@")
        .replace(LAST_SEEN, "@ts:2@");
    golden.assert_output(
        output.status.code().expect("command exit code"),
        &stdout,
        text(&output.stderr),
    );
}

#[tokio::test]
async fn group_help_matches_recording_without_a_request() {
    let daemon = MockDaemon::start(TOKEN).await;
    replay(&daemon, "cli_v4_observations_help").await;
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn unknown_subcommand_matches_recording_without_a_request() {
    let daemon = MockDaemon::start(TOKEN).await;
    replay(&daemon, "cli_v4_observations_unknown_subcommand").await;
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn unknown_list_option_matches_recording_without_a_request() {
    let daemon = MockDaemon::start(TOKEN).await;
    replay(&daemon, "cli_v4_observations_list_unknown_option").await;
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn seeded_list_matches_recorded_json_and_sends_source() {
    let daemon = MockDaemon::start(TOKEN).await;
    // The loopback reply represents the row seeded by cli_v4_observations.sql.
    daemon.enqueue(
        "GET",
        ROUTE,
        200,
        json!({
            "observations": [{
                "source": "synthetic-orchard", "kind": "event", "name": "tree-observed",
                "server_name": "", "tool_type": "", "count": 2,
                "first_seen_at": FIRST_SEEN, "last_seen_at": LAST_SEEN,
                "example_session_id": null, "sample_keys": ["tree"],
                "sample_hash": "synthetic-sample"
            }],
            "count_semantics": COUNT_SEMANTICS
        }),
    );

    replay(&daemon, "cli_v4_observations_list_seeded").await;

    let requests = daemon.requests();
    let [request] = requests.as_slice() else {
        panic!("expected one request: {requests:?}");
    };
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.authorization.as_deref(),
        Some("Bearer observations-fixture-operator")
    );
    let url = reqwest::Url::parse(&format!("http://localhost{}", request.target)).unwrap();
    assert_eq!(url.path(), ROUTE);
    assert_eq!(
        url.query_pairs()
            .find(|(key, _)| key == "source")
            .unwrap()
            .1,
        "synthetic-orchard"
    );
}

#[tokio::test]
async fn list_encodes_filters_and_formats_an_empty_result() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "GET",
        ROUTE,
        200,
        json!({"count_semantics": COUNT_SEMANTICS, "observations": []}),
    );
    let output = invoke(
        &daemon,
        &[
            "observations",
            "list",
            "--source",
            "a & b",
            "--kind",
            "a/b",
            "--limit",
            "500",
        ],
    )
    .await;
    assert_exit(&output, 0);
    assert_eq!(
        text(&output.stdout),
        format!("Count semantics: {COUNT_SEMANTICS}\nNo unmodeled observations found.\n")
    );
    assert!(output.stderr.is_empty());
    let requests = daemon.requests();
    let [request] = requests.as_slice() else {
        panic!("expected one request: {requests:?}");
    };
    let url = reqwest::Url::parse(&format!("http://localhost{}", request.target)).unwrap();
    let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(url.path(), ROUTE);
    assert_eq!(query.get("source").map(String::as_str), Some("a & b"));
    assert_eq!(query.get("kind").map(String::as_str), Some("a/b"));
    assert_eq!(query.get("limit").map(String::as_str), Some("500"));
}

#[tokio::test]
async fn invalid_limit_is_rejected_without_a_request() {
    let daemon = MockDaemon::start(TOKEN).await;
    let output = invoke(&daemon, &["observations", "list", "--limit", "501"]).await;
    assert_exit(&output, 2);
    assert!(text(&output.stderr).contains("Invalid value for '--limit'"));
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn list_omits_backend_error_body() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "GET",
        ROUTE,
        500,
        json!({"detail": "synthetic backend marker"}),
    );
    let output = invoke(&daemon, &["observations", "list", "--json"]).await;
    assert_exit(&output, 1);
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("HTTP 500"));
    assert!(!text(&output.stderr).contains("synthetic backend marker"));
    assert_eq!(daemon.requests().len(), 1);
}

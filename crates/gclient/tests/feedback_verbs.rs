//! Feedback read parity through the public operator entry point.

use crate::config_verb::{text, OperatorProgram};
use crate::mock_daemon::MockDaemon;
use crate::sessions_verbs::cli_golden::CliGolden;
use serde_json::{json, Value};

const TOKEN: &str = "feedback-fixture-operator";
const RUN: &str = "b4440000-0000-4000-8000-000000000004";
const CREATED: &str = "2026-01-01T00:00:00Z";
const COMPLETED: &str = "2026-01-01T00:00:01Z";
const NEXT: &str = "2026-01-01T09:00:00Z";
const PAGE: &[(&str, &str)] = &[("offset", "0"), ("limit", "50")];

// The synthetic run seeded by tests/contracts/v3/seeds/cli_v4_feedback.sql.
fn seeded_run() -> Value {
    json!({
        "id": RUN,
        "status": "completed",
        "dry_run": true,
        "window_start": null,
        "window_end": null,
        "rows_considered": 1,
        "findings": {},
        "actions": {},
        "digest_md": "# Synthetic orchard feedback",
        "error": null,
        "created_at": CREATED,
        "completed_at": COMPLETED,
    })
}

async fn replay(daemon: &MockDaemon, case: &str) {
    let golden = CliGolden::load(case).expect("recorded feedback CLI case");
    assert!(golden.invocation.cwd.is_none());
    assert!(golden.invocation.stdin.is_none());
    let args: Vec<_> = golden.invocation.argv.iter().map(String::as_str).collect();
    let output = OperatorProgram::new()
        .run(daemon.url(), Some(TOKEN), &args)
        .await;
    let stdout = text(&output.stdout)
        .replace(RUN, "@uuid:1@")
        .replace(CREATED, "@ts:1@")
        .replace(COMPLETED, "@ts:2@")
        .replace(NEXT, "@ts:3@");
    golden.assert_output(
        output.status.code().expect("command exit code"),
        &stdout,
        text(&output.stderr),
    );
}

async fn replay_request_count(case: &str) -> usize {
    let daemon = MockDaemon::start(TOKEN).await;
    replay(&daemon, case).await;
    daemon.requests().len()
}

async fn replay_read(case: &str, route: &str, query: &[(&str, &str)], payload: Value) -> String {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue("GET", route, 200, payload);
    replay(&daemon, case).await;
    let requests = daemon.requests();
    let [request] = requests.as_slice() else {
        panic!("expected one request: {requests:?}");
    };
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.authorization.as_deref(),
        Some("Bearer feedback-fixture-operator")
    );
    let url = reqwest::Url::parse(&format!("http://localhost{}", request.target)).unwrap();
    let mut actual: Vec<_> = url.query_pairs().collect();
    actual.sort();
    let mut expected = query.to_vec();
    expected.sort_unstable();
    assert_eq!(
        actual
            .iter()
            .map(|(key, value)| (key.as_ref(), value.as_ref()))
            .collect::<Vec<_>>(),
        expected
    );
    url.path().to_owned()
}

#[tokio::test]
async fn group_help_matches_recording_without_a_request() {
    assert_eq!(replay_request_count("cli_v4_feedback_help").await, 0);
}

#[tokio::test]
async fn unknown_subcommand_matches_recording_without_a_request() {
    assert_eq!(
        replay_request_count("cli_v4_feedback_unknown_subcommand").await,
        0
    );
}

#[tokio::test]
async fn digest_unknown_option_matches_recording_without_a_request() {
    assert_eq!(
        replay_request_count("cli_v4_feedback_digest_unknown_option").await,
        0
    );
}

#[tokio::test]
async fn list_unknown_option_matches_recording_without_a_request() {
    assert_eq!(
        replay_request_count("cli_v4_feedback_list_unknown_option").await,
        0
    );
}

#[tokio::test]
async fn observations_unknown_option_matches_recording_without_a_request() {
    assert_eq!(
        replay_request_count("cli_v4_feedback_observations_unknown_option_case").await,
        0
    );
}

#[tokio::test]
async fn results_unknown_option_matches_recording_without_a_request() {
    assert_eq!(
        replay_request_count("cli_v4_feedback_results_unknown_option").await,
        0
    );
}

#[tokio::test]
async fn status_unknown_option_matches_recording_without_a_request() {
    assert_eq!(
        replay_request_count("cli_v4_feedback_status_unknown_option").await,
        0
    );
}

#[tokio::test]
async fn digest_reads_the_named_run() {
    let route = format!("/api/feedback/review/{RUN}");
    let requested = replay_read(
        "cli_v4_feedback_digest_seeded",
        &route,
        &[],
        json!({"success": true, "run": seeded_run()}),
    )
    .await;
    assert_eq!(requested, route);
}

#[tokio::test]
async fn list_reads_entries_with_default_limit() {
    let requested = replay_read(
        "cli_v4_feedback_list_seeded",
        "/api/feedback/entries",
        &[("limit", "50")],
        json!({"success": true, "entries": []}),
    )
    .await;
    assert_eq!(requested, "/api/feedback/entries");
}

#[tokio::test]
async fn observations_reads_the_run_page() {
    let route = format!("/api/feedback/review/{RUN}/observations");
    let requested = replay_read(
        "cli_v4_feedback_observations_seeded",
        &route,
        PAGE,
        json!({
            "run_id": RUN, "observations": [], "total": 0,
            "next_offset": null, "historical_inputs_missing": true,
        }),
    )
    .await;
    assert_eq!(requested, route);
}

#[tokio::test]
async fn results_reads_the_run_page() {
    let route = format!("/api/feedback/review/{RUN}/results");
    let requested = replay_read(
        "cli_v4_feedback_results_seeded",
        &route,
        PAGE,
        json!({
            "run_id": RUN, "status": "completed", "error": null, "clusters": [],
            "outcomes": {"filed": [], "suppressed": [], "deferred": [], "failed": [], "retained": []},
            "review_attempts": [], "total": 0, "next_offset": null,
        }),
    ).await;
    assert_eq!(requested, route);
}

#[tokio::test]
async fn status_reads_the_backlog_run_and_schedule() {
    let requested = replay_read(
        "cli_v4_feedback_status_json",
        "/api/feedback/status",
        &[],
        json!({
            "success": true, "backlog": 0, "latest_run": seeded_run(),
            "schedule": {
                "enabled": true, "cron_expr": "0 3 * * *", "timezone": "America/Chicago",
                "next_run_at": NEXT, "last_status": null,
            },
        }),
    )
    .await;
    assert_eq!(requested, "/api/feedback/status");
}

#[tokio::test]
async fn review_options_are_handled_without_a_request() {
    assert_eq!(
        replay_request_count("cli_v4_feedback_review_unknown_option").await,
        0
    );
    let daemon = MockDaemon::start(TOKEN).await;
    let output = OperatorProgram::new()
        .run(daemon.url(), Some(TOKEN), &["feedback", "review", "--help"])
        .await;
    assert!(output.status.success(), "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert!(stdout.starts_with("Usage: gobby feedback review [OPTIONS]\n"));
    assert!(stdout.contains("--dry-run"));
    assert!(output.stderr.is_empty());
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn review_without_pending_rows_matches_the_recording() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "POST",
        "/api/feedback/review",
        200,
        json!({"status": "no_rows"}),
    );

    replay(&daemon, "cli_v4_feedback_review_no_pending").await;

    let requests = daemon.requests();
    let [request] = requests.as_slice() else {
        panic!("expected one review request: {requests:?}");
    };
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/api/feedback/review");
    assert_eq!(request.body, Some(json!({"dry_run": false})));
}

#[tokio::test]
async fn review_reports_service_refusal_without_printing_gateway_details() {
    let daemon = MockDaemon::start(TOKEN).await;
    daemon.enqueue(
        "POST",
        "/api/feedback/review",
        503,
        json!({"detail": "feedback review service is unavailable"}),
    );
    daemon.enqueue(
        "POST",
        "/api/feedback/review",
        503,
        json!({"detail": "synthetic private gateway detail"}),
    );
    let program = OperatorProgram::new();
    for diagnostic in [
        "Error: feedback review service is unavailable\n",
        "Error: daemon backend unavailable (HTTP 503)\n",
    ] {
        let output = program
            .run(daemon.url(), Some(TOKEN), &["feedback", "review"])
            .await;
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(text(&output.stderr), diagnostic);
    }
    assert_eq!(daemon.requests().len(), 2);
}

#[tokio::test]
async fn review_dry_run_reads_and_prints_the_completed_digest() {
    let daemon = MockDaemon::start(TOKEN).await;
    let digest_route = format!("/api/feedback/review/{RUN}");
    daemon.enqueue(
        "POST",
        "/api/feedback/review",
        200,
        json!({
            "status": "completed",
            "run_id": RUN,
            "rows_considered": 1,
            "tasks_filed": 0,
            "deduplicated": 0,
        }),
    );
    daemon.enqueue(
        "GET",
        &digest_route,
        200,
        json!({"success": true, "run": seeded_run()}),
    );
    let output = OperatorProgram::new()
        .run(
            daemon.url(),
            Some(TOKEN),
            &["feedback", "review", "--dry-run"],
        )
        .await;

    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(output.stderr.is_empty());
    assert_eq!(
        text(&output.stdout),
        format!(
            "Review run: {RUN}\nDry run — no tasks filed, no rows marked reviewed.\n\
             Rows considered: 1\nTasks filed: 0\nDeduplicated: 0\n\n# Synthetic orchard feedback\n"
        )
    );
    let requests = daemon.requests();
    let [post, get] = requests.as_slice() else {
        panic!("expected a review and digest request: {requests:?}");
    };
    assert_eq!(post.method, "POST");
    assert_eq!(post.target, "/api/feedback/review");
    assert_eq!(post.body, Some(json!({"dry_run": true})));
    assert_eq!(get.method, "GET");
    assert_eq!(get.target, digest_route);
    assert!(get.body.is_none());
}

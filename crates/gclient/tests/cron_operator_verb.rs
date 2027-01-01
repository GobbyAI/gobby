use serde_json::{json, Value};

use super::run;
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::OperatorClient;
use crate::mock_daemon::MockDaemon;

const MUTATION_JOB: &str = "c5a00000-0000-4000-8000-000000000002";
const MANUAL_RUN: &str = "c5a00000-0000-4000-8000-000000000003";

fn job(id: &str, name: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": null,
        "schedule_type": "interval",
        "interval_seconds": 86400,
        "timezone": "UTC",
        "action_type": "handler",
        "enabled": true,
        "is_system": true,
        "next_run_at": "2099-01-01T00:00:00+00:00",
    })
}

struct CronExchange {
    method: &'static str,
    target: String,
    status: u16,
    response: Value,
    body: Option<Value>,
}

impl CronExchange {
    fn new(method: &'static str, target: impl Into<String>, status: u16, response: Value) -> Self {
        Self {
            method,
            target: target.into(),
            status,
            response,
            body: None,
        }
    }
}

#[derive(Debug, PartialEq)]
struct CronReceipt {
    exit: i32,
    stdout: String,
    stderr: String,
    requests: Vec<CronRequest>,
}

async fn replay_operator_cron(
    case: &str,
    exchanges: &[CronExchange],
) -> (CronReceipt, CronReceipt) {
    let golden = CliGolden::load(&format!("cli_v5a_cron_{case}")).expect("recorded cron case");
    let received = run_operator_cron(&golden.invocation.argv[1..], exchanges).await;
    let (first_uuid, second_uuid) = if case == "run" {
        (MANUAL_RUN, MUTATION_JOB)
    } else {
        (MUTATION_JOB, MANUAL_RUN)
    };
    let expand = |text: &str| {
        text.replace("@uuid:1@", first_uuid)
            .replace("@uuid:2@", second_uuid)
    };
    let expected = CronReceipt {
        exit: golden.response.exit,
        stdout: expand(&golden.response.stdout),
        stderr: expand(&golden.response.stderr),
        requests: expected_requests(exchanges),
    };
    (received, expected)
}

async fn run_operator_cron(arguments: &[String], exchanges: &[CronExchange]) -> CronReceipt {
    let daemon = MockDaemon::start("operator").await;
    for exchange in exchanges {
        daemon.enqueue(
            exchange.method,
            &exchange.target,
            exchange.status,
            exchange.response.clone(),
        );
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = tempfile::tempdir().expect("isolated cwd");
    let output = run(arguments, cwd.path(), &client).await;
    CronReceipt {
        exit: output.exit,
        stdout: output.stdout,
        stderr: output.stderr,
        requests: daemon
            .requests()
            .into_iter()
            .map(|r| (r.method, r.target, r.authorization, r.body))
            .collect(),
    }
}

type CronRequest = (String, String, Option<String>, Option<Value>);

fn expected_requests(exchanges: &[CronExchange]) -> Vec<CronRequest> {
    exchanges
        .iter()
        .map(|r| {
            (
                r.method.to_owned(),
                r.target.clone(),
                Some("Bearer operator".into()),
                r.body.clone(),
            )
        })
        .collect()
}

fn find_job(name: &str, system: bool) -> CronExchange {
    let mut row = job(MUTATION_JOB, name);
    row["is_system"] = json!(system);
    CronExchange::new(
        "GET",
        format!("/api/cron/jobs/by-name?name={name}"),
        200,
        json!({"status": "success", "job": row}),
    )
}

fn find_project(id: &str) -> CronExchange {
    CronExchange::new("GET", format!("/api/projects/{id}"), 200, json!({"id": id}))
}

#[tokio::test]
async fn add_replays_python_handler_job_creation() {
    let project = "c5a00000-0000-4000-8000-000000000005";
    let mut create = CronExchange::new(
        "POST",
        "/api/cron/operator/jobs",
        200,
        json!({"status": "success", "job": job(MUTATION_JOB, "cli-v5a-job")}),
    );
    create.body = Some(json!({
        "project_id": project,
        "name": "cli-v5a-job",
        "schedule_type": "interval",
        "cron_expr": null,
        "interval_seconds": 86400,
        "timezone": "UTC",
        "action_type": "handler",
        "action_config": {"handler": "cli-v5a-absent"},
        "description": null,
    }));
    let (received, expected) = replay_operator_cron("add", &[find_project(project), create]).await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn edit_replays_python_description_update() {
    let mut updated = job(MUTATION_JOB, "cli-v5a-edit");
    updated["description"] = json!("Synthetic job.");
    updated["is_system"] = json!(false);
    let mut patch = CronExchange::new(
        "PATCH",
        format!("/api/cron/jobs/{MUTATION_JOB}"),
        200,
        json!({"status": "success", "job": updated}),
    );
    patch.body = Some(json!({"description": "Synthetic job."}));
    let (received, expected) =
        replay_operator_cron("edit", &[find_job("cli-v5a-edit", false), patch]).await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn park_replays_python_system_job_receipt() {
    let mut parked = job(MUTATION_JOB, "cli-v5a-park");
    parked["next_run_at"] = Value::Null;
    let (received, expected) = replay_operator_cron(
        "park",
        &[
            find_job("cli-v5a-park", true),
            CronExchange::new(
                "POST",
                format!("/api/cron/jobs/{MUTATION_JOB}/park"),
                200,
                json!({"status": "success", "job": parked}),
            ),
        ],
    )
    .await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn remove_replays_confirmed_python_deletion() {
    let (received, expected) = replay_operator_cron(
        "remove",
        &[
            find_job("cli-v5a-remove", false),
            CronExchange::new(
                "DELETE",
                format!("/api/cron/jobs/{MUTATION_JOB}"),
                200,
                json!({"status": "success"}),
            ),
        ],
    )
    .await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn run_replays_python_manual_dispatch_receipt() {
    let (received, expected) = replay_operator_cron(
        "run",
        &[
            find_job("cli-v5a-run", false),
            CronExchange::new(
                "POST",
                format!("/api/cron/jobs/{MUTATION_JOB}/run"),
                200,
                json!({"status": "success", "run": {"id": MANUAL_RUN}}),
            ),
        ],
    )
    .await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn runs_replays_python_empty_history_at_default_limit() {
    let (received, expected) = replay_operator_cron(
        "runs",
        &[
            find_job("cli-v5a-system", true),
            CronExchange::new(
                "GET",
                format!("/api/cron/operator/jobs/{MUTATION_JOB}/runs?limit=20"),
                200,
                json!({"status": "success", "job": job(MUTATION_JOB, "cli-v5a-system"), "runs": []}),
            ),
        ],
    )
    .await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn toggle_replays_python_disabled_receipt() {
    let mut disabled = job(MUTATION_JOB, "cli-v5a-toggle");
    disabled["enabled"] = json!(false);
    disabled["is_system"] = json!(false);
    let (received, expected) = replay_operator_cron(
        "toggle",
        &[
            find_job("cli-v5a-toggle", false),
            CronExchange::new(
                "POST",
                format!("/api/cron/jobs/{MUTATION_JOB}/toggle"),
                200,
                json!({"status": "success", "job": disabled}),
            ),
        ],
    )
    .await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn wake_replays_python_system_job_receipt() {
    let (received, expected) = replay_operator_cron(
        "wake",
        &[
            find_job("cli-v5a-wake", true),
            CronExchange::new(
                "POST",
                format!("/api/cron/jobs/{MUTATION_JOB}/wake"),
                200,
                json!({"status": "success", "job": job(MUTATION_JOB, "cli-v5a-wake")}),
            ),
        ],
    )
    .await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn add_replays_python_invalid_action_config() {
    let project = find_project("c5a00000-0000-4000-8000-000000000001");
    let (received, expected) = replay_operator_cron("add_invalid_config", &[project]).await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn edit_replays_python_no_changes_refusal() {
    let (received, expected) =
        replay_operator_cron("edit_no_changes", &[find_job("cli-v5a-user", false)]).await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn park_replays_python_non_system_refusal() {
    let (received, expected) = replay_operator_cron(
        "park_non_system",
        &[
            find_job("cli-v5a-user", false),
            CronExchange::new(
                "POST",
                format!("/api/cron/jobs/{MUTATION_JOB}/park"),
                403,
                json!({"detail": format!("Cron row {MUTATION_JOB} is non-system; park_system_job is reserved for gobby-managed system cron rows.")}),
            ),
        ],
    )
    .await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn toggle_replays_python_system_row_refusal() {
    let (received, expected) = replay_operator_cron(
        "toggle_system_row",
        &[
            find_job("cli-v5a-system", true),
            CronExchange::new(
                "POST",
                format!("/api/cron/jobs/{MUTATION_JOB}/toggle"),
                403,
                json!({"detail": "System cron job is protected"}),
            ),
        ],
    )
    .await;
    assert_eq!(received, expected);
}

#[tokio::test]
async fn job_verbs_replay_python_unknown_name_before_action() {
    for case in ["run_unknown_job", "runs_unknown_job", "wake_unknown_job"] {
        let (received, expected) = replay_operator_cron(
            case,
            &[CronExchange::new(
                "GET",
                "/api/cron/jobs/by-name?name=cli-v5a-absent-job",
                404,
                json!({"detail": "Job not found: cli-v5a-absent-job"}),
            )],
        )
        .await;
        assert_eq!(received, expected, "{case}");
    }
}

#[tokio::test]
async fn run_help_matches_python_without_request() {
    let arguments = ["run".into(), "--help".into()];
    let output = run_operator_cron(&arguments, &[]).await;
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, "Usage: gobby cron run [OPTIONS] JOB_ID\n\n  Trigger immediate execution of a cron job.\n\nOptions:\n  --json  Output as JSON\n  --help  Show this message and exit.\n");
    assert!(output.stderr.is_empty());
    assert!(output.requests.is_empty());
}

#[tokio::test]
async fn runs_invalid_limit_matches_python_without_request() {
    let arguments = ["runs", "fixture", "--limit", "nope"].map(str::to_owned);
    let output = run_operator_cron(&arguments, &[]).await;
    assert_eq!(output.exit, 2);
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, "Usage: gobby cron runs [OPTIONS] JOB_ID\nTry 'gobby cron runs --help' for help.\n\nError: Invalid value for '--limit' / '-n': 'nope' is not a valid integer.\n");
    assert!(output.requests.is_empty());
}

#[tokio::test]
async fn add_invalid_action_type_matches_python_without_request() {
    let arguments = [
        "add", "-n", "fixture", "-s", "24h", "-c", "{}", "-t", "bogus",
    ]
    .map(str::to_owned);
    let output = run_operator_cron(&arguments, &[]).await;
    assert_eq!(output.exit, 2);
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, "Usage: gobby cron add [OPTIONS]\nTry 'gobby cron add --help' for help.\n\nError: Invalid value for '--action-type' / '-t': 'bogus' is not one of 'shell', 'agent_spawn', 'pipeline', 'handler'.\n");
    assert!(output.requests.is_empty());
}

#[tokio::test]
async fn runs_json_sends_zero_limit_and_a_direct_uuid() {
    let arguments = ["runs", MUTATION_JOB, "--json", "--limit=0"].map(str::to_owned);
    let exchanges = [CronExchange::new(
        "GET",
        format!("/api/cron/operator/jobs/{MUTATION_JOB}/runs?limit=0"),
        200,
        json!({"status": "success", "job": job(MUTATION_JOB, "cli-v5a-system"), "runs": []}),
    )];
    let output = run_operator_cron(&arguments, &exchanges).await;
    assert_eq!(output.exit, 0);
    assert_eq!(output.stdout, "[]\n");
    assert!(output.stderr.is_empty());
    assert_eq!(output.requests, expected_requests(&exchanges));
}

#[tokio::test]
async fn add_schedule_refusal_does_not_mask_daemon_body_error() {
    for (schedule, detail, stderr) in [
        (
            "not a cron schedule",
            "Invalid cron schedule",
            "Error: Invalid cron schedule: not a cron schedule\n",
        ),
        (
            "0 7 * * *",
            "Invalid cron request body",
            "Invalid cron request body\n",
        ),
    ] {
        let arguments = [
            "add", "-n", "fixture", "-s", schedule, "-t", "handler", "-c", "{}",
        ]
        .map(str::to_owned);
        let mut create = CronExchange::new(
            "POST",
            "/api/cron/operator/jobs",
            400,
            json!({"detail": detail}),
        );
        create.body = Some(json!({
            "project_id": "",
            "name": "fixture",
            "schedule_type": "cron",
            "cron_expr": schedule,
            "interval_seconds": null,
            "timezone": null,
            "action_type": "handler",
            "action_config": {},
            "description": null,
        }));
        let exchanges = [create];
        let output = run_operator_cron(&arguments, &exchanges).await;
        assert_eq!(output.requests, expected_requests(&exchanges));
        assert_eq!(output.exit, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, stderr);
    }
}

#[tokio::test]
async fn edit_matches_python_invalid_schedule_refusal() {
    let schedule = "not a cron schedule";
    let arguments = ["edit", "fixture", "--schedule", schedule].map(str::to_owned);
    let mut edit = CronExchange::new(
        "PATCH",
        format!("/api/cron/jobs/{MUTATION_JOB}"),
        400,
        json!({"detail": "Invalid cron schedule"}),
    );
    edit.body = Some(json!({
        "schedule_type": "cron",
        "cron_expr": schedule,
        "interval_seconds": null,
    }));
    let exchanges = [find_job("fixture", false), edit];
    let output = run_operator_cron(&arguments, &exchanges).await;
    assert_eq!(output.requests, expected_requests(&exchanges));
    assert_eq!(output.exit, 1);
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        "Error: Invalid cron schedule: not a cron schedule\n"
    );
}

#[tokio::test]
async fn add_refuses_unknown_explicit_project_before_create() {
    let unknown_id = "c5a00000-0000-4000-8000-000000000099";
    for (selector, lookup) in [
        (
            "unknown-project",
            CronExchange::new("GET", "/api/projects", 200, json!([])),
        ),
        (
            unknown_id,
            CronExchange::new(
                "GET",
                format!("/api/projects/{unknown_id}"),
                404,
                json!({"detail": "Project not found"}),
            ),
        ),
    ] {
        let arguments = [
            "add", "-n", "fixture", "-s", "24h", "-t", "handler", "-c", "{}", "-p", selector,
        ]
        .map(str::to_owned);
        let exchanges = [lookup];
        let output = run_operator_cron(&arguments, &exchanges).await;
        assert_eq!(output.requests, expected_requests(&exchanges));
        assert_eq!(output.exit, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, format!("Project not found: {selector}\n"));
    }
}

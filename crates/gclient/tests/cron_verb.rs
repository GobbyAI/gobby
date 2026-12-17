use chrono::{DateTime, Local};
use serde_json::{json, Value};

use super::run;
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator::{OperatorClient, OperatorOutput};
use crate::mock_daemon::MockDaemon;

const PROJECT: &str = "c5a00000-0000-4000-8000-000000000001";
const FIRST_PAGE: &str = "/api/cron/jobs?limit=50";

/// A row as the cron route returns it, with one field more than the CLI prints.
fn job(id: &str, name: &str) -> Value {
    json!({
        "extra": "not printed",
        "id": id,
        "project_id": PROJECT,
        "name": name,
        "display_name": "Synthetic label",
        "description": null,
        "schedule_type": "interval",
        "cron_expr": null,
        "interval_seconds": 86400,
        "run_at": null,
        "timezone": "UTC",
        "action_type": "handler",
        "action_config": {"handler": "synthetic"},
        "enabled": true,
        "is_system": true,
        "next_run_at": "2099-01-01T00:00:00+00:00",
        "last_run_at": null,
        "last_status": null,
        "consecutive_failures": 0,
        "created_at": "2026-01-01T00:00:00+00:00",
        "updated_at": "2026-01-01T00:00:00+00:00",
    })
}

fn page(jobs: &[Value], next_cursor: Option<&str>) -> Value {
    json!({
        "status": "success",
        "count": jobs.len(),
        "jobs": jobs,
        "next_cursor": next_cursor,
    })
}

/// Runs `arguments` against a daemon that answers the given reads in order, and checks that
/// exactly those reads were made.
async fn run_reads(arguments: &[&str], reads: &[(&str, u16, Value)]) -> OperatorOutput {
    let daemon = MockDaemon::start("operator").await;
    for (target, status, body) in reads {
        daemon.enqueue("GET", target, *status, body.clone());
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let cwd = tempfile::tempdir().expect("isolated cwd");
    let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
    let output = run(&arguments, cwd.path(), &client).await;
    let sent: Vec<_> = daemon
        .requests()
        .into_iter()
        .map(|request| (request.method, request.target))
        .collect();
    let expected: Vec<_> = reads
        .iter()
        .map(|(target, ..)| ("GET".to_string(), target.to_string()))
        .collect();
    assert_eq!(sent, expected);
    output
}

async fn replay(case_name: &str, reads: &[(&str, u16, Value)]) {
    let golden = CliGolden::load(case_name).expect("recorded cron case");
    let (group, arguments) = golden
        .invocation
        .argv
        .split_first()
        .expect("group and arguments");
    assert_eq!(group, "cron");
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let output = run_reads(&arguments, reads).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
}

#[track_caller]
fn assert_printed(output: &OperatorOutput, stdout: &str) {
    assert_eq!(output.stderr, "");
    assert_eq!(output.stdout, stdout);
    assert_eq!(output.exit, 0);
}

#[tokio::test]
async fn help_matches_recorded_cli() {
    replay("cli_v5a_cron_help", &[]).await;
}

#[tokio::test]
async fn unknown_subcommand_matches_recorded_cli() {
    replay("cli_v5a_cron_unknown_subcommand", &[]).await;
}

#[tokio::test]
async fn list_matches_recorded_cli() {
    let target = format!("/api/cron/jobs?project_id={PROJECT}&limit=50");
    // The recording masks the job ID.
    let row = job("@uuid:1@", "cli-v5a-system");
    replay(
        "cli_v5a_cron_list",
        &[(target.as_str(), 200, page(&[row], None))],
    )
    .await;
}

#[tokio::test]
async fn list_unknown_project_matches_recorded_cli() {
    replay(
        "cli_v5a_cron_list_unknown_project",
        &[("/api/projects", 200, json!([]))],
    )
    .await;
}

#[tokio::test]
async fn list_help_prints_without_a_request() {
    let output = run_reads(&["list", "--help"], &[]).await;
    assert_printed(
        &output,
        "Usage: gobby cron list [OPTIONS]

  List cron jobs.

Options:
  -p, --project TEXT      Filter by project (name or UUID)
  --enabled / --disabled  Filter by enabled state
  --json                  Output as JSON
  --help                  Show this message and exit.
",
    );
}

#[tokio::test]
async fn list_resolves_a_project_name_and_filters_by_state() {
    for (switch, enabled) in [("--enabled", "true"), ("--disabled", "false")] {
        let target = format!("/api/cron/jobs?project_id={PROJECT}&enabled={enabled}&limit=50");
        let output = run_reads(
            &["list", "--project", "synthetic", switch],
            &[
                (
                    "/api/projects",
                    200,
                    json!([{"id": PROJECT, "name": "synthetic"}]),
                ),
                (target.as_str(), 200, page(&[], None)),
            ],
        )
        .await;
        assert_printed(&output, "No cron jobs found.\n");
    }
}

#[tokio::test]
async fn unknown_project_text_is_escaped() {
    let output = run_reads(
        &["list", "-p", "bad\u{1b}[2J"],
        &[("/api/projects", 200, json!([]))],
    )
    .await;
    assert_eq!(output.exit, 1);
    assert_eq!(output.stdout, "");
    assert!(output.stderr.starts_with("Project not found: bad"));
    assert!(!output.stderr.contains('\u{1b}'), "{:?}", output.stderr);
}

#[tokio::test]
async fn list_walks_every_page_in_order() {
    let second = format!("{FIRST_PAGE}&cursor=next-1");
    let output = run_reads(
        &["list"],
        &[
            (FIRST_PAGE, 200, page(&[job("a", "first")], Some("next-1"))),
            (second.as_str(), 200, page(&[job("b", "second")], None)),
        ],
    )
    .await;
    let line = |id: &str, name: &str| {
        format!(
            "  \u{25cf} {id}  {name:<30} {:<32} last: never\n",
            "every 86400s"
        )
    };
    assert_printed(
        &output,
        &format!(
            "Found 2 cron job(s):\n\n{}{}",
            line("a", "first"),
            line("b", "second")
        ),
    );
}

#[tokio::test]
async fn list_never_prints_an_incomplete_listing() {
    let second = format!("{FIRST_PAGE}&cursor=next-1");
    let first = || page(&[job("a", "first")], Some("next-1"));
    for (status, body) in [
        // The cursor did not move.
        (200, first()),
        (200, json!({"status": "success", "next_cursor": null})),
        (200, json!({"status": "success", "jobs": []})),
        (500, json!({"detail": "Internal server error"})),
    ] {
        let output = run_reads(
            &["list"],
            &[(FIRST_PAGE, 200, first()), (second.as_str(), status, body)],
        )
        .await;
        assert_ne!(output.exit, 0, "{output:?}");
        assert_eq!(output.stdout, "");
        assert_ne!(output.stderr, "");
    }
}

#[tokio::test]
async fn list_encodes_cursors_and_stops_when_they_cycle() {
    let second = format!("{FIRST_PAGE}&cursor=a%26limit%3D1");
    let third = format!("{FIRST_PAGE}&cursor=b");
    let output = run_reads(
        &["list"],
        &[
            (FIRST_PAGE, 200, page(&[], Some("a&limit=1"))),
            (second.as_str(), 200, page(&[], Some("b"))),
            (third.as_str(), 200, page(&[], Some("a&limit=1"))),
        ],
    )
    .await;
    assert_eq!(output.exit, 3);
    assert_eq!(output.stdout, "");
    assert_eq!(output.stderr, "invalid cron job listing\n");
}

#[tokio::test]
async fn list_refuses_an_unreadable_run_time() {
    let mut once = job("b", "once");
    once["schedule_type"] = json!("once");
    once["run_at"] = json!("soon");
    let rows = [job("a", "first"), once];
    let output = run_reads(&["list"], &[(FIRST_PAGE, 200, page(&rows, None))]).await;
    assert_eq!(output.exit, 3);
    assert_eq!(output.stdout, "");
    assert_eq!(output.stderr, "invalid cron job listing\n");
}

#[tokio::test]
async fn ambiguous_project_keeps_its_own_message_escaped() {
    let name = "bad\u{1b}[2J";
    let row = json!({"id": PROJECT, "name": name});
    let output = run_reads(
        &["list", "-p", name],
        &[("/api/projects", 200, json!([row, row]))],
    )
    .await;
    assert_eq!(output.exit, 2);
    assert_eq!(output.stdout, "");
    assert!(output.stderr.starts_with("ambiguous project: bad"));
    assert!(!output.stderr.contains('\u{1b}'), "{:?}", output.stderr);
}

#[tokio::test]
async fn list_prints_each_schedule_and_escapes_daemon_text() {
    let mut zoned = job("a", "zoned");
    zoned["schedule_type"] = json!("cron");
    zoned["cron_expr"] = json!("0 3 * * *");
    zoned["timezone"] = json!("America/Chicago");
    zoned["enabled"] = json!(false);
    zoned["last_status"] = json!("completed");
    let mut bare = job("b", "bare");
    bare["schedule_type"] = json!("cron");
    let mut idle = job("c", "idle");
    idle["interval_seconds"] = json!(null);
    let mut unset = job("d", "unset");
    unset["schedule_type"] = json!("once");
    let mut hostile = job("e\u{1b}[2J", "bad\u{1b}[2J");
    hostile["schedule_type"] = json!("cron");
    for field in ["cron_expr", "timezone", "last_status"] {
        hostile[field] = json!("bad\u{1b}[2J");
    }
    let output = run_reads(
        &["list"],
        &[(
            FIRST_PAGE,
            200,
            page(&[zoned, bare, idle, unset, hostile], None),
        )],
    )
    .await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    assert!(!output.stdout.contains('\u{1b}'), "{:?}", output.stdout);
    let lines: Vec<&str> = output.stdout.lines().skip(2).collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(
        lines[0],
        format!(
            "  \u{25cb} a  {:<30} {:<32} last: completed",
            "zoned", "0 3 * * * America/Chicago"
        )
    );
    for (line, (id, name)) in lines[1..4]
        .iter()
        .zip([("b", "bare"), ("c", "idle"), ("d", "unset")])
    {
        assert_eq!(
            *line,
            format!("  \u{25cf} {id}  {name:<30} {:<32} last: never", "?")
        );
    }
}

#[tokio::test]
async fn list_prints_a_single_run_in_host_local_time() {
    // Python prints microseconds only when there are some.
    for (stored, fraction) in [
        ("2099-07-01T12:30:05+00:00", ""),
        ("2099-01-01T12:30:05.000250+00:00", ".000250"),
    ] {
        let mut once = job("a", "once");
        once["schedule_type"] = json!("once");
        once["run_at"] = json!(stored);
        let output = run_reads(&["list"], &[(FIRST_PAGE, 200, page(&[once], None))]).await;
        let local = DateTime::parse_from_rfc3339(stored)
            .expect("stored instant")
            .with_timezone(&Local);
        let schedule = format!(
            "{}{fraction}{}",
            local.format("%Y-%m-%dT%H:%M:%S"),
            local.format("%:z")
        );
        assert_printed(
            &output,
            &format!(
                "Found 1 cron job(s):\n\n  \u{25cf} a  {:<30} {schedule:<32} last: never\n",
                "once"
            ),
        );
    }
}

#[tokio::test]
async fn list_json_prints_the_stored_fields_in_order() {
    let row = job("a", "first");
    let mut printed = row.clone();
    printed
        .as_object_mut()
        .expect("job object")
        .shift_remove("extra");
    let output = run_reads(
        &["list", "--json"],
        &[(FIRST_PAGE, 200, page(&[row], None))],
    )
    .await;
    let expected = OperatorOutput::json(&json!([printed])).expect("expected JSON");
    assert_printed(&output, &expected.stdout);

    let output = run_reads(&["list", "--json"], &[(FIRST_PAGE, 200, page(&[], None))]).await;
    assert_printed(&output, "[]\n");
}

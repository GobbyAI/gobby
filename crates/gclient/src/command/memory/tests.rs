use serde_json::{json, Value};

use super::{run, OperatorClient, OperatorContext, OperatorOutput};
use crate::command::operator::cli_golden::CliGolden;
use crate::mock_daemon::MockDaemon;

const STATS: &str = "/api/memories/stats";
const PROJECT: &str = "e0ced3b4-ff4b-481d-b40a-74eed09ac926";
pub(super) const CONTROL_TEXT: &str = "mémoires\u{1b}[31m\r\n\u{85}\u{2028}\u{202e}";
pub(super) const ESCAPED_TEXT: &str = r"mémoires\u{1b}[31m\r\n\u{85}\u{2028}\u{202e}";

async fn replay(case: &str, stats: Option<Value>) -> (CliGolden, OperatorOutput, MockDaemon) {
    let golden = CliGolden::load(case).expect("recorded memory case");
    let (group, arguments) = golden.invocation.argv.split_first().expect("memory group");
    assert_eq!(group, "memory");
    assert!(golden.invocation.stdin.is_none());

    let cwd = tempfile::tempdir().expect("isolated working directory");
    if golden.invocation.cwd.as_deref() == Some("project") {
        let marker = cwd.path().join(".gobby");
        std::fs::create_dir(&marker).expect("project marker directory");
        std::fs::write(
            marker.join("project.json"),
            json!({"id": PROJECT}).to_string(),
        )
        .expect("project marker");
    }
    let daemon = MockDaemon::start("operator").await;
    if let Some(stats) = stats {
        daemon.enqueue("GET", STATS, 200, stats);
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(arguments, cwd.path(), &client).await;
    (golden, output, daemon)
}

#[tokio::test]
async fn memory_help_matches_recording_without_a_request() {
    let (golden, output, daemon) = replay("cli_v4_memory_help", None).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn memory_backup_rejects_an_unknown_option_as_recorded() {
    let golden = CliGolden::load("cli_v4_memory_backup_unknown_option").unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let daemon = MockDaemon::start("operator").await;
    let context = OperatorContext {
        cwd: cwd.path().to_owned(),
        gobby_home: cwd.path().join("home"),
        config_path: None,
        bin_dir: cwd.path().join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some(daemon.url().to_owned()),
        cargo_target_dir: None,
    };
    let output = crate::command::operator_dispatch::run(&golden.invocation.argv, &context).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn memory_backup_dispatches_scoped_and_projectless_paths_offline() -> anyhow::Result<()> {
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let context = OperatorContext {
        cwd: root.join("project"),
        gobby_home: root.join("home"),
        config_path: None,
        bin_dir: root.join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some("invalid daemon URL".into()),
        cargo_target_dir: None,
    };
    let marker = context.cwd.join(".gobby/project.json");
    fs::create_dir_all(marker.parent().unwrap())?;
    fs::write(&marker, json!({"id": PROJECT}).to_string())?;
    fs::create_dir(&context.bin_dir)?;
    let daemon = context.bin_dir.join("gdaemon");
    fs::write(
        &daemon,
        "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > \"${0%/*}/argv\"\nread -r count < \"${0%/*}/count\"\nprintf '%s\\n' \"$count\"\n",
    )?;
    fs::set_permissions(daemon, fs::Permissions::from_mode(0o700))?;
    let argv = context.bin_dir.join("argv");
    let count = context.bin_dir.join("count");
    fs::write(&count, "2\n")?;

    let run = |arguments: &[&str]| {
        let arguments = arguments
            .iter()
            .map(|word| (*word).to_owned())
            .collect::<Vec<_>>();
        let context = &context;
        async move { crate::command::operator_dispatch::run(&arguments, context).await }
    };
    let scoped_path = context
        .gobby_home
        .join("backups")
        .join(PROJECT)
        .join("memories.jsonl");
    let scoped = run(&["memory", "backup"]).await;
    assert_eq!(scoped.exit, 0);
    assert_eq!(
        scoped.stdout,
        format!("Backed up 2 memories to {}\n", scoped_path.display())
    );
    assert!(scoped.stderr.is_empty());
    assert_eq!(
        fs::read_to_string(&argv)?,
        format!(
            "memory-backup\n--output\n{}\n--project-id\n{PROJECT}\n",
            scoped_path.display()
        )
    );

    symlink("new/memories.jsonl", context.cwd.join("export.jsonl"))?;
    let explicit = run(&["memory", "--", "backup", "-qoexport.jsonl"]).await;
    assert_eq!(explicit.exit, 0);
    assert!(explicit.stdout.is_empty());
    assert!(explicit.stderr.is_empty());
    assert_eq!(
        fs::read_to_string(&argv)?,
        format!(
            "memory-backup\n--output\n{}\n--project-id\n{PROJECT}\n",
            context.cwd.join("new/memories.jsonl").display()
        )
    );

    fs::remove_file(marker)?;
    fs::write(count, "0\n")?;
    let all = run(&["memory", "backup"]).await;
    assert_eq!(all.exit, 0);
    assert_eq!(all.stdout, "No memories to backup.\n");
    assert!(all.stderr.is_empty());
    assert_eq!(
        fs::read_to_string(argv)?,
        format!(
            "memory-backup\n--output\n{}\n",
            context.gobby_home.join("backups/memories.jsonl").display()
        )
    );
    Ok(())
}

#[tokio::test]
async fn unknown_memory_command_matches_recording_without_a_request() {
    let (golden, output, daemon) = replay("cli_v4_memory_unknown_subcommand", None).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn memory_stats_matches_recording_without_implicit_project_scope() {
    let (golden, output, daemon) = replay(
        "cli_v4_memory_stats_seeded",
        Some(json!({"total_count": 1, "by_type": {"fact": 1}})),
    )
    .await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    let requests = daemon.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, STATS);
    assert_eq!(requests[0].body, None);
}

#[tokio::test]
async fn unknown_stats_option_matches_recording_without_a_request() {
    let (golden, output, daemon) = replay("cli_v4_memory_stats_unknown_option", None).await;
    golden.assert_output(output.exit, &output.stdout, &output.stderr);
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn memory_stats_accepts_project_name_and_uuid_options() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        "/api/projects",
        200,
        json!([{"id": PROJECT, "name": "synthetic-project"}]),
    );
    let target = format!("{STATS}?project_id={PROJECT}");
    for _ in 0..2 {
        daemon.enqueue("GET", STATS, 200, json!({"total_count": 0, "by_type": {}}));
    }
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    for (option, project) in [("--project", "synthetic-project"), ("-p", PROJECT)] {
        let arguments = ["stats", option, project].map(str::to_owned);
        let output = run(&arguments, cwd.path(), &client).await;
        assert_eq!(
            output,
            OperatorOutput {
                stdout: "Memory Statistics:\n  Total Memories: 0\n".into(),
                ..OperatorOutput::default()
            },
            "{option}",
        );
    }
    let requests = daemon.requests();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.target.as_str())
            .collect::<Vec<_>>(),
        ["/api/projects", target.as_str(), target.as_str()],
    );
}

#[tokio::test]
async fn memory_stats_prints_the_breakdown_in_type_order() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        STATS,
        200,
        json!({"total_count": 3, "by_type": {"pattern": 2, "fact": 1}}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(&["stats".into()], cwd.path(), &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            stdout:
                "Memory Statistics:\n  Total Memories: 3\n  By Type:\n    fact: 1\n    pattern: 2\n"
                    .into(),
            ..OperatorOutput::default()
        },
    );
}

#[tokio::test]
async fn memory_stats_escapes_daemon_type_labels() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue(
        "GET",
        STATS,
        200,
        json!({"total_count": 1, "by_type": {(CONTROL_TEXT): 1}}),
    );
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let output = run(&["stats".into()], cwd.path(), &client).await;
    assert_eq!(
        output,
        OperatorOutput {
            stdout: format!(
                "Memory Statistics:\n  Total Memories: 1\n  By Type:\n    {ESCAPED_TEXT}: 1\n"
            ),
            ..OperatorOutput::default()
        },
    );
}

#[tokio::test]
async fn memory_usage_escapes_option_text_without_changing_layout() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args = ["stats".into(), format!("--{CONTROL_TEXT}")];
    let output = run(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 2);
    assert_eq!(
        output.stderr,
        format!("Usage: gobby memory stats [OPTIONS]\nTry 'gobby memory stats --help' for help.\n\nError: No such option '--{ESCAPED_TEXT}'.\n"),
    );
    assert!(daemon.requests().is_empty());
}

#[tokio::test]
async fn memory_escapes_the_project_reference_in_resolver_errors() {
    let cwd = tempfile::tempdir().expect("isolated working directory");
    let daemon = MockDaemon::start("operator").await;
    daemon.enqueue("GET", "/api/projects", 200, json!([]));
    let client = OperatorClient::new(daemon.url(), Some("operator")).expect("operator client");
    let args = ["stats", "--project", CONTROL_TEXT].map(str::to_owned);
    let output = run(&args, cwd.path(), &client).await;
    assert_eq!(output.exit, 2);
    assert_eq!(output.stderr, format!("unknown project: {ESCAPED_TEXT}\n"));
}

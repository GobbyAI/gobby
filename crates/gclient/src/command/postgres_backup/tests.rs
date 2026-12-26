use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use tempfile::TempDir;

use gobby_core::pid_file::{claim_pid_file, Role};

use super::run_with;
use crate::command::comms::Console;
use crate::command::operator::cli_golden::CliGolden;
use crate::command::operator_dispatch::{self, OperatorContext};

/// A home whose `gdaemon` writes down its arguments and exits with `code`.
fn machine(code: i32) -> (TempDir, OperatorContext) {
    let root = tempfile::tempdir().expect("temporary Gobby home");
    let bin_dir = root.path().join("bin");
    fs::create_dir(&bin_dir).expect("bin");
    let gdaemon = bin_dir.join("gdaemon");
    fs::write(
        &gdaemon,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nexit {code}\n",
            root.path().join("arguments").display()
        ),
    )
    .expect("gdaemon");
    fs::set_permissions(&gdaemon, fs::Permissions::from_mode(0o755)).expect("mode");
    let context = OperatorContext {
        cwd: root.path().to_path_buf(),
        gobby_home: root.path().to_path_buf(),
        bin_dir,
        search_path: None,
        session: None,
        daemon_url: None,
    };
    (root, context)
}

fn arguments(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join("arguments"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn goldens_replay() {
    // Usage errors are answered here, without a gdaemon.
    for name in [
        "cli_v1a_postgres_backup_unknown_option",
        "cli_v1a_postgres_restore_missing_dump",
    ] {
        let (root, context) = machine(0);
        let golden = CliGolden::load(name).expect(name);
        let output = operator_dispatch::run(&golden.invocation.argv, &context).await;
        golden.assert_output(output.exit, &output.stdout, &output.stderr);
        assert!(arguments(root.path()).is_empty(), "{name}");
    }

    // gdaemon refuses the target and prints the text itself; `only_named_targets_resolve` in
    // gobby-maintenance compares that text with these two recordings.
    for (name, action, path) in [
        (
            "cli_v1a_postgres_backup_refused",
            &["postgres-backup", "backup", "--output"][..],
            "@root:home@/backups/postgres",
        ),
        (
            "cli_v1a_postgres_restore_unverified",
            &["postgres-backup", "restore"][..],
            ".",
        ),
    ] {
        let (root, context) = machine(1);
        let golden = CliGolden::load(name).expect(name);
        let output = operator_dispatch::run(&golden.invocation.argv, &context).await;
        assert_eq!(output.exit, golden.response.exit, "{name}");
        assert_eq!(output.stdout, golden.response.stdout, "{name}");
        assert_eq!(output.stderr, "", "{name}");
        let path = root.path().join(path).display().to_string();
        let mut expected: Vec<&str> = action.to_vec();
        expected.push(&path);
        assert_eq!(arguments(root.path()), expected, "{name}");
    }
}

#[tokio::test]
async fn a_restore_without_a_yes_changes_nothing() {
    const QUESTION: &str = "Restore PostgreSQL backup into the configured target database? [y/N]: ";
    let line = ["restore", "--clean", "bin"].map(str::to_owned);
    for (input, exit, stdout, stderr) in [
        // The end of the input is no answer.
        ("", 1, "", "Aborted!\n"),
        ("n\n", 0, "Aborted.\n", ""),
        ("\n", 0, "Aborted.\n", ""),
    ] {
        let (root, context) = machine(0);
        let mut console = Console::scripted(input);
        let output = run_with(&line, &context, &mut console).await;
        assert_eq!(output.exit, exit, "{input:?}");
        assert_eq!(output.stdout, stdout, "{input:?}");
        assert_eq!(output.stderr.trim_start_matches('\n'), stderr, "{input:?}");
        assert_eq!(console.shown(), QUESTION, "{input:?}");
        assert!(arguments(root.path()).is_empty(), "{input:?}");
    }

    let (root, context) = machine(0);
    let output = run_with(&line, &context, &mut Console::scripted("y\n")).await;
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    let source = root.path().join("bin").display().to_string();
    assert_eq!(
        arguments(root.path()),
        ["postgres-backup", "restore", &source, "--clean"]
    );

    // A running daemon is refused before the question.
    let (root, context) = machine(0);
    let _daemon = claim_pid_file(&root.path().join("gobby.pid"), Role::Daemon)
        .expect("claim")
        .expect("no other daemon");
    let mut console = Console::scripted("y\n");
    let output = run_with(&line, &context, &mut console).await;
    assert_eq!(output.exit, 1);
    assert_eq!(output.stderr, "Error: Stop the daemon first: gobby stop\n");
    assert_eq!(console.shown(), "");
    assert!(arguments(root.path()).is_empty());
}

#[tokio::test]
async fn restore_options_reach_gdaemon() {
    let (root, context) = machine(0);
    let line = [
        "postgres",
        "restore",
        "--clean",
        "bin",
        "--allow-unverified",
        "--yes",
    ]
    .map(str::to_owned);
    let output = operator_dispatch::run(&line, &context).await;
    assert_eq!((output.exit, output.stderr.as_str()), (0, ""));
    let source = root.path().join("bin").display().to_string();
    assert_eq!(
        arguments(root.path()),
        [
            "postgres-backup",
            "restore",
            &source,
            "--clean",
            "--allow-unverified"
        ]
    );
}

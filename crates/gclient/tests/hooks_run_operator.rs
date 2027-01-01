#![cfg(unix)]

use std::fs;
use std::process::{Command, Output};

use serde_json::json;

fn invoke(args: &[&str], verification: &str) -> Output {
    let home = tempfile::tempdir().expect("isolated operator home");
    let executable = home.path().join("gobby");
    fs::copy(env!("CARGO_BIN_EXE_gclient"), &executable).expect("copy gclient as gobby");
    fs::write(home.path().join("bootstrap.yaml"), "daemon_url: 123\n")
        .expect("write invalid daemon endpoint");

    let project = home.path().join("project");
    fs::create_dir_all(project.join(".gobby")).expect("create project directory");
    let config = json!({
        "verification": {"custom": {"local-check": verification}},
        "hooks": {"pre-commit": {"run": ["local-check"], "fail_fast": true}},
    });
    fs::write(project.join(".gobby/project.json"), config.to_string())
        .expect("write project config");

    Command::new(executable)
        .args(args)
        .current_dir(project)
        .env_clear()
        .env("GOBBY_HOME", home.path())
        .env("HOME", home.path())
        .output()
        .expect("run native gobby")
}

#[test]
fn hooks_run_passes_with_an_unusable_daemon_endpoint() {
    let output = invoke(&["hooks", "run", "pre-commit"], "exit 0");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(stdout.contains("local-check"), "{stdout}");
    assert!(
        stdout.contains("Passed: 1, Failed: 0, Skipped: 0"),
        "{stdout}"
    );
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn hooks_run_reports_local_failure_with_an_unusable_daemon_endpoint() {
    let output = invoke(
        &["hooks", "run", "pre-commit"],
        "printf 'verification failed locally\\n'; exit 7",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stdout.contains("local-check"), "{stdout}");
    assert!(stdout.contains("verification failed locally"), "{stdout}");
    assert!(
        stdout.contains("Passed: 0, Failed: 1, Skipped: 0"),
        "{stdout}"
    );
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn hooks_list_works_with_an_unusable_daemon_endpoint() {
    let output = invoke(&["hooks", "list"], "exit 0");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        stdout.starts_with("Supported Hook Event Types:\n\n"),
        "{stdout}"
    );
    assert!(
        stdout.lines().any(|line| line == "  session_start"),
        "{stdout}"
    );
    assert!(output.stderr.is_empty(), "{output:?}");
}

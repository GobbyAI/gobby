use std::process::Stdio;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::mock_daemon::MockDaemon;
use super::sessions_verbs::cli_golden::CliGolden;

#[tokio::test]
async fn remove_declined_matches_python_and_sends_no_request() {
    let home = tempfile::tempdir().expect("temporary home");
    let binary = home
        .path()
        .join(format!("gobby{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_gclient"), &binary).expect("copy operator binary");
    let daemon = MockDaemon::start("operator").await;
    let case = CliGolden::load("cli_v5a_cron_remove_unconfirmed").expect("recorded decline");
    let mut child = Command::new(binary)
        .args(&case.invocation.argv)
        .current_dir(home.path())
        .env("GOBBY_HOME", home.path())
        .env("GOBBY_DAEMON_URL", daemon.url())
        .env_remove("GOBBY_PANE_ID")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start native CLI");
    let sent = child
        .stdin
        .take()
        .expect("input pipe")
        .write_all(
            case.invocation
                .stdin
                .as_deref()
                .expect("recorded input")
                .as_bytes(),
        )
        .await;
    if let Err(error) = sent {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let output = child.wait_with_output().await.expect("collect CLI output");
    assert_eq!(output.status.code(), Some(case.response.exit));
    assert_eq!(output.stdout, case.response.stdout.as_bytes());
    assert_eq!(output.stderr, case.response.stderr.as_bytes());
    assert!(daemon.requests().is_empty());
}

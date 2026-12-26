use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::process::Command;
use std::{fs, io::ErrorKind};

use serde::Deserialize;

use super::{run, run_with_admission, OperatorContext};

const SEAT_PROBE: &str = "GOBBY_TEST_STOP_SEAT_PROBE";

fn context(home: &Path, daemon_url: String) -> OperatorContext {
    OperatorContext {
        cwd: home.to_path_buf(),
        gobby_home: home.to_path_buf(),
        bin_dir: home.join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some(daemon_url),
    }
}

#[derive(Deserialize)]
struct Golden {
    invocation: Invocation,
    response: Response,
}

#[derive(Deserialize)]
struct Invocation {
    argv: Vec<String>,
}

#[derive(Deserialize)]
struct Response {
    exit: i32,
    stdout: String,
    stderr: String,
}

#[tokio::test]
async fn unknown_option_replays_golden() -> anyhow::Result<()> {
    let golden: Golden = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3/cli_v1a_stop_unknown_option.json"
    )))?;
    let home = tempfile::tempdir()?;
    let context = context(home.path(), "invalid-fixture-url".into());
    let actual = run(&golden.invocation.argv[1..], &context).await;

    assert_eq!(actual.exit, golden.response.exit);
    assert_eq!(actual.stdout, golden.response.stdout);
    assert_eq!(actual.stderr, golden.response.stderr);
    Ok(())
}

#[tokio::test]
async fn goldens_replay() -> anyhow::Result<()> {
    let golden: Golden = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/v3/cli_v1a_stop_not_running.json"
    )))?;
    let account_home = tempfile::tempdir()?;
    let gobby_home = account_home.path().join(".gobby");
    fs::create_dir(&gobby_home)?;
    fs::write(gobby_home.join("bootstrap.yaml"), "{}\n")?;
    let admission = || gobby_core::activation::refusal_for_test("stop", account_home.path());
    assert_eq!(admission(), None);

    let actual = run_with_admission(
        &golden.invocation.argv[1..],
        &context(&gobby_home, "http://127.0.0.1:0".into()),
        admission,
    )
    .await;

    assert_eq!(actual.exit, golden.response.exit);
    assert_eq!(actual.stdout, golden.response.stdout);
    // The source golden includes a diagnostic emitted by the Python test harness.
    let expected_stderr = golden
        .response
        .stderr
        .strip_suffix("stop_ui_server called during test - skipping\n")
        .ok_or_else(|| anyhow::anyhow!("stop golden is missing its Python test diagnostic"))?;
    assert_eq!(actual.stderr, expected_stderr);
    Ok(())
}

#[test]
fn a_seat_sends_nothing() -> anyhow::Result<()> {
    if let Ok(daemon_url) = std::env::var(SEAT_PROBE) {
        let home = std::env::current_dir()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let actual = runtime.block_on(run(&[], &context(&home, daemon_url)));

        assert_ne!(actual.exit, 0);
        assert!(
            actual.stderr.contains(concat!(
                "spawned_agent_refused: spawned agents may not stop or start the daemon; ",
                "activation follows the configured owner"
            )),
            "expected the seat refusal, got {:?}",
            actual.stderr
        );
        return Ok(());
    }

    for marker in [
        "GOBBY_AGENT_RUN_ID",
        "GOBBY_MANAGED_EXECUTION_ID",
        "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
        gobby_core::local_token::AGENT_API_TOKEN_ENV,
    ] {
        let home = tempfile::tempdir()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let output = Command::new(std::env::current_exe()?)
            .args(["--exact", "command::stop::tests::a_seat_sends_nothing"])
            .env_clear()
            .env("HOME", home.path())
            .env("GOBBY_HOME", home.path())
            .env("GOBBY_TEST_PROTECT", "1")
            .env(marker, "stop-fixture-seat")
            .env(SEAT_PROBE, format!("http://{}", listener.local_addr()?))
            .current_dir(home.path())
            .output()?;

        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        assert!(
            home.path().read_dir()?.next().is_none(),
            "{marker} wrote state"
        );
        let stdout = String::from_utf8(output.stdout)?;
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{marker} refusal probe did not pass: {stdout}"
        );
    }
    Ok(())
}

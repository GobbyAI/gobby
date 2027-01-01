use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use std::{fs, io::ErrorKind};

use anyhow::Context;
use gobby_core::pid_file::{
    claim_pid_file, decode_record, encode_record, read_checked_daemon, CheckedDaemonIdentity,
    PidFileClaim, Role,
};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener as MockListener, TcpStream};

use super::{request_stop, run, run_with_admission, OperatorContext, OperatorOutput, Options};

#[cfg(unix)]
#[path = "tests/listener_proof.rs"]
mod listener_proof;

const SEAT_PROBE: &str = "GOBBY_TEST_STOP_SEAT_PROBE";
const HOLDER_PROBE: &str = "GOBBY_TEST_STOP_HOLDER_PROBE";
const NO_REQUEST: Duration = Duration::from_millis(75);
const REQUEST_LIMIT: Duration = Duration::from_secs(5);
const SHUTDOWN: &str = "/api/admin/shutdown/checked";
const PROTECTED_RUNS: &str = "/api/admin/cron/protected-runs";
#[cfg(unix)]
const CREDENTIAL: &str = "stop-fixture-credential";

fn context(home: &Path, daemon_url: String) -> OperatorContext {
    OperatorContext {
        config_path: None,
        cwd: home.to_path_buf(),
        gobby_home: home.to_path_buf(),
        bin_dir: home.join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some(daemon_url),
        cargo_target_dir: None,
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

#[cfg(unix)]
#[tokio::test]
async fn docker_stop_uses_the_managed_services_command() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir()?;
    let context = context(home.path(), "invalid-fixture-url".into());
    fs::create_dir(&context.bin_dir)?;
    let gdaemon = context.bin_dir.join("gdaemon");
    fs::write(
        &gdaemon,
        br#"#!/bin/sh
[ "$#" = 4 ] && [ "$1" = managed-services ] && [ "$2" = stop ] || exit 1
[ "$3" = --assets ] && [ "$4" = "$GOBBY_HOME/services" ] || exit 1
[ -d "$GOBBY_HOME/bin" ] || exit 1
: > "$GOBBY_HOME/fixture-stopped"
"#,
    )?;
    fs::set_permissions(gdaemon, fs::Permissions::from_mode(0o700))?;
    let stopped = home.path().join("fixture-stopped");

    assert_eq!(run_with_admission(&[], &context, || None).await.exit, 0);
    assert!(!stopped.exists());
    let result = run_with_admission(&["--docker".into()], &context, || None).await;
    assert_eq!(result.exit, 0, "{}", result.stderr);
    assert!(stopped.is_file());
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

fn holder(home: &Path) -> anyhow::Result<(PidFileClaim, CheckedDaemonIdentity)> {
    let file = home.join("gobby.pid");
    let claim = claim_pid_file(&file, Role::Daemon)?.context("fixture claim refused")?;
    let identity = read_checked_daemon(&file)?.context("fixture identity not proven")?;
    Ok((claim, identity))
}

async fn mock(home: &Path) -> anyhow::Result<(MockListener, OperatorContext)> {
    let listener = MockListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let context = context(home, format!("http://{}", listener.local_addr()?));
    Ok((listener, context))
}

async fn receive(listener: &MockListener) -> anyhow::Result<(String, TcpStream)> {
    let (socket, _) = tokio::time::timeout(REQUEST_LIMIT, listener.accept()).await??;
    let mut reader = BufReader::new(socket);
    let mut request = String::new();
    loop {
        let start = request.len();
        let bytes = tokio::time::timeout(REQUEST_LIMIT, reader.read_line(&mut request)).await??;
        anyhow::ensure!(
            bytes > 0 && request.len() <= 8192,
            "incomplete request headers"
        );
        if &request[start..] == "\r\n" {
            return Ok((request, reader.into_inner()));
        }
    }
}

async fn reply(mut socket: TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    socket
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
    socket.shutdown().await
}

fn assert_checked(request: &str, identity: &CheckedDaemonIdentity, force: bool, terminals: bool) {
    assert_eq!(
        request.lines().next(),
        Some(format!("POST {SHUTDOWN}?force={force}&terminals={terminals} HTTP/1.1").as_str())
    );
    let mut identities = request.lines().filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("x-gobby-stop-identity")
            .then_some(value.trim())
    });
    let wire = identities.next().expect("checked identity header");
    assert_eq!(
        serde_json::from_str::<CheckedDaemonIdentity>(wire)
            .as_ref()
            .ok(),
        Some(identity)
    );
    assert!(identities.next().is_none(), "unexpected duplicate identity");
}

#[tokio::test]
async fn a_pending_handoff_holds_the_stop() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_claim, identity) = holder(home.path())?;
    let pid_file = home.path().join("gobby.pid");
    let (listener, context) = mock(home.path()).await?;
    let client = context
        .client()
        .map_err(|error| anyhow::anyhow!(error.message))?;
    let mut output = OperatorOutput::default();
    for (force, wait, expected_posts) in [(false, false, 1), (false, true, 2), (true, false, 1)] {
        let options = Options {
            force,
            wait,
            terminals: force,
            ..Options::default()
        };
        let server = async {
            for post in 0..expected_posts {
                let (request, socket) = receive(&listener).await?;
                assert_checked(&request, &identity, force, force);
                if !force && post == 0 {
                    reply(socket, "409 Conflict", r#"{"status":"handoff_pending"}"#).await?;
                } else {
                    reply(socket, "200 OK", r#"{"status":"shutting_down"}"#).await?;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let (result, server) = tokio::join!(
            request_stop(
                &context,
                &client,
                &pid_file,
                &identity,
                &options,
                &mut output,
                async || Ok(())
            ),
            server
        );
        server?;
        if force || wait {
            assert_eq!(result, Ok(()));
        } else {
            assert!(result.unwrap_err().contains("a handoff is pending"));
        }
        assert!(tokio::time::timeout(NO_REQUEST, listener.accept())
            .await
            .is_err());
    }
    Ok(())
}

#[tokio::test]
async fn an_unproven_holder_is_left_alone() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_claim, _) = holder(home.path())?;
    let lock = home.path().join("gobby.pid.lock");
    let mut record = decode_record(&fs::read(&lock)?).context("fixture record missing")?;
    record
        .remove("birth_time_bits")
        .context("fixture starts with birth proof")?;
    let raw = encode_record(&record)?;
    fs::write(&lock, &raw)?;
    let (listener, context) = mock(home.path()).await?;

    for arguments in [vec![], vec!["--force".to_owned()]] {
        let result = run_with_admission(&arguments, &context, || None).await;
        assert_ne!(result.exit, 0);
        assert!(result
            .stderr
            .contains("does not prove the daemon's identity"));
        assert_eq!(fs::read(&lock)?, raw);
        assert!(tokio::time::timeout(NO_REQUEST, listener.accept())
            .await
            .is_err());
    }
    Ok(())
}

#[cfg(unix)]
struct Fallback {
    result: Result<(), String>,
    output: OperatorOutput,
    /// The arguments of every `stop-signal` run, one per line.
    arguments: Vec<String>,
    identity: CheckedDaemonIdentity,
}

#[cfg(unix)]
async fn answer_unavailable(
    listener: &MockListener,
    identity: &CheckedDaemonIdentity,
    options: &Options,
    body: &str,
) -> anyhow::Result<()> {
    loop {
        let (request, socket) = receive(listener).await?;
        if options.restart {
            let query = format!(
                "?force={}&terminals=false&restart_supervisor=true ",
                options.force
            );
            let line = request.lines().next().unwrap_or_default();
            anyhow::ensure!(line.contains(&query), "{line}");
        } else {
            assert_checked(&request, identity, options.force, options.terminals);
        }
        reply(socket, "503 Service Unavailable", body).await?;
    }
}

/// Asks a daemon that answers every shutdown request with 503. The fixture `gdaemon` prints
/// the next one of `answers` on each run, and the last one again after that.
#[cfg(unix)]
async fn unavailable_shutdown(
    checked: bool,
    options: Options,
    answers: &[&str],
) -> anyhow::Result<Fallback> {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir()?;
    let (_claim, identity) = holder(home.path())?;
    let bootstrap = home.path().join("bootstrap.yaml");
    fs::write(&bootstrap, format!("api_key: {CREDENTIAL}\n"))?;
    fs::set_permissions(&bootstrap, fs::Permissions::from_mode(0o600))?;
    let (listener, context) = mock(home.path()).await?;
    fs::create_dir(&context.bin_dir)?;
    for (run, answer) in answers.iter().enumerate() {
        fs::write(
            home.path().join(format!("answer-{run}")),
            format!("{answer}\n"),
        )?;
    }
    let gdaemon = context.bin_dir.join("gdaemon");
    fs::write(
        &gdaemon,
        br#"#!/bin/sh
printf '%s\n' "$@" >> "$GOBBY_HOME/arguments"
run=0
while [ -e "$GOBBY_HOME/ran-$run" ]; do run=$((run + 1)); done
: > "$GOBBY_HOME/ran-$run"
while [ ! -e "$GOBBY_HOME/answer-$run" ]; do run=$((run - 1)); done
IFS= read -r answer < "$GOBBY_HOME/answer-$run"
printf '%s\n' "$answer"
"#,
    )?;
    fs::set_permissions(gdaemon, fs::Permissions::from_mode(0o700))?;

    let body = if checked {
        serde_json::json!({"status": "worker_unavailable", "daemon_identity": identity})
    } else {
        serde_json::json!({"status": "worker_unavailable"})
    }
    .to_string();
    let server = answer_unavailable(&listener, &identity, &options, &body);
    let client = context
        .client()
        .map_err(|error| anyhow::anyhow!(error.message))?;
    let pid_file = home.path().join("gobby.pid");
    let mut output = OperatorOutput::default();
    let result = tokio::select! {
        biased;
        result = request_stop(
            &context, &client, &pid_file, &identity, &options, &mut output, async || Ok(()),
        ) => result,
        ended = server => anyhow::bail!("the fixture daemon ended: {ended:?}"),
    };
    assert_eq!(read_checked_daemon(&pid_file)?.as_ref(), Some(&identity));
    let arguments = match fs::read_to_string(home.path().join("arguments")) {
        Ok(arguments) => arguments.lines().map(str::to_owned).collect(),
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    Ok(Fallback {
        result,
        output,
        arguments,
        identity,
    })
}

#[cfg(unix)]
#[tokio::test]
async fn checked_only_shutdown_refuses_503_without_signalling() -> anyhow::Result<()> {
    for force in [false, true] {
        let options = Options {
            force,
            checked_only: true,
            ..Options::default()
        };
        // The fixture checks the exact force value on every shutdown request.
        let seen = unavailable_shutdown(true, options, &[r#"{"status":"signalled"}"#]).await?;
        assert_eq!(
            seen.result.as_ref().err().map(String::as_str),
            Some("the checked shutdown endpoint is unavailable")
        );
        assert!(
            seen.arguments.is_empty(),
            "a 503 must not invoke stop-signal"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn an_unavailable_daemon_is_stopped_by_the_proven_signal() -> anyhow::Result<()> {
    for force in [false, true] {
        for checked in [false, true] {
            for (answer, killed) in [
                (r#"{"status":"signalled"}"#, false),
                (r#"{"status":"killed"}"#, true),
                (r#"{"status":"shutting_down"}"#, false),
            ] {
                let options = Options {
                    force,
                    ..Options::default()
                };
                let seen = unavailable_shutdown(checked, options, &[answer]).await?;
                assert_eq!(seen.result, Ok(()), "{answer}, force={force}");
                assert_eq!(seen.output.stdout.contains("SIGKILL"), killed, "{answer}");

                assert_eq!(seen.arguments[..2], ["stop-signal", "--identity"]);
                assert_eq!(
                    serde_json::from_str::<CheckedDaemonIdentity>(&seen.arguments[2])?,
                    seen.identity
                );
                let rest: &[&str] = if force { &["--force"] } else { &[] };
                assert_eq!(seen.arguments[3..], *rest);
                for text in [
                    &seen.arguments.join(" "),
                    &seen.output.stdout,
                    &seen.output.stderr,
                ] {
                    assert!(!text.contains(CREDENTIAL), "the credential was shown");
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_restart_reaches_the_proven_signal() -> anyhow::Result<()> {
    for (force, rest) in [
        (false, &["--restart"][..]),
        (true, &["--force", "--restart"][..]),
    ] {
        let options = Options {
            force,
            restart: true,
            ..Options::default()
        };
        let seen = unavailable_shutdown(true, options, &[r#"{"status":"signalled"}"#]).await?;
        assert_eq!(seen.result, Ok(()), "force={force}");
        assert_eq!(seen.arguments[3..], *rest, "force={force}");
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_fallback_without_a_confirmed_stop_is_an_error() -> anyhow::Result<()> {
    for (answer, expected) in [
        (r#"{"status":"handoff_pending"}"#, "a handoff is pending"),
        (r#"{"status":"identity_changed"}"#, super::IDENTITY_CHANGED),
        (r#"{"status":"stop_in_progress"}"#, "already in progress"),
        (r#"{"status":"incomplete"}"#, "incomplete stop"),
        (
            r#"{"status":"refused","reason":"owner_mismatch"}"#,
            "owner_mismatch",
        ),
        (
            r#"{"status":"refused","reason":"guard_unavailable"}"#,
            "use --force",
        ),
        (r#"{"status":"unknown"}"#, "no valid answer"),
        ("not json", "no valid answer"),
        ("", "no valid answer"),
    ] {
        for force in [false, true] {
            let options = Options {
                force,
                ..Options::default()
            };
            let seen = unavailable_shutdown(true, options, &[answer]).await?;
            let error = seen.result.unwrap_err();
            assert!(error.contains(expected), "{answer:?}: {error}");
            let runs = seen
                .arguments
                .iter()
                .filter(|argument| *argument == "stop-signal");
            assert_eq!(runs.count(), 1, "{answer:?}, force={force}");
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_waiting_stop_repeats_a_fallback_held_by_a_handoff() -> anyhow::Result<()> {
    let options = Options {
        wait: true,
        ..Options::default()
    };
    let seen = unavailable_shutdown(
        true,
        options,
        &[
            r#"{"status":"handoff_pending"}"#,
            r#"{"status":"signalled"}"#,
        ],
    )
    .await?;
    assert_eq!(seen.result, Ok(()));
    assert!(seen.output.stdout.contains("Waiting for pending handoffs"));
    let runs = seen
        .arguments
        .iter()
        .filter(|argument| *argument == "stop-signal");
    assert_eq!(runs.count(), 2);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_terminal_stop_never_falls_back_to_a_signal() -> anyhow::Result<()> {
    for force in [false, true] {
        let options = Options {
            force,
            terminals: true,
            ..Options::default()
        };
        let seen = unavailable_shutdown(true, options, &[r#"{"status":"signalled"}"#]).await?;
        let error = seen.result.unwrap_err();
        assert!(error.contains("without --terminals"), "{error}");
        assert_eq!(seen.arguments, [""; 0]);
    }
    Ok(())
}

#[tokio::test]
async fn a_replaced_daemon_is_not_stopped() -> anyhow::Result<()> {
    for force in [false, true] {
        let home = tempfile::tempdir()?;
        let (original, identity) = holder(home.path())?;
        let (listener, context) = mock(home.path()).await?;
        fs::write(
            home.path().join("bootstrap.yaml"),
            format!("daemon_port: {}\n", listener.local_addr()?.port()),
        )?;
        let server = async {
            let (request, socket) = receive(&listener).await?;
            assert!(request.starts_with(&format!("GET {PROTECTED_RUNS} HTTP/1.1")));
            drop(original);
            let (replacement, new_identity) = holder(home.path())?;
            assert_ne!(new_identity.generation, identity.generation);
            reply(socket, "200 OK", r#"{"runs":[]}"#).await?;
            Ok::<_, anyhow::Error>(replacement)
        };
        let arguments = if force {
            vec!["--force".to_owned()]
        } else {
            vec![]
        };
        let (result, server) =
            tokio::join!(run_with_admission(&arguments, &context, || None), server);
        let _replacement = server?;
        assert_ne!(result.exit, 0);
        assert!(result.stderr.contains(super::IDENTITY_CHANGED));
        assert!(tokio::time::timeout(NO_REQUEST, listener.accept())
            .await
            .is_err());
    }
    Ok(())
}

#[tokio::test]
async fn mismatch_and_invalid_success_replies_refuse() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_claim, identity) = holder(home.path())?;
    let pid_file = home.path().join("gobby.pid");
    let (listener, context) = mock(home.path()).await?;
    let client = context
        .client()
        .map_err(|error| anyhow::anyhow!(error.message))?;
    let oversized = format!(
        r#"{{"status":"shutting_down","padding":"{}"}}"#,
        "a".repeat(20_000)
    );

    for (status, body, expected) in [
        (
            "409 Conflict",
            r#"{"status":"stop_identity_mismatch"}"#,
            super::IDENTITY_CHANGED,
        ),
        (
            "200 OK",
            r#"{"status":"accepted"}"#,
            "did not confirm shutdown",
        ),
        ("200 OK", oversized.as_str(), "did not confirm shutdown"),
    ] {
        let mut output = OperatorOutput::default();
        let options = Options {
            force: true,
            ..Options::default()
        };
        let server = async {
            let (request, socket) = receive(&listener).await?;
            assert_checked(&request, &identity, true, false);
            reply(socket, status, body).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (result, server) = tokio::join!(
            request_stop(
                &context,
                &client,
                &pid_file,
                &identity,
                &options,
                &mut output,
                async || Ok(())
            ),
            server
        );
        server?;
        assert!(result.unwrap_err().contains(expected));
        assert!(tokio::time::timeout(NO_REQUEST, listener.accept())
            .await
            .is_err());
    }
    Ok(())
}

#[tokio::test]
async fn a_lost_reply_does_not_authorize_another_request() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_claim, identity) = holder(home.path())?;
    let pid_file = home.path().join("gobby.pid");
    let (listener, context) = mock(home.path()).await?;
    let client = context
        .client()
        .map_err(|error| anyhow::anyhow!(error.message))?;
    let options = Options {
        wait: true,
        ..Options::default()
    };
    let mut output = OperatorOutput::default();
    let server = async {
        let (request, socket) = receive(&listener).await?;
        assert_checked(&request, &identity, false, false);
        drop(socket);
        Ok::<_, anyhow::Error>(())
    };
    let (result, server) = tokio::join!(
        request_stop(
            &context,
            &client,
            &pid_file,
            &identity,
            &options,
            &mut output,
            async || Ok(())
        ),
        server
    );
    server?;
    assert!(result.is_err());
    assert!(tokio::time::timeout(NO_REQUEST, listener.accept())
        .await
        .is_err());
    assert_eq!(read_checked_daemon(&pid_file)?, Some(identity));
    Ok(())
}

#[test]
fn daemon_holder_fixture() -> anyhow::Result<()> {
    if let Some(home) = std::env::var_os(HOLDER_PROBE) {
        let (_claim, _) = holder(Path::new(&home))?;
        std::io::Write::write_all(&mut std::io::stderr().lock(), b"holder ready\n")?;
        std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink())?;
    }
    Ok(())
}

#[tokio::test]
async fn a_stop_that_leaves_a_daemon_is_incomplete() -> anyhow::Result<()> {
    for replacement in [true, false] {
        let home = tempfile::tempdir()?;
        let pid_file = home.path().join("gobby.pid");
        let mut child = tokio::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "command::stop::tests::daemon_holder_fixture"])
            .env_clear()
            .env("GOBBY_TEST_PROTECT", "1")
            .env(HOLDER_PROBE, home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut ready = String::new();
        let mut child_stderr = BufReader::new(child.stderr.take().context("piped child stderr")?);
        tokio::time::timeout(REQUEST_LIMIT, child_stderr.read_line(&mut ready)).await??;
        assert_eq!(ready, "holder ready\n");
        let identity = read_checked_daemon(&pid_file)?.context("missing ready holder identity")?;
        assert_eq!(Some(identity.pid), child.id());
        let manager_called = std::cell::Cell::new(false);
        let mut successor = None;
        let complete = super::finish_stop(&identity, async || {
            manager_called.set(true);
            if replacement {
                let current = read_checked_daemon(&pid_file)?;
                assert!(current.is_some_and(|current| current != identity));
                Err(std::io::Error::other("a replacement owns the singleton"))
            } else {
                assert!(read_checked_daemon(&pid_file)?.is_none());
                Err(std::io::Error::new(
                    ErrorKind::NotFound,
                    "manager call failed",
                ))
            }
        });
        tokio::pin!(complete);
        assert!(tokio::time::timeout(NO_REQUEST, &mut complete)
            .await
            .is_err());
        assert!(!manager_called.get());
        drop(child.stdin.take());
        assert!(tokio::time::timeout(REQUEST_LIMIT, child.wait())
            .await??
            .success());
        if replacement {
            successor = Some(holder(home.path())?);
        }
        let error = tokio::time::timeout(REQUEST_LIMIT, complete)
            .await?
            .unwrap_err();
        assert!(manager_called.get());
        assert!(error.starts_with("incomplete stop:"));
        assert!(error.contains(if replacement {
            "replacement"
        } else {
            "manager call failed"
        }));
        let mut output = OperatorOutput::default();
        super::refuse(&mut output, &error);
        assert_eq!(output.exit, 1);
        if let Some((_claim, expected)) = successor {
            assert_eq!(read_checked_daemon(&pid_file)?, Some(expected));
        }
    }
    Ok(())
}

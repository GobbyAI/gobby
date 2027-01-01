use std::net::Ipv4Addr;
use std::path::Path;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use gobby_core::pid_file::{
    claim_pid_file, read_checked_daemon, CheckedDaemonIdentity, PidFileClaim, Role,
};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::seat::send_restart;
use super::{
    answer, await_exit, is_newer, request, run, run_seat, run_with_admission, seat_address, Answer,
    Halt, OperatorContext, OperatorOutput, LEFT_ALONE, WHOLE_DAEMON,
};

const PAYLOAD: &str = "eyJraW5kIjoiYWdlbnQifQ";
const SIGNATURE: &str = "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI";
const NONCE: &str = "fixture-nonce";
// Python's signed_request_mac over the empty body and the force/terminals flags below.
const MAC: &str = "33a01c2d17b6f96dd31737fe7c1ac0d85b35433ce47fb82e512f49d76e8bab24";

async fn read_fixture_request(stream: &mut TcpStream) -> (String, String) {
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        let count = reader.read_line(&mut line).await.expect("read HTTP header");
        assert_ne!(count, 0, "request ended before the headers were complete");
        if line == "\r\n" {
            break;
        }
        headers.push_str(&line);
    }
    let length = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, length)| length.trim().parse().expect("body length"));
    assert!(length < 1024, "fixture received an oversized request");
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.expect("read HTTP body");
    (headers, String::from_utf8(body).expect("UTF-8 HTTP body"))
}

async fn reply(stream: &mut TcpStream, status: &str, extra_headers: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
         Connection: close\r\nContent-Length: {}\r\n{extra_headers}\r\n{body}",
        body.len(),
    );
    stream.write_all(response.as_bytes()).await.expect("reply");
}

#[tokio::test]
async fn a_seat_sends_one_signed_request() {
    const CHILD: &str = "GOBBY_TEST_RESTART_PROXY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // A subprocess tests proxy settings without changing the environment of other rows.
        let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("fixture proxy");
        let url = format!(
            "http://{}",
            proxy.local_addr().expect("fixture proxy address")
        );
        let mut command =
            tokio::process::Command::new(std::env::current_exe().expect("test binary"));
        command.args([
            "--exact",
            "command::restart::tests::a_seat_sends_one_signed_request",
        ]);
        command.env(CHILD, "1");
        for variable in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            command.env(variable, &url);
        }
        command
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .kill_on_drop(true);
        tokio::select! {
            result = command.status() => assert!(result.expect("run signed restart test subprocess").success()),
            _ = proxy.accept() => panic!("the loopback restart contacted the configured proxy"),
        }
        return;
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind loopback fixture");
    let address = listener.local_addr().expect("fixture address");
    let credential = format!("gobby-agent-v1.{PAYLOAD}.{SIGNATURE}");
    let wire_token = credential.clone();
    let server = tokio::spawn(async move {
        let (mut challenge, _) = listener.accept().await.expect("accept nonce request");
        let (headers, body) = read_fixture_request(&mut challenge).await;
        assert!(headers.starts_with("POST /api/runtime/signed-request/nonce HTTP/1.1\r\n"));
        assert!(
            serde_json::from_str::<serde_json::Value>(&body).ok()
                == Some(json!({"payload": PAYLOAD}))
        );
        assert_no_token(&headers, &body, &wire_token);
        reply(
            &mut challenge,
            "200 OK",
            "",
            &json!({"nonce": NONCE}).to_string(),
        )
        .await;
        drop(challenge);

        let (mut restart, _) = listener.accept().await.expect("accept restart request");
        let (headers, body) = read_fixture_request(&mut restart).await;
        assert!(
            headers.starts_with("POST /api/admin/restart?force=false&terminals=true HTTP/1.1\r\n")
        );
        assert!(body.is_empty());
        assert_no_token(&headers, &body, &wire_token);
        let header = |expected: &str| {
            headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case(expected).then_some(value.trim())
            })
        };
        assert_eq!(header("x-gobby-signed-payload"), Some(PAYLOAD));
        assert_eq!(header("x-gobby-signed-nonce"), Some(NONCE));
        assert_eq!(header("x-gobby-signed-mac"), Some(MAC));
        reply(
            &mut restart,
            "200 OK",
            "",
            &json!({"status": "restarting"}).to_string(),
        )
        .await;
        drop(restart);
        assert!(timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err());
    });

    let response = send_restart(address, &credential, false, true)
        .await
        .expect("send one signed seat restart");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    timeout(Duration::from_secs(1), server)
        .await
        .expect("fixture finished")
        .expect("fixture assertions passed");
}

fn assert_no_token(headers: &str, body: &str, token: &str) {
    assert!(!headers.to_ascii_lowercase().contains("authorization:"));
    for secret in [token, SIGNATURE] {
        assert!(
            !headers.contains(secret) && !body.contains(secret),
            "credential leaked"
        );
    }
}

#[tokio::test]
async fn a_failed_nonce_sends_no_restart() {
    for (status, extra_headers, body) in [
        ("403 Forbidden", "", "{}"),
        ("200 OK", "", "{\"nonce\":0}"),
        ("307 Temporary Redirect", "Location: /unexpected\r\n", "{}"),
    ] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback fixture");
        let address = listener.local_addr().expect("fixture address");
        let credential = format!("gobby-agent-v1.{PAYLOAD}.{SIGNATURE}");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept nonce request");
            let (headers, _) = read_fixture_request(&mut stream).await;
            assert!(headers.starts_with("POST /api/runtime/signed-request/nonce HTTP/1.1\r\n"));
            reply(&mut stream, status, extra_headers, body).await;
            drop(stream);
            assert!(timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err());
        });
        assert!(send_restart(address, &credential, false, true)
            .await
            .is_err());
        timeout(Duration::from_secs(1), server)
            .await
            .expect("fixture received the nonce request")
            .expect("fixture assertions passed");
    }
}

#[derive(Deserialize)]
struct Golden {
    invocation: Invocation,
    response: Recorded,
}

#[derive(Deserialize)]
struct Invocation {
    argv: Vec<String>,
}

#[derive(Deserialize)]
struct Recorded {
    exit: i32,
    stdout: String,
    stderr: String,
}

fn context(home: &Path, daemon_url: String) -> OperatorContext {
    OperatorContext {
        config_path: None,
        cwd: home.to_owned(),
        gobby_home: home.to_owned(),
        bin_dir: home.join("bin"),
        search_path: None,
        session: None,
        daemon_url: Some(daemon_url),
        cargo_target_dir: None,
    }
}

#[tokio::test]
async fn goldens_replay() -> anyhow::Result<()> {
    let golden: Golden = serde_json::from_str(include_str!(
        "../../../../../tests/contracts/v3/cli_v1a_restart_unknown_option.json"
    ))?;
    let home = tempfile::tempdir()?;
    // A usage error is found before admission, so nothing listens here.
    let context = context(home.path(), "http://127.0.0.1:9".into());
    let actual = run(&golden.invocation.argv[1..], &context).await;
    assert_eq!(actual.exit, golden.response.exit, "{}", actual.stderr);
    assert_eq!(actual.stdout, golden.response.stdout);
    assert_eq!(actual.stderr, golden.response.stderr);
    Ok(())
}

#[cfg(unix)]
const READINESS: Duration = Duration::from_secs(10);
/// How long the old daemon keeps answering after it accepted a restart.
#[cfg(unix)]
const SUCCESSOR_DELAY: Duration = Duration::from_millis(400);
#[cfg(unix)]
const RESTARTING: &str = r#"{"status":"restarting","backend_pid":null}"#;

#[cfg(unix)]
fn claim(pid_file: &Path) -> PidFileClaim {
    // A reader's probe holds a free lock for an instant, so one refusal is not final.
    for _ in 0..50 {
        if let Some(claim) = claim_pid_file(pid_file, Role::Daemon).expect("fixture singleton") {
            return claim;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("fixture claim refused");
}

/// A home whose `gdaemon` only proves a start, and a daemon that holds the singleton and
/// records what it is asked.
#[cfg(unix)]
struct Fixture {
    home: tempfile::TempDir,
    context: OperatorContext,
    requests: Arc<Mutex<Vec<String>>>,
    identity: CheckedDaemonIdentity,
    /// The next health answer comes from a new claim.
    replace_at_health: Arc<AtomicBool>,
    server: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl Fixture {
    /// `replaced`: an accepted restart ends in a new claim after [`SUCCESSOR_DELAY`].
    async fn new(restart: (&'static str, &'static str), replaced: bool) -> anyhow::Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let context = context(home.path(), format!("http://{address}"));
        std::fs::create_dir(&context.bin_dir)?;
        let gdaemon = context.bin_dir.join("gdaemon");
        std::fs::write(
            &gdaemon,
            r#"#!/bin/sh
printf '%s\n' "$1" >> "$GOBBY_HOME/gdaemon-calls"
test "$1" = start-proof || exit 91
if test -f "$GOBBY_HOME/proof-refusal"; then
    /bin/cat "$GOBBY_HOME/proof-refusal" >&2
    exit 1
fi
"#,
        )?;
        std::fs::set_permissions(&gdaemon, std::fs::Permissions::from_mode(0o700))?;
        let bootstrap = home.path().join("bootstrap.yaml");
        std::fs::write(
            &bootstrap,
            format!("daemon_port: {}\nbind_host: 127.0.0.1\n", address.port()),
        )?;
        std::fs::set_permissions(&bootstrap, std::fs::Permissions::from_mode(0o600))?;

        let pid_file = home.path().join("gobby.pid");
        let mut held = claim(&pid_file);
        let identity = read_checked_daemon(&pid_file)?.expect("fixture identity not proven");

        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let replace_at_health = Arc::new(AtomicBool::new(false));
        let replace = Arc::clone(&replace_at_health);
        let server = tokio::spawn(async move {
            let mut successor_at = None;
            loop {
                let successor = async {
                    match successor_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                let accepted = tokio::select! {
                    accepted = listener.accept() => accepted,
                    () = successor => {
                        successor_at = None;
                        held.release();
                        held = claim(&pid_file);
                        continue;
                    }
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let (headers, _) = read_fixture_request(&mut stream).await;
                let line = headers.lines().next().unwrap_or_default();
                let request = line.trim_end_matches(" HTTP/1.1").to_owned();
                let path = request.split('?').next().unwrap_or_default();
                let (status, body) = match path {
                    "GET /api/health" => ("200 OK", r#"{"status":"healthy"}"#),
                    "GET /api/admin/cron/protected-runs" => ("200 OK", r#"{"runs":[]}"#),
                    "GET /api/admin/startup-progress" => ("200 OK", r#"{"done":true}"#),
                    "POST /api/runtime/signed-request/nonce" => {
                        ("200 OK", r#"{"nonce":"fixture-nonce"}"#)
                    }
                    "POST /api/admin/restart" => restart,
                    _ => ("404 Not Found", "{}"),
                };
                if path == "GET /api/health" && replace.swap(false, Ordering::SeqCst) {
                    held.release();
                    held = claim(&pid_file);
                }
                let accepted_restart = replaced && path == "POST /api/admin/restart";
                seen.lock().expect("recorded requests").push(request);
                reply(&mut stream, status, "", body).await;
                if accepted_restart {
                    successor_at = Some(tokio::time::Instant::now() + SUCCESSOR_DELAY);
                }
            }
            drop(held);
        });
        Ok(Self {
            home,
            context,
            requests,
            identity,
            replace_at_health,
            server,
        })
    }

    async fn restart(&self, readiness: Duration) -> anyhow::Result<OperatorOutput> {
        self.restart_with(&[], readiness).await
    }

    async fn restart_with(
        &self,
        arguments: &[String],
        readiness: Duration,
    ) -> anyhow::Result<OperatorOutput> {
        let admitted = run_with_admission(arguments, &self.context, readiness, || None);
        Ok(timeout(Duration::from_secs(20), admitted).await?)
    }

    fn sent(&self, path: &str) -> usize {
        let requests = self.requests.lock().expect("recorded requests");
        requests.iter().filter(|line| line.contains(path)).count()
    }

    fn current(&self) -> Option<CheckedDaemonIdentity> {
        read_checked_daemon(&self.home.path().join("gobby.pid")).expect("fixture singleton")
    }

    /// Nothing outside the restart route touched the daemon.
    fn assert_no_local_change(&self) {
        assert_eq!(self.sent("/api/admin/shutdown"), 0);
        let calls = std::fs::read_to_string(self.home.path().join("gdaemon-calls"))
            .expect("the start was proved");
        assert!(
            calls.lines().all(|call| call == "start-proof"),
            "restart ran another gdaemon command: {calls}"
        );
    }

    /// The same daemon still holds the singleton.
    fn assert_left_running(&self) {
        self.assert_no_local_change();
        assert_eq!(self.current().as_ref(), Some(&self.identity));
    }
}

#[cfg(unix)]
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_proof_stops_nothing() -> anyhow::Result<()> {
    let fixture = Fixture::new(("200 OK", RESTARTING), true).await?;
    std::fs::write(
        fixture.home.path().join("proof-refusal"),
        "Hub schema version mismatch; refusing startup\n",
    )?;
    let output = fixture.restart(READINESS).await?;
    assert_eq!(output.exit, 1, "{}{}", output.stdout, output.stderr);
    assert!(
        output.stderr.contains("Hub schema version mismatch"),
        "{}",
        output.stderr
    );
    assert!(output.stdout.contains(LEFT_ALONE), "{}", output.stdout);
    assert_eq!(fixture.sent("/api/admin/restart"), 0);
    fixture.assert_left_running();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_foreign_listener_never_gets_a_request() -> anyhow::Result<()> {
    const CHILD: &str = "GOBBY_TEST_RESTART_FOREIGN_LISTENER";
    if let Some(directory) = std::env::var_os(CHILD) {
        // Another process listens on the daemon's port and reports any connection.
        let directory = Path::new(&directory);
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port().to_string();
        std::fs::write(directory.join("port.part"), port)?;
        std::fs::rename(directory.join("port.part"), directory.join("port"))?;
        listener.accept()?;
        std::fs::write(directory.join("connected"), "")?;
        return Ok(());
    }
    let fixture = Fixture::new(("200 OK", RESTARTING), false).await?;
    let home = fixture.home.path();
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "command::restart::tests::a_foreign_listener_never_gets_a_request",
        ])
        .env(CHILD, home)
        .kill_on_drop(true)
        .spawn()?;
    let port = timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(port) = std::fs::read_to_string(home.join("port")) {
                return port;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    std::fs::write(
        home.join("bootstrap.yaml"),
        format!("daemon_port: {port}\nbind_host: 127.0.0.1\n"),
    )?;
    let output = fixture.restart(READINESS).await?;
    assert_eq!(output.exit, 1, "{}{}", output.stdout, output.stderr);
    assert!(
        output.stderr.contains("does not belong exclusively"),
        "{}",
        output.stderr
    );
    assert!(!home.join("connected").exists(), "the listener was dialled");
    assert!(child.try_wait()?.is_none(), "the listener ended early");
    fixture.assert_left_running();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_replaced_daemon_is_asked_nothing_more() -> anyhow::Result<()> {
    for arguments in [&[][..], &["--wait".to_owned()], &["--force".to_owned()]] {
        let fixture = Fixture::new(("200 OK", RESTARTING), false).await?;
        fixture.replace_at_health.store(true, Ordering::SeqCst);
        let output = fixture.restart_with(arguments, READINESS).await?;
        assert_eq!(output.exit, 1, "{arguments:?}: {}", output.stdout);
        assert!(
            output.stderr.contains("the daemon identity changed"),
            "{arguments:?}: {}",
            output.stderr
        );
        assert_eq!(fixture.sent("/api/admin/"), 0, "{arguments:?}");
        fixture.assert_no_local_change();
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_full_restart_stops_first_and_records_a_restart() -> anyhow::Result<()> {
    // The fixture has no shutdown route, so the stop is refused and no start may follow.
    let fixture = Fixture::new(("200 OK", RESTARTING), false).await?;
    let output =
        run_with_admission(&["--full".to_owned()], &fixture.context, READINESS, || None).await;
    assert_eq!(output.exit, 1, "{}{}", output.stdout, output.stderr);
    assert_eq!(fixture.sent("/api/admin/shutdown/checked"), 1);
    assert_eq!(fixture.sent("restart_supervisor=true"), 1);
    assert_eq!(fixture.sent("/api/admin/restart?"), 0);
    let calls = std::fs::read_to_string(fixture.home.path().join("gdaemon-calls"))?;
    assert_eq!(calls, "start-proof\n", "a start followed a refused stop");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn without_a_daemon_the_start_is_proved_again() -> anyhow::Result<()> {
    let mut fixture = Fixture::new(("200 OK", RESTARTING), false).await?;
    fixture.server.abort();
    let _ = (&mut fixture.server).await;
    let output = fixture.restart(READINESS).await?;
    // The fixture's gdaemon only proves a start, so the start half cannot finish.
    assert_eq!(output.exit, 1, "{}{}", output.stdout, output.stderr);
    assert!(
        output.stdout.contains("Daemon is not running"),
        "{}",
        output.stdout
    );
    assert_eq!(fixture.sent("/api/admin"), 0);
    let calls = std::fs::read_to_string(fixture.home.path().join("gdaemon-calls"))?;
    assert!(
        calls.starts_with("start-proof\nstart-proof\nstart-proof\n"),
        "two proofs before the stop and the start's own: {calls}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_pending_handoff_refuses_without_wait() -> anyhow::Result<()> {
    let held = r#"{"status":"handoff_pending","message":"A handoff is pending"}"#;
    let fixture = Fixture::new(("409 Conflict", held), false).await?;
    let output = fixture.restart(READINESS).await?;
    assert_eq!(output.exit, 1, "{}{}", output.stdout, output.stderr);
    assert!(output.stderr.contains("use --wait"), "{}", output.stderr);
    assert_eq!(fixture.sent("/api/admin/restart"), 1);
    fixture.assert_left_running();
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn wait_asks_again_until_the_route_accepts() {
    let mut output = OperatorOutput::default();
    let mut attempts = 0;
    let accepted = request(true, &mut output, async || {
        attempts += 1;
        Ok(if attempts < 3 {
            Answer::Held("A handoff is pending".into())
        } else {
            Answer::Accepted {
                backend_pid: Some(7),
            }
        })
    })
    .await;
    assert!(matches!(accepted, Ok(Some(7))));
    assert_eq!(attempts, 3);
    assert_eq!(output.stdout.matches("Waiting: ").count(), 1);
}

#[test]
fn only_an_explicit_null_means_no_worker() {
    let accepted = |body: serde_json::Value| match answer(StatusCode::OK, Some(&body)) {
        Answer::Accepted { backend_pid } => Some(backend_pid),
        Answer::Held(_) | Answer::Refused(_) | Answer::Unconfirmed(_) => None,
    };
    assert_eq!(
        accepted(json!({"status": "restarting", "backend_pid": null})),
        Some(None)
    );
    assert_eq!(
        accepted(json!({"status": "restarting", "backend_pid": 7})),
        Some(Some(7))
    );
    for body in [
        json!({"status": "restarting"}),
        json!({"status": "restarting", "backend_pid": 0}),
        json!({"status": "restarting", "backend_pid": "7"}),
    ] {
        // The daemon has accepted, so the operator must not read a refusal.
        assert!(
            matches!(
                answer(StatusCode::OK, Some(&body)),
                Answer::Unconfirmed(reason)
                    if reason.starts_with("The restart was requested but could not be confirmed")
            ),
            "{body}"
        );
    }
}

#[test]
fn generations_compare_as_numbers() {
    assert!(is_newer("10", "9"));
    assert!(is_newer("18446744073709551617", "18446744073709551616"));
    assert!(!is_newer("9", "9"));
    assert!(!is_newer("9", "10"));
}

#[cfg(unix)]
#[tokio::test]
async fn the_named_worker_must_exit() -> anyhow::Result<()> {
    let mut worker = tokio::process::Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()?;
    let pid = worker.id().expect("worker PID");
    let soon = || tokio::time::Instant::now() + Duration::from_millis(300);
    let running = await_exit(pid, soon()).await;
    assert!(matches!(running, Err(Halt::Unconfirmed(_))));
    worker.kill().await?;
    assert!(await_exit(pid, soon()).await.is_ok());
    Ok(())
}

#[tokio::test]
async fn a_seat_cannot_restart_the_whole_daemon() {
    // The home is absent and the refusal comes before any address or credential is read.
    let home = Path::new("/nonexistent-gobby-home");
    for option in ["--full", "--docker"] {
        let output = run_seat(&[option.to_owned()], home).await;
        assert_eq!(output.exit, 1, "{option}");
        assert!(output.stderr.contains(WHOLE_DAEMON), "{}", output.stderr);
    }
    let both = run_seat(&["--force".to_owned(), "--wait".to_owned()], home).await;
    assert_eq!(both.exit, 2);
}

#[test]
fn a_seat_dials_only_plain_loopback() {
    let address = |url: &str| seat_address(url).map(|address| address.to_string());
    assert_eq!(
        address("http://localhost:60887").as_deref(),
        Some("127.0.0.1:60887")
    );
    assert_eq!(
        address("http://[::1]:60887").as_deref(),
        Some("[::1]:60887")
    );
    for url in [
        "https://127.0.0.1:60887",
        "http://192.0.2.1:60887",
        "http://example.test:60887",
        "127.0.0.1:60887",
    ] {
        assert_eq!(address(url), None, "{url}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_restart_without_a_worker_waits_for_readiness() -> anyhow::Result<()> {
    // The old daemon keeps answering `done` until the new claim, so its readiness proves nothing.
    let fixture = Fixture::new(("200 OK", RESTARTING), true).await?;
    let output = fixture.restart(READINESS).await?;
    assert_eq!(output.exit, 0, "{}{}", output.stdout, output.stderr);
    assert_eq!(fixture.sent("/api/admin/restart"), 1);
    assert!(fixture.sent("/api/admin/startup-progress") >= 1);
    let successor = fixture
        .current()
        .expect("the new daemon holds the singleton");
    assert_ne!(
        successor.generation, fixture.identity.generation,
        "the old daemon's readiness ended the restart"
    );
    fixture.assert_no_local_change();

    // A daemon that never takes a new claim is not a confirmed restart.
    let fixture = Fixture::new(("200 OK", RESTARTING), false).await?;
    let output = fixture.restart(Duration::from_millis(300)).await?;
    assert_eq!(output.exit, 1, "{}{}", output.stdout, output.stderr);
    assert!(
        output.stderr.contains("could not be confirmed"),
        "{}",
        output.stderr
    );
    assert_eq!(fixture.sent("/api/admin/restart"), 1);
    fixture.assert_left_running();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_seat_without_a_readable_record_cannot_confirm_a_restart() -> anyhow::Result<()> {
    const CHILD: &str = "GOBBY_TEST_RESTART_SEAT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        // The seat's own home holds no daemon record.
        let home = tempfile::tempdir()?;
        let context = context(home.path(), std::env::var("GOBBY_DAEMON_URL")?);
        let output = timeout(Duration::from_secs(20), run(&[], &context)).await?;
        let text = format!("{}{}", output.stdout, output.stderr);
        assert!(!text.contains(SIGNATURE), "credential leaked");
        assert_eq!(output.exit, 1, "{text}");
        assert!(
            output
                .stderr
                .contains("requested but could not be confirmed"),
            "{text}"
        );
        assert!(!text.to_ascii_lowercase().contains("fail"), "{text}");
        return Ok(());
    }
    let fixture = Fixture::new(("200 OK", RESTARTING), false).await?;
    let url = fixture.context.daemon_url.as_deref().expect("fixture URL");
    // A subprocess is a spawned seat without changing the environment of other rows.
    let status = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "command::restart::tests::a_seat_without_a_readable_record_cannot_confirm_a_restart",
        ])
        .env(CHILD, "1")
        .env("GOBBY_DAEMON_URL", url)
        .env(
            gobby_core::local_token::AGENT_API_TOKEN_ENV,
            format!("gobby-agent-v1.{PAYLOAD}.{SIGNATURE}"),
        )
        .kill_on_drop(true)
        .status()
        .await?;
    assert!(status.success());
    assert_eq!(fixture.sent("/api/admin/restart"), 1);
    assert_eq!(fixture.sent("/api/admin/shutdown"), 0);
    assert_eq!(fixture.current().as_ref(), Some(&fixture.identity));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_running_shutdown_refuses() -> anyhow::Result<()> {
    for (status, body, reason) in [
        (
            "503 Service Unavailable",
            r#"{"error":"Daemon is shutting down","code":"shutdown_in_progress"}"#,
            "Daemon is shutting down",
        ),
        (
            "200 OK",
            r#"{"status":"already_restarting","message":"Restart already in progress"}"#,
            "Restart already in progress",
        ),
    ] {
        let fixture = Fixture::new((status, body), false).await?;
        let output = fixture.restart(READINESS).await?;
        assert_eq!(output.exit, 1, "{}{}", output.stdout, output.stderr);
        assert!(output.stderr.contains(reason), "{}", output.stderr);
        assert_eq!(fixture.sent("/api/admin/restart"), 1);
        assert_eq!(fixture.sent("/api/admin/startup-progress"), 0);
        fixture.assert_left_running();
    }
    Ok(())
}

//! Only the recorded daemon's own local listener gets a request, and with it the operator key.

use std::net::{IpAddr, Ipv6Addr};
use std::os::unix::fs::PermissionsExt;

use tokio::process::Child;
use tokio::sync::oneshot;

use super::super::super::protected_runs::clear_proved_runs;
use super::super::{local_daemon, prove_serving};
use super::*;

const LISTENER_PROBE: &str = "GOBBY_TEST_STOP_LISTENER_PROBE";
const NO_RUNS: &str = r#"{"runs":[]}"#;
const PENDING: &str = r#"{"status":"handoff_pending"}"#;
const UNREADABLE: &str = "could not inspect the daemon's listener";

/// Runs one of the fixtures below in another process until the child is dropped.
async fn fixture(test: &str, probe: &str, value: &std::ffi::OsStr) -> anyhow::Result<Child> {
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test])
        .env_clear()
        .env("GOBBY_TEST_PROTECT", "1")
        .env(probe, value)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut ready = String::new();
    let mut stderr = BufReader::new(child.stderr.take().context("piped child stderr")?);
    tokio::time::timeout(REQUEST_LIMIT, stderr.read_line(&mut ready)).await??;
    anyhow::ensure!(ready.ends_with("ready\n"), "the fixture did not start");
    Ok(child)
}

#[test]
fn listener_fixture() -> anyhow::Result<()> {
    if let Some(port) = std::env::var_os(LISTENER_PROBE) {
        let port: u16 = port.to_str().context("fixture port")?.parse()?;
        let _listener = TcpListener::bind((Ipv6Addr::LOCALHOST, port))?;
        std::io::Write::write_all(&mut std::io::stderr().lock(), b"listener ready\n")?;
        std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink())?;
    }
    Ok(())
}

/// Has another process listen on the same port, at the other loopback address.
async fn share(port: u16) -> anyhow::Result<Child> {
    let test = "command::stop::tests::listener_proof::listener_fixture";
    fixture(test, LISTENER_PROBE, port.to_string().as_ref()).await
}

fn bootstrap(home: &Path, host: IpAddr, port: u16) -> anyhow::Result<()> {
    let path = home.join("bootstrap.yaml");
    fs::write(
        &path,
        format!("api_key: {CREDENTIAL}\ndaemon_port: {port}\nbind_host: '{host}'\n"),
    )?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// A listener of this process, on the port that the bootstrap file names.
async fn daemon(home: &Path) -> anyhow::Result<(MockListener, OperatorContext, u16)> {
    let (listener, context) = mock(home).await?;
    let port = listener.local_addr()?.port();
    bootstrap(home, Ipv4Addr::LOCALHOST.into(), port)?;
    Ok((listener, context, port))
}

async fn stop(flag: &str, context: &OperatorContext) -> OperatorOutput {
    let arguments: Vec<String> = flag.split_whitespace().map(str::to_owned).collect();
    run_with_admission(&arguments, context, || None).await
}

async fn assert_no_request(listener: &MockListener, case: &str) {
    assert!(
        tokio::time::timeout(NO_REQUEST, listener.accept())
            .await
            .is_err(),
        "{case}: the listener was dialled"
    );
}

fn block_worker() -> (oneshot::Sender<()>, oneshot::Receiver<()>) {
    let (release, released) = oneshot::channel();
    let (started, entered) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = started.send(());
        let _ = released.blocking_recv();
    });
    (release, entered)
}

#[test]
fn an_identity_change_during_listener_inspection_gets_no_shutdown() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?
        .block_on(async {
            let home = tempfile::tempdir()?;
            let (claim, identity) = holder(home.path())?;
            let (listener, context, port) = daemon(home.path()).await?;
            let pid_file = home.path().join("gobby.pid");
            let (_, client) = local_daemon(&context, false).map_err(anyhow::Error::msg)?;
            let mut output = OperatorOutput::default();
            let options = Options::default();
            let mut request = std::pin::pin!(request_stop(
                &context,
                &client,
                &pid_file,
                &identity,
                &options,
                &mut output,
                async || prove_serving(&pid_file, port, &identity).await,
            ));

            let (mut release, entered) = block_worker();
            entered.await?;
            // Drain the request's identity check and then the proof's first read.
            // A queued blocker follows each read on the single blocking worker.
            for _ in 0..2 {
                assert!(futures_util::poll!(request.as_mut()).is_pending());
                let (next, entered) = block_worker();
                drop(release);
                entered.await?;
                release = next;
            }
            // Start the listener inspection, then replace the claim before it can finish.
            assert!(futures_util::poll!(request.as_mut()).is_pending());
            drop(claim);
            let (_replacement, current) = holder(home.path())?;
            assert_ne!(current, identity);
            drop(release);

            let result = tokio::select! {
                result = &mut request => result,
                accepted = listener.accept() => anyhow::bail!("shutdown dialled the listener: {accepted:?}"),
            };
            assert_eq!(
                result.as_ref().map_err(String::as_str),
                Err("the daemon identity changed during the listener check"),
            );
            assert_no_request(&listener, "identity changed during listener inspection").await;
            Ok(())
        })
}

/// Receives a request to `path` that carries the operator key.
async fn receive_keyed(listener: &MockListener, path: &str) -> anyhow::Result<TcpStream> {
    let (request, socket) = receive(listener).await?;
    let line = request.lines().next().unwrap_or_default();
    anyhow::ensure!(line.contains(path), "unexpected request: {line}");
    anyhow::ensure!(request.contains(CREDENTIAL), "the request has no key");
    Ok(socket)
}

fn assert_refused(output: &OperatorOutput, expected: &str, case: &str) {
    assert_eq!(output.exit, 1, "{case}: {}", output.stdout);
    assert!(
        output.stderr.contains(expected),
        "{case}: {}",
        output.stderr
    );
    for text in [&output.stdout, &output.stderr] {
        assert!(!text.contains(CREDENTIAL), "{case}: the key was shown");
    }
}

fn not_exclusive(port: u16, pid: u32) -> String {
    format!("the listener on port {port} does not belong exclusively to daemon PID {pid}")
}

#[tokio::test]
async fn a_foreign_or_shared_listener_is_never_polled() -> anyhow::Result<()> {
    for shared in [false, true] {
        for flag in ["", "--wait", "--force"] {
            let case = format!("shared={shared} {flag}");
            let home = tempfile::tempdir()?;
            let (listener, context, port) = daemon(home.path()).await?;
            let (pid, _claim, _other) = if shared {
                let (claim, identity) = holder(home.path())?;
                (identity.pid, Some(claim), share(port).await?)
            } else {
                let test = "command::stop::tests::daemon_holder_fixture";
                let child = fixture(test, HOLDER_PROBE, home.path().as_os_str()).await?;
                (child.id().context("fixture holder ended")?, None, child)
            };

            refusing_gdaemon(&context)?;
            let output = stop(flag, &context).await;
            assert_no_request(&listener, &case).await;
            let expected = format!("Refusing to stop the daemon: {}", not_exclusive(port, pid));
            assert_refused(&output, &expected, &case);
            assert_no_signal(home.path(), &case);
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_listener_shared_after_the_poll_gets_no_shutdown() -> anyhow::Result<()> {
    for flag in ["", "--force"] {
        let home = tempfile::tempdir()?;
        let (_claim, identity) = holder(home.path())?;
        let (listener, context, port) = daemon(home.path()).await?;
        let server = async {
            let socket = receive_keyed(&listener, PROTECTED_RUNS).await?;
            let other = share(port).await?;
            reply(socket, "200 OK", NO_RUNS).await?;
            Ok::<_, anyhow::Error>(other)
        };
        let (output, server) = tokio::join!(stop(flag, &context), server);
        let _other = server?;
        assert_no_request(&listener, flag).await;
        let expected = format!("Refusing to stop: {}", not_exclusive(port, identity.pid));
        assert_refused(&output, &expected, flag);
    }
    Ok(())
}

#[tokio::test]
async fn every_repeated_shutdown_needs_a_fresh_proof() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (_claim, identity) = holder(home.path())?;
    let (listener, context, port) = daemon(home.path()).await?;
    let server = async {
        let socket = receive_keyed(&listener, PROTECTED_RUNS).await?;
        reply(socket, "200 OK", NO_RUNS).await?;
        let socket = receive_keyed(&listener, SHUTDOWN).await?;
        let other = share(port).await?;
        reply(socket, "409 Conflict", PENDING).await?;
        Ok::<_, anyhow::Error>(other)
    };
    let (output, server) = tokio::join!(stop("--wait", &context), server);
    let _other = server?;
    assert_no_request(&listener, "repeat").await;
    let expected = format!("Refusing to stop: {}", not_exclusive(port, identity.pid));
    assert_refused(&output, &expected, "repeat");
    Ok(())
}

#[tokio::test]
async fn an_unreadable_listener_owner_gets_no_request() -> anyhow::Result<()> {
    for (force, wait) in [(false, false), (false, true), (true, false)] {
        let case = format!("force={force} wait={wait}");
        let home = tempfile::tempdir()?;
        let (_claim, identity) = holder(home.path())?;
        let (listener, context, _) = daemon(home.path()).await?;
        let client = context
            .client()
            .map_err(|error| anyhow::anyhow!(error.message))?;
        let prove = async || Err::<(), String>(UNREADABLE.to_owned());

        let mut lines = Vec::new();
        let clear = clear_proved_runs(&client, prove, force, wait, |line, error| {
            lines.push((line.to_owned(), error));
        })
        .await;
        assert!(!clear, "{case}");
        assert_eq!(
            lines,
            [(format!("Refusing to stop the daemon: {UNREADABLE}"), true)],
            "{case}"
        );
        assert_no_request(&listener, &case).await;

        let options = Options {
            force,
            wait,
            ..Options::default()
        };
        let result = request_stop(
            &context,
            &client,
            &home.path().join("gobby.pid"),
            &identity,
            &options,
            &mut OperatorOutput::default(),
            prove,
        )
        .await;
        assert_no_request(&listener, &case).await;
        assert_eq!(result, Err(UNREADABLE.to_owned()), "{case}");
    }
    Ok(())
}

/// Listens where `configured` leads. Its address reaches this machine, but not as loopback.
async fn outside(home: &Path) -> anyhow::Result<(MockListener, OperatorContext)> {
    let listener = MockListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let configured = format!("http://[::ffff:127.0.0.1]:{port}");
    Ok((listener, context(home, configured)))
}

#[tokio::test]
async fn an_outside_address_is_never_dialled() -> anyhow::Result<()> {
    for host in [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        IpAddr::from(Ipv6Addr::LOCALHOST),
    ] {
        let case = host.to_string();
        let home = tempfile::tempdir()?;
        let (_claim, _) = holder(home.path())?;
        let local = MockListener::bind((host, 0)).await?;
        bootstrap(home.path(), host, local.local_addr()?.port())?;
        let (configured, context) = outside(home.path()).await?;
        let server = async {
            let socket = receive_keyed(&local, PROTECTED_RUNS).await?;
            reply(socket, "200 OK", NO_RUNS).await?;
            let socket = receive_keyed(&local, SHUTDOWN).await?;
            reply(socket, "409 Conflict", PENDING).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (output, server) = tokio::join!(stop("", &context), server);
        assert_no_request(&configured, &case).await;
        server?;
        assert_refused(&output, "a handoff is pending", &case);
    }
    Ok(())
}

/// A `gdaemon` that records its arguments and refuses. A confirmed signal would end in the
/// user's own service manager.
fn refusing_gdaemon(context: &OperatorContext) -> anyhow::Result<()> {
    fs::create_dir(&context.bin_dir)?;
    let gdaemon = context.bin_dir.join("gdaemon");
    fs::write(
        &gdaemon,
        br#"#!/bin/sh
printf '%s\n' "$@" >> "$GOBBY_HOME/arguments"
printf '%s\n' '{"status":"refused","reason":"fixture"}'
"#,
    )?;
    fs::set_permissions(gdaemon, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn assert_no_signal(home: &Path, case: &str) {
    assert!(
        !home.join("arguments").exists(),
        "{case}: gdaemon was asked for a signal"
    );
}

/// Stops a recorded daemon whose configured port has no listener.
async fn stop_without_listener(
    home: &Path,
    flag: &str,
) -> anyhow::Result<(OperatorOutput, CheckedDaemonIdentity)> {
    let (_claim, identity) = holder(home)?;
    let closed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    bootstrap(
        home,
        Ipv4Addr::LOCALHOST.into(),
        closed.local_addr()?.port(),
    )?;
    drop(closed);
    let (configured, context) = outside(home).await?;
    refusing_gdaemon(&context)?;
    let output = stop(flag, &context).await;
    assert_no_request(&configured, flag).await;
    Ok((output, identity))
}

#[tokio::test]
async fn a_daemon_without_a_listener_gets_no_request() -> anyhow::Result<()> {
    for flag in ["", "--wait", "--force --terminals"] {
        let home = tempfile::tempdir()?;
        let (output, _) = stop_without_listener(home.path(), flag).await?;
        assert_refused(&output, "Refusing to stop", flag);
        assert_no_signal(home.path(), flag);
    }
    Ok(())
}

#[tokio::test]
async fn a_forced_stop_without_a_listener_asks_for_the_signal() -> anyhow::Result<()> {
    let flag = "--force";
    let home = tempfile::tempdir()?;
    let (output, identity) = stop_without_listener(home.path(), flag).await?;
    assert_refused(&output, "was not signalled (fixture)", flag);
    let unknown = "proceeding without knowing whether a cron run is active";
    assert!(output.stdout.contains(unknown), "{}", output.stdout);

    let arguments = fs::read_to_string(home.path().join("arguments"))?;
    let arguments: Vec<&str> = arguments.lines().collect();
    assert_eq!(arguments.len(), 4, "{arguments:?}");
    assert_eq!(arguments[..2], ["stop-signal", "--identity"]);
    assert_eq!(
        serde_json::from_str::<CheckedDaemonIdentity>(arguments[2])?,
        identity
    );
    assert_eq!(arguments[3], flag);
    Ok(())
}

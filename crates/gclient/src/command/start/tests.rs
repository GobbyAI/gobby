use std::path::Path;

use serde::Deserialize;

use super::{run, OperatorContext};

fn context(home: &Path) -> OperatorContext {
    OperatorContext {
        config_path: None,
        cwd: home.to_owned(),
        gobby_home: home.to_owned(),
        bin_dir: home.join("bin"),
        search_path: Some(home.join("bin").into_os_string()),
        session: None,
        daemon_url: None,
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
async fn goldens_replay() -> anyhow::Result<()> {
    let golden: Golden = serde_json::from_str(include_str!(
        "../../../../../tests/contracts/v3/cli_v1a_start_unknown_option.json"
    ))?;
    let home = tempfile::tempdir()?;
    let actual = run(&golden.invocation.argv[1..], &context(home.path())).await;
    assert_eq!(actual.exit, golden.response.exit, "{}", actual.stderr);
    assert_eq!(actual.stdout, golden.response.stdout);
    assert_eq!(actual.stderr, golden.response.stderr);
    Ok(())
}

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io::{ErrorKind, Write};
    use std::net::{Ipv4Addr, TcpListener as StdListener};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;

    use anyhow::{ensure, Context, Result};
    use gobby_core::bootstrap::{parse_hub_database_bootstrap, HubDatabaseBootstrap};
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::{interval, timeout, Instant, Interval, MissedTickBehavior};

    use super::super::{launch, start};
    use super::{context, run, OperatorContext};

    const SEAT_PROBE: &str = "GOBBY_TEST_START_SEAT_PROBE";
    const SERVE_PROBE: &str = "GOBBY_TEST_START_SERVE_PROBE";
    const SERVE_CHILD: &str = "GOBBY_TEST_START_SERVE_CHILD";
    const DIRECT_TEST: &str = "command::start::tests::unix::a_direct_start_waits_for_the_record";
    const WAIT: Duration = Duration::from_secs(8);
    const SEAT_REFUSAL: &str = concat!(
        "spawned_agent_refused: spawned agents may not stop or start the daemon; ",
        "activation follows the configured owner"
    );

    fn executable(path: &Path, script: &str) -> Result<()> {
        fs::write(path, script)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    fn bootstrap(path: &Path, body: &str, mode: u32) -> Result<()> {
        fs::write(path, body)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    struct FakeDaemon {
        home: TempDir,
        context: OperatorContext,
    }

    impl FakeDaemon {
        fn new() -> Result<Self> {
            let home = tempfile::tempdir()?;
            let context = context(home.path());
            fs::create_dir(&context.bin_dir)?;
            fs::write(home.path().join("fixture-start-home"), [])?;
            let executable_path = std::env::current_exe()?;
            let executable_path = executable_path
                .to_str()
                .context("test binary path is UTF-8")?
                .replace('\'', "'\"'\"'");
            let script = format!(
                r#"#!/bin/sh
test -f "$GOBBY_HOME/fixture-start-home" || exit 90
case "$1" in
    start-proof)
        if test -f "$GOBBY_HOME/proof-refusal"; then
            /bin/cat "$GOBBY_HOME/proof-refusal" >&2
            exit 1
        fi
        if test -f "$GOBBY_HOME/cold-start"; then
            test "$2" = --local-only && test "$3" = --checkout || exit 93
            : > "$GOBBY_HOME/local-proof"
        fi
        ;;
    managed-services)
        if test "$2" = start; then
            test "$#" = 6 && test "$3" = --verify-start-srt && test "$4" = --require-schema-owner &&
                test "$5" = --assets && test "$6" = "$GOBBY_HOME/services" || exit 96
            if test -f "$GOBBY_HOME/cold-start"; then
                test -f "$GOBBY_HOME/local-proof" || exit 94
            fi
            : > "$GOBBY_HOME/services-started"
            if test -f "$GOBBY_HOME/srt-helper-missing"; then
                printf 'Managed SRT sandbox preflight failed: fixture helper is missing\n' >&2
                exit 1
            fi
        fi
        printf '{{"outcome":"skipped","detail":"fixture services"}}\n'
        ;;
    status-read)
        : > "$GOBBY_HOME/status-read"
        if test -f "$GOBBY_HOME/exposure"; then
            printf '{{"exposures":{{"ui":{{"mode":"tailnet","port":8443}},"mcp":null}}}}\n'
        else
            printf '{{"exposures":{{"ui":null,"mcp":null}}}}\n'
        fi
        ;;
    serve)
        if test -f "$GOBBY_HOME/cold-start"; then
            test -f "$GOBBY_HOME/services-started" || exit 95
        fi
        : > "$GOBBY_HOME/serve-entered"
        if test -f "$GOBBY_HOME/simulated-schema-mismatch"; then
            printf 'Hub schema version mismatch; refusing startup\n'
            exit 1
        fi
        if test "${{GOBBY_BACKEND_COMMAND+x}}" = x; then
            printf 'legacy command leaked into child\n'
            exit 92
        fi
        if test -f "$GOBBY_HOME/exit-early"; then
            printf 'fixture daemon boot diagnostic\n'
            printf 'postgresql://fixture-user:fixture-pass@fixture-db.invalid:5432/db\n'
            printf 'token=fixture-secret-marker\n'
            exit 9
        fi
        {SERVE_CHILD}=1 exec '{executable_path}' --exact '{DIRECT_TEST}'
        ;;
    *) exit 91 ;;
esac
"#
            );
            executable(&context.bin_dir.join("gdaemon"), &script)?;
            Ok(Self { home, context })
        }

        fn path(&self, name: &str) -> PathBuf {
            self.home.path().join(name)
        }

        fn no_launch(&self) {
            assert!(!self.path("services-started").exists());
            assert!(!self.path("serve-entered").exists());
            assert!(!self.path("gobby.pid").exists());
        }

        async fn front_door(&self) -> Result<(TcpListener, HubDatabaseBootstrap)> {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let address = listener.local_addr()?;
            let bootstrap = parse_hub_database_bootstrap(&format!(
                "daemon_port: {}\nbind_host: 127.0.0.1\n",
                address.port()
            ))?
            .context("fixture bootstrap")?;
            Ok((listener, bootstrap))
        }

        fn let_child_bind(&self, port: TcpListener) -> Result<()> {
            let address = port.local_addr()?;
            drop(port);
            fs::write(self.path("readiness-port"), address.port().to_string())?;
            Ok(())
        }
    }

    impl Drop for FakeDaemon {
        fn drop(&mut self) {
            let _ = fs::write(self.path("release-fixture"), []);
        }
    }

    #[tokio::test]
    async fn refusals_launch_nothing() -> Result<()> {
        let fixture = FakeDaemon::new()?;
        let path = fixture.path("bootstrap.yaml");

        bootstrap(&path, "bind_host: 127.0.0.1\n", 0o644)?;
        let actual = start(&[], &fixture.context, true).await;
        assert_eq!(actual.exit, 1, "{}", actual.stderr);
        assert!(actual.stderr.contains("0600"), "{}", actual.stderr);
        fixture.no_launch();

        bootstrap(
            &path,
            "datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:39391\n",
            0o600,
        )?;
        let actual = start(&[], &fixture.context, true).await;
        assert_eq!(actual.exit, 1, "{}", actual.stderr);
        assert!(
            actual.stderr.to_lowercase().contains("node"),
            "{}",
            actual.stderr
        );
        fixture.no_launch();

        bootstrap(&path, "bind_host: 127.0.0.1\n", 0o600)?;
        fs::write(
            fixture.path("proof-refusal"),
            "Refusing to start the Gobby daemon from linked worktree fixture\n",
        )?;
        let actual = start(&[], &fixture.context, true).await;
        assert_eq!(actual.exit, 1, "{}", actual.stderr);
        assert!(
            actual.stderr.contains("linked worktree fixture"),
            "{}",
            actual.stderr
        );
        fixture.no_launch();

        fs::remove_file(fixture.path("proof-refusal"))?;
        let actual = start(&[], &fixture.context, true).await;
        assert_eq!(actual.exit, 1, "{}", actual.stderr);
        for dependency in ["Git", "Node.js", "Impeccable"] {
            assert!(
                actual.stderr.contains(dependency),
                "missing diagnostic for {dependency}: {}",
                actual.stderr
            );
        }
        fixture.no_launch();
        Ok(())
    }

    #[test]
    fn only_the_caller_function_skips_admission() -> Result<()> {
        if std::env::var_os(SEAT_PROBE).is_some() {
            let home = std::env::current_dir()?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let context = context(&home);
            let normal = runtime.block_on(run(&[], &context));
            assert_eq!(normal.exit, 1, "{}", normal.stderr);
            assert!(normal.stderr.contains(SEAT_REFUSAL), "{}", normal.stderr);
            for flag in ["--after-own-stop", "--start-after-own-stop"] {
                let rejected = runtime.block_on(run(&[flag.into()], &context));
                assert_eq!(rejected.exit, 2, "{}", rejected.stderr);
                assert!(rejected.stderr.contains(flag), "{}", rejected.stderr);
            }
            let after_stop = runtime.block_on(start(&[], &context, true));
            assert_eq!(after_stop.exit, 1, "{}", after_stop.stderr);
            assert!(
                after_stop.stderr.contains("bootstrap.yaml")
                    && !after_stop.stderr.contains(SEAT_REFUSAL),
                "{}",
                after_stop.stderr
            );
            return Ok(());
        }

        for marker in [
            "GOBBY_AGENT_RUN_ID",
            "GOBBY_MANAGED_EXECUTION_ID",
            "GOBBY_MANAGED_EXECUTION_BOOTSTRAP",
            gobby_core::local_token::AGENT_API_TOKEN_ENV,
        ] {
            let fixture = FakeDaemon::new()?;
            let listener = StdListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            listener.set_nonblocking(true)?;
            let child = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "command::start::tests::unix::only_the_caller_function_skips_admission",
                ])
                .env_clear()
                .env("HOME", fixture.home.path())
                .env("GOBBY_HOME", fixture.home.path())
                .env(
                    "GOBBY_DAEMON_URL",
                    format!("http://{}", listener.local_addr()?),
                )
                .env("GOBBY_TEST_PROTECT", "1")
                .env("START_AFTER_OWN_STOP", "1")
                .env("GOBBY_START_AFTER_OWN_STOP", "1")
                .env(marker, "fixture-seat")
                .env(SEAT_PROBE, "1")
                .current_dir(fixture.home.path())
                .output()?;
            fixture.no_launch();
            assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
            let stdout = String::from_utf8(child.stdout)?;
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{marker}: {stdout}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_direct_start_waits_for_the_record() -> Result<()> {
        // The fake gdaemon uses this entry to own a real PID reservation and listener.
        if std::env::var_os(SERVE_CHILD).is_some() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            return runtime.block_on(serve_fixture());
        }
        if std::env::var_os(SERVE_PROBE).is_none() {
            let child = Command::new(std::env::current_exe()?)
                .args(["--exact", DIRECT_TEST])
                .env("GOBBY_TEST_PROTECT", "1")
                .env("GOBBY_BACKEND_COMMAND", "[\"legacy synthetic worker\"]")
                .env("GOBBY_DAEMON_URL", "http://127.0.0.1:1")
                .env(SERVE_PROBE, "1")
                .output()?;
            let stdout = String::from_utf8(child.stdout)?;
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return Ok(());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let fixture = FakeDaemon::new()?;
            let (listener, bootstrap) = fixture.front_door().await?;
            let context = fixture.context.clone();
            let mut pending =
                tokio::spawn(async move { launch(&context, &bootstrap, false).await });

            timeout(WAIT, async {
                let mut phases = fixture_ticks();
                while !fixture.path("serve-entered").exists() {
                    assert!(!pending.is_finished(), "start returned before launching");
                    phases.tick().await;
                }
            })
            .await?;
            assert!(!fixture.path("gobby.pid").exists());
            assert!(timeout(Duration::from_millis(150), &mut pending)
                .await
                .is_err());
            assert!(timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err());

            let pid_file = fixture.path("gobby.pid");
            fs::write(fixture.path("allow-pid-only"), [])?;
            timeout(WAIT, async {
                let mut phases = fixture_ticks();
                while !pid_file.is_file() {
                    assert!(
                        !pending.is_finished(),
                        "start returned before the PID-only phase"
                    );
                    phases.tick().await;
                }
            })
            .await?;
            assert!(matches!(
                gobby_core::pid_file::probe_daemon_lock(&pid_file)?,
                gobby_core::pid_file::ProbeState::LiveReservation
            ));
            assert!(
                timeout(Duration::from_millis(150), &mut pending)
                    .await
                    .is_err(),
                "start returned with only the child PID"
            );
            assert!(
                timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err(),
                "start probed readiness before the child adopted the reservation"
            );

            fixture.let_child_bind(listener)?;
            fs::write(fixture.path("allow-record"), [])?;
            timeout(WAIT, async {
                let mut phases = fixture_ticks();
                while !fixture.path("readiness-polled").exists() {
                    assert!(!pending.is_finished(), "start returned before readiness");
                    phases.tick().await;
                }
            })
            .await?;
            assert!(fixture.path("gobby.pid").is_file());
            assert!(!pending.is_finished(), "start returned before readiness");
            fs::write(fixture.path("readiness-done"), [])?;
            let actual = timeout(WAIT, pending).await??;
            assert_eq!(actual.exit, 0, "{}", actual.stderr);
            assert!(fixture.path("status-read").is_file());
            Ok(())
        })
    }

    #[tokio::test]
    async fn an_early_exit_is_a_failed_start() -> Result<()> {
        let fixture = FakeDaemon::new()?;
        let (_listener, bootstrap) = fixture.front_door().await?;
        fs::write(fixture.path("exit-early"), [])?;

        let actual = timeout(WAIT, launch(&fixture.context, &bootstrap, false)).await?;
        assert_eq!(actual.exit, 1, "{}", actual.stderr);
        assert!(
            actual.stderr.to_lowercase().contains("exited"),
            "{}",
            actual.stderr
        );
        assert!(
            actual.stderr.contains("fixture daemon boot diagnostic"),
            "{}",
            actual.stderr
        );
        for secret in [
            "fixture-pass",
            "fixture-db.invalid",
            "fixture-secret-marker",
        ] {
            assert!(
                !actual.stderr.contains(secret),
                "startup log exposed {secret}"
            );
        }
        assert!(fixture.path("serve-entered").is_file());
        assert!(!fixture.path("status-read").exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_exposure_only_warns() -> Result<()> {
        let fixture = FakeDaemon::new()?;
        let (listener, bootstrap) = fixture.front_door().await?;
        fixture.let_child_bind(listener)?;
        fs::write(fixture.path("allow-record"), [])?;
        fs::write(fixture.path("readiness-done"), [])?;
        fs::write(fixture.path("exposure"), [])?;
        executable(
            &fixture.context.bin_dir.join("tailscale"),
            "#!/bin/sh\nprintf 'fixture tailscale failed\\n' >&2\nexit 1\n",
        )?;

        let actual = timeout(WAIT, launch(&fixture.context, &bootstrap, false)).await?;
        assert_eq!(actual.exit, 0, "{}", actual.stderr);
        assert!(
            actual.stderr.to_lowercase().contains("warning"),
            "{}",
            actual.stderr
        );
        assert!(
            actual
                .stderr
                .contains("tailscale command failed: exit code 1"),
            "{}",
            actual.stderr
        );
        assert!(
            !actual.stderr.contains("fixture tailscale failed"),
            "{}",
            actual.stderr
        );
        assert!(fixture.path("status-read").is_file());
        Ok(())
    }

    async fn cold_start_fixture() -> Result<(FakeDaemon, TcpListener, StdListener)> {
        let fixture = FakeDaemon::new()?;
        let (listener, _) = fixture.front_door().await?;
        let unavailable_hub = StdListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        unavailable_hub.set_nonblocking(true)?;
        let path = fixture.path("bootstrap.yaml");
        let port = listener.local_addr()?.port();
        let hub = unavailable_hub.local_addr()?;
        bootstrap(
            &path,
            &format!("daemon_port: {port}\ndatabase_url: postgresql://{hub}/fixture\n"),
            0o600,
        )?;
        fs::write(fixture.path("cold-start"), [])?;
        Ok((fixture, listener, unavailable_hub))
    }

    #[tokio::test]
    async fn a_cold_start_brings_up_services_before_launch() -> Result<()> {
        let (fixture, listener, hub) = cold_start_fixture().await?;
        fixture.let_child_bind(listener)?;
        fs::write(fixture.path("allow-record"), [])?;
        fs::write(fixture.path("readiness-done"), [])?;
        let actual = timeout(
            WAIT,
            super::super::start_on_host(&[], &fixture.context, true, |_| Vec::new()),
        )
        .await?;
        assert_eq!(actual.exit, 0, "{}", actual.stderr);
        assert!(fixture.path("local-proof").is_file());
        assert!(fixture.path("services-started").is_file());
        assert!(fixture.path("status-read").is_file());
        assert_eq!(hub.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        Ok(())
    }

    #[tokio::test]
    async fn a_schema_refusal_follows_managed_service_start() -> Result<()> {
        let (fixture, _listener, hub) = cold_start_fixture().await?;
        fs::write(fixture.path("simulated-schema-mismatch"), [])?;
        let actual = timeout(
            WAIT,
            super::super::start_on_host(&[], &fixture.context, true, |_| Vec::new()),
        )
        .await?;
        assert_eq!(actual.exit, 1, "{}", actual.stderr);
        assert!(
            actual.stderr.contains("Hub schema version mismatch"),
            "{}",
            actual.stderr
        );
        assert!(fixture.path("local-proof").is_file());
        assert!(fixture.path("services-started").is_file());
        assert!(fixture.path("serve-entered").is_file());
        assert!(!fixture.path("status-read").exists());
        assert_eq!(hub.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        Ok(())
    }

    #[tokio::test]
    async fn enabled_srt_must_verify_before_launch() -> Result<()> {
        let (fixture, _listener, hub) = cold_start_fixture().await?;
        fs::write(fixture.path("srt-helper-missing"), [])?;
        let actual = timeout(
            WAIT,
            super::super::start_on_host(&[], &fixture.context, true, |_| Vec::new()),
        )
        .await?;
        assert_eq!(actual.exit, 1, "{}", actual.stderr);
        assert!(
            actual
                .stderr
                .contains("Managed SRT sandbox preflight failed"),
            "{}",
            actual.stderr
        );
        assert!(fixture.path("services-started").is_file());
        assert!(!fixture.path("serve-entered").exists());
        assert!(!fixture.path("status-read").exists());
        assert_eq!(hub.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        Ok(())
    }

    #[tokio::test]
    async fn another_listener_cannot_confirm_startup() -> Result<()> {
        let (fixture, listener, _hub) = cold_start_fixture().await?;
        fs::remove_file(fixture.path("cold-start"))?;
        fs::write(fixture.path("allow-record"), [])?;
        let path = fixture.path("bootstrap.yaml");
        let body = fs::read_to_string(&path)?;
        bootstrap(
            &path,
            &format!("{body}api_key: fixture-startup-key\n"),
            0o600,
        )?;
        assert_eq!(
            gobby_core::local_token::read_api_key_at(&fixture.context.gobby_home)?,
            "fixture-startup-key"
        );
        let bootstrap = gobby_core::bootstrap::private::read(&path)?;

        // The fixture child adopts the reservation, but only this process owns the HTTP port.
        let actual = timeout(WAIT, async {
            let start = launch(&fixture.context, &bootstrap, false);
            tokio::pin!(start);
            tokio::select! {
                actual = &mut start => Ok::<_, anyhow::Error>(actual),
                answered = answer(&listener, true) => {
                    answered?;
                    Ok(start.await)
                }
            }
        })
        .await??;
        assert_eq!(actual.exit, 1, "{}", actual.stdout);
        assert!(
            actual.stderr.contains("readiness listener"),
            "{}",
            actual.stderr
        );
        assert!(fixture.path("serve-entered").is_file());
        assert!(!fixture.path("status-read").exists());
        assert!(timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn readiness_timeout_leaves_the_adopted_daemon_running() -> Result<()> {
        let fixture = FakeDaemon::new()?;
        let (port, bootstrap) = fixture.front_door().await?;
        drop(port);
        fs::write(fixture.path("allow-record"), [])?;
        let mut output = super::super::OperatorOutput::default();
        let daemon = fixture
            .context
            .gdaemon()
            .map_err(|error| anyhow::anyhow!(error.message))?;
        let result = timeout(
            WAIT,
            super::super::direct::launch(
                daemon.path(),
                &fixture.context,
                &bootstrap,
                false,
                Duration::from_millis(250),
                &mut output,
            ),
        )
        .await?;
        let reason = result.expect_err("a daemon without a listener cannot be ready");
        super::super::fail(&mut output, &reason);
        assert_eq!(output.exit, 1);
        assert!(
            output.stderr.contains("readiness timed out"),
            "{}",
            output.stderr
        );
        let pid_file = fixture.path("gobby.pid");
        let identity = gobby_core::pid_file::read_checked_daemon(&pid_file)?
            .context("timed-out daemon still owns the singleton")?;
        assert!(output.stderr.contains(&format!("PID {}", identity.pid)));
        assert!(output.stderr.contains("gobby status"));
        assert!(!fixture.path("status-read").exists());
        Ok(())
    }

    async fn answer(listener: &TcpListener, done: bool) -> Result<()> {
        let (mut stream, _) = timeout(WAIT, listener.accept()).await??;
        let mut request = Vec::new();
        let mut chunk = [0; 1024];
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let count = timeout(WAIT, stream.read(&mut chunk)).await??;
            ensure!(
                count > 0 && request.len() < 16384,
                "incomplete startup request"
            );
            request.extend_from_slice(&chunk[..count]);
        }
        let request = String::from_utf8(request)?;
        ensure!(
            request.starts_with("GET /api/admin/startup-progress "),
            "unexpected startup probe"
        );
        assert!(
            !request.lines().any(|line| {
                line.split_once(':')
                    .is_some_and(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            }),
            "startup progress received an Authorization header"
        );
        let body = format!(r#"{{"done":{done}}}"#);
        stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
        Ok(())
    }

    fn fixture_ticks() -> Interval {
        let mut ticks = interval(Duration::from_millis(10));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ticks
    }

    async fn serve_fixture() -> Result<()> {
        let home = PathBuf::from(std::env::var_os("GOBBY_HOME").context("fixture GOBBY_HOME")?);
        ensure!(home.join("fixture-start-home").is_file());
        ensure!(std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"));
        let deadline = Instant::now() + 2 * WAIT;
        let pid_file = home.join("gobby.pid");
        let mut phases = fixture_ticks();
        while !home.join("allow-record").is_file() {
            if !home.is_dir()
                || home.join("release-fixture").is_file()
                || Instant::now() >= deadline
            {
                return Ok(());
            }
            if home.join("allow-pid-only").is_file() && !pid_file.exists() {
                // Model a PID file written before the production reservation is adopted.
                let staged_pid = home.join("fixture-pid");
                fs::write(&staged_pid, std::process::id().to_string())?;
                fs::rename(staged_pid, &pid_file)?;
            }
            phases.tick().await;
        }
        let _claim = gobby_core::pid_file::claim_from_environment(&pid_file)?
            .context("fixture adopted its exact launch reservation")?;
        std::io::stdout().flush()?;
        let _listener = if home.join("readiness-port").is_file() {
            let port: u16 = fs::read_to_string(home.join("readiness-port"))?.parse()?;
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
            timeout(WAIT, async {
                loop {
                    let done = home.join("readiness-done").is_file();
                    answer(&listener, done).await?;
                    fs::write(home.join("readiness-polled"), [])?;
                    if done {
                        return Ok::<_, anyhow::Error>(());
                    }
                }
            })
            .await??;
            Some(listener)
        } else {
            None
        };
        while home.is_dir() && !home.join("release-fixture").is_file() && Instant::now() < deadline
        {
            phases.tick().await;
        }
        Ok(())
    }
}

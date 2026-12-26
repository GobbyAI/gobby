#![cfg(unix)]

use anyhow::{Context, Result, ensure};
use futures_util::FutureExt;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_daemon::lifecycle::shutdown_intent::{ExitReadHold, Intent, IntentMarker};
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::{
    lease::{ActiveDaemonLease, LeaseMode, NamedLock},
    lifecycle::{
        backend::{
            BackendConfig, BackendStatus, BackendSupervisor, HEARTBEAT_LOCK_LIMIT, SupervisorExit,
            crash_delay,
        },
        pid_file::{Role, claim_pid_file},
        stop::budget,
        worker_handshake::RunnerMode,
    },
};
use gobby_terminals::write_api::WriteRefused;
use gobby_test_support::hub_guard::TEST_HUB_PORTS;

use serde_json::json;
use std::fs;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::common::fixture_isolation::{BACKEND_COMMAND, isolated_command};
use super::lease::lost_mark::{MARKED_FIRST, Parked};
use super::lease::{LIFETIME_OPEN, hub_lock};
use super::native_ws_transport::OpenSocket;

#[path = "lifecycle/lease_heartbeat.rs"]
mod lease_heartbeat;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::bootstrap::{HubDatabaseBootstrap, RouteBackend, RunMode};
use gobby_core::family::lifecycle::{Activation, HookError, StopFailure, StopMode};
use gobby_core::family::{ConfigEpoch, Extensions, FramePublisher, PublishRefused};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::write_fence::StaleAuthority;
use gobby_daemon::family_start::{ConfigEpochSource, PrepareInputs, prepare};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::routes::terminal_route_latch;
use gobby_daemon::lease::LeaseState;
use gobby_daemon::state::RuntimeState;
use gobby_daemon::websocket::transport::NativeWs;
use std::collections::BTreeMap;
use std::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedReceiver;

/// The repo's synced `.venv`. A cold managed env makes `uv run` sync the whole project inside
/// the test deadline.
fn repo_venv() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv")
}

fn backend_argv(script: &str) -> Result<String> {
    // `uv run` is another process plus project discovery on every start. That
    // startup, with the interpreter and the gobby import, is what stretches
    // under host load. The synced venv interpreter imports gobby on its own.
    let python = repo_venv().join("bin").join("python");
    let python = python.to_str().context("venv python path is not utf-8")?;
    serde_json::to_string(&[python, "-c", script]).context("encode backend argv")
}

fn backend_config(home: &Path, argv: &str) -> Result<BackendConfig> {
    let mut config = BackendConfig::from_command_json(home, Some(argv))?;
    config.environment.insert(
        "UV_PROJECT_ENVIRONMENT".into(),
        repo_venv().into_os_string(),
    );
    // The environment is already seeded; a child must never sync protected files.
    config.environment.insert("UV_NO_SYNC".into(), "1".into());
    Ok(config)
}

fn marked_worker_environment() -> Result<impl FnOnce(&mut BackendConfig)> {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let pythonpath = std::env::join_paths([
        crate_dir.join("tests/fixtures"),
        crate_dir.join("../../src"),
    ])?;
    Ok(move |config: &mut BackendConfig| {
        config.environment.insert("PYTHONPATH".into(), pythonpath);
        config
            .environment
            .insert("GOBBY_TEST_PROTECT".into(), "1".into());
    })
}

#[test]
fn backend_argv_execs_the_venv_python() -> Result<()> {
    let parsed: Vec<String> = serde_json::from_str(&backend_argv("pass")?)?;
    let python = repo_venv().join("bin").join("python");
    assert_eq!(
        parsed,
        vec![
            python
                .to_str()
                .context("venv python path is not utf-8")?
                .to_owned(),
            "-c".into(),
            "pass".into(),
        ]
    );
    Ok(())
}

struct TestDb {
    admin: Client,
    url: String,
    schema: String,
}

impl TestDb {
    fn pool(&self) -> Result<Arc<Pool>> {
        Ok(Arc::new(Pool::build(
            &self.url,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-lifecycle-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?))
    }

    fn lease(&self, machine: &str) -> Result<ActiveDaemonLease> {
        ActiveDaemonLease::new(self.pool()?, machine, "lifecycle-test", LeaseMode::Hub)
    }

    async fn supervisor_for_mode(
        &self,
        home: &Path,
        script: &str,
        mode: RunnerMode,
        tune: impl FnOnce(&mut BackendConfig),
    ) -> Result<BackendSupervisor> {
        let mut lease = self.lease("supervisor")?;
        ensure!(lease.try_acquire().await?, "fixture must hold lease");
        let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)?
            .ok_or_else(|| anyhow::anyhow!("fixture PID claim unavailable"))?;
        let argv = backend_argv(script)?;
        let mut config = backend_config(home, &argv)?;
        config
            .environment
            .insert("HOME".into(), home.as_os_str().to_owned());
        config.drain_timeout = TERM_GRACE;
        config.heartbeat_interval = Duration::from_millis(100);
        // Under fleet load a backend can take seconds to exit on its own. A short
        // grace drains it mid-exit; the lingering test sets 100ms to cover that path.
        config.exit_grace = Duration::from_secs(5);
        config.report_interval = Duration::from_secs(60);
        tune(&mut config);
        Ok(BackendSupervisor::with_runner(
            Some(Arc::new(NamedLock::new(lease))),
            claim,
            config,
            mode,
        ))
    }

    async fn marked_supervisor_with(
        &self,
        home: &Path,
        script: &str,
        tune: impl FnOnce(&mut BackendConfig),
    ) -> Result<BackendSupervisor> {
        let configure_fixture = marked_worker_environment()?;
        self.supervisor_for_mode(home, script, RunnerMode::Rust, |config| {
            configure_fixture(config);
            tune(config);
        })
        .await
    }
}

async fn database_case(case: impl AsyncFnOnce(&TestDb) -> Result<()>) -> Result<()> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL unset; skipping isolated PostgreSQL lifecycle test");
        return Ok(());
    };
    let mut config: tokio_postgres::Config = url.parse()?;
    ensure!(
        config.get_dbname() == Some("gobby_test")
            && config.get_hosts() == [tokio_postgres::config::Host::Tcp("127.0.0.1".into())]
            && matches!(config.get_ports(), [port] if TEST_HUB_PORTS.contains(port))
            && std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"),
        "lifecycle tests require protected isolated test hub"
    );
    config.application_name(format!("gdaemon-lifecycle-fixture:{}", std::process::id()));
    let (admin, connection) = config.connect(NoTls).await?;
    let driver = tokio::spawn(connection);
    // The lock is shared with every worktree's lease and lifecycle runs on this hub, and a
    // waiter queues behind whole test bodies from those runs. The bound must outlast several
    // of them, so it is a hang guard, not a fairness budget.
    super::lease::lock_fixture_key(&admin, Duration::from_secs(300)).await?;
    // Armed only after the lock is held, so a waiter's own timeout still covers the queue.
    let _watchdog = hub_lock::arm(hub_lock::HOLD_DEADLINE);
    let schema = format!("test_rust_lifecycle_{}", Uuid::new_v4().simple());
    admin
        .batch_execute(&format!(
            "CREATE SCHEMA {schema}; CREATE TABLE {schema}.deployment_runtime \
        (deployment_token text PRIMARY KEY, fencing_epoch bigint NOT NULL, \
        grant_signing_secret text NOT NULL, epoch_updated_at timestamptz NOT NULL)"
        ))
        .await?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let db = TestDb {
        admin,
        schema: schema.clone(),
        url: format!("{url}{separator}options=-csearch_path%3D{schema}"),
    };
    let outcome = std::panic::AssertUnwindSafe(case(&db)).catch_unwind().await;
    let cleanup = db
        .admin
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await;
    drop(db);
    driver.abort();
    match outcome {
        Ok(result) => {
            cleanup?;
            result
        }
        Err(panic) => {
            if let Err(error) = cleanup {
                eprintln!("cleanup: {error}");
            }
            std::panic::resume_unwind(panic)
        }
    }
}

/// A status can follow a backend launch, so the bound is the hang guard of [`wait_for_file`].
async fn wait_for_status(
    state: &mut watch::Receiver<BackendStatus>,
    predicate: impl Fn(&BackendStatus) -> bool,
) -> Result<BackendStatus> {
    timeout(Duration::from_secs(60), async {
        loop {
            let current = state.borrow_and_update().clone();
            if predicate(&current) {
                return Ok(current);
            }
            state.changed().await?;
        }
    })
    .await?
}

struct AbortOnDrop(tokio::task::AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The peer must build its pool, acquire the lease, claim its PID file and start a `uv run`
/// backend before any file appears. That chain runs under the same host load as the rest of
/// the suite, so the bound is a hang guard sized for it, and the error names the awaited file.
async fn wait_for_file(path: &Path) -> Result<String> {
    timeout(Duration::from_secs(60), async {
        loop {
            match tokio::fs::read_to_string(path).await {
                Ok(value) if !value.is_empty() => return Ok(value),
                Ok(_) => sleep(Duration::from_millis(10)).await,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    sleep(Duration::from_millis(10)).await
                }
                Err(error) => return Err(error.into()),
            }
        }
    })
    .await
    .with_context(|| format!("waiting for {}", path.display()))?
}

#[tokio::test]
async fn start_refusal_is_not_respawned() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let script = "import os,pathlib,sys; p=pathlib.Path(os.environ['GOBBY_HOME'])/'starts'; p.write_text(p.read_text()+'x' if p.exists() else 'x'); print('schema mismatch',file=sys.stderr); sys.exit(78)";
        let mut supervisor = db.supervisor_for_mode(home.path(), script, RunnerMode::Rust, |_| {}).await?;
        let (_shutdown, rx) = watch::channel(false);
        assert_eq!(timeout(Duration::from_secs(10), supervisor.run(rx.clone())).await??,
            SupervisorExit::Refused);
        assert_eq!(*supervisor.subscribe().borrow(), BackendStatus::Refused { reason: EXIT_78_REASON.into() });
        assert_eq!(fs::read_to_string(home.path().join("starts"))?, "x");
        assert_eq!(supervisor.run(rx).await?, SupervisorExit::Refused);
        assert_eq!(fs::read_to_string(home.path().join("starts"))?, "x");
        assert!(claim_pid_file(&home.path().join("gobby.pid"), Role::Maintenance)?.is_none(),
            "refused supervisor keeps machine-local PID claim");
        Ok(())
    }).await
}

/// The public reason of a backend that exited with status 78, whatever it printed.
const EXIT_78_REASON: &str = "backend exited with status 78; see the daemon log";

#[tokio::test]
async fn exit_78_refusal_serves_no_child_output_before_authentication() -> Result<()> {
    const CHILD_LINE: &str = "refused: /fixture/private/marker.yaml";
    database_case(async |db| {
        let home = TempDir::new()?;
        let script = format!("import sys; print('{CHILD_LINE}', file=sys.stderr); sys.exit(78)");
        let mut supervisor = db
            .supervisor_for_mode(home.path(), &script, RunnerMode::Rust, |_| {})
            .await?;
        let (_shutdown, rx) = watch::channel(false);
        assert_eq!(
            timeout(Duration::from_secs(10), supervisor.run(rx)).await??,
            SupervisorExit::Refused
        );

        let door = super::startup_sequence::door_over(supervisor.subscribe());
        let path = "/api/refusal-fixture";
        let get = Request::get(path).body(Body::empty())?;
        let preflight = Request::options(path)
            .header("origin", "http://localhost:5173")
            .header("access-control-request-method", "GET")
            .body(Body::empty())?;
        for (name, request) in [("request", get), ("preflight", preflight)] {
            let (status, _headers, body) = super::front_door::door_answer(&door, request).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{name}");
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body)?,
                json!({"error": "backend_refused", "status": "unavailable", "backend": {
                    "state": "refused", "refusal": EXIT_78_REASON, "target": "127.0.0.1:1"
                }}),
                "{name}"
            );
        }
        Ok(())
    })
    .await
}

/// The refusal points to the daemon log, so the child's own line must still be there. The daemon
/// writes it to its stderr, which only a separate process can show.
#[test]
fn exit_78_child_line_still_reaches_the_daemon_stderr() -> Result<()> {
    if std::env::var_os("DATABASE_URL").is_none() {
        eprintln!("DATABASE_URL unset; skipping isolated PostgreSQL lifecycle test");
        return Ok(());
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "lifecycle::start_refusal_is_not_respawned",
            "--nocapture",
        ])
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.lines().any(|line| line == "schema mismatch"),
        "{stderr}"
    );
    Ok(())
}

#[tokio::test]
async fn unmarked_python_boot_refuses_before_runner_start() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let script = r#"
from gobby import runner
from gobby.start_refusal import StartRefusal

async def fail_if_runner_starts(**_kwargs):
    raise StartRefusal("fixture reached the old runner")

runner.run_gobby = fail_if_runner_starts
runner.main()
"#;
        let python = repo_venv().join("bin/python");
        let mut command = tokio::process::Command::from(isolated_command(&python, home.path()));
        command
            .args(["-c", script])
            .env("DATABASE_URL", &db.url)
            .env("GOBBY_ALLOW_WORKTREE_DAEMON", "1")
            .kill_on_drop(true);
        let output = timeout(Duration::from_secs(10), command.output()).await??;
        assert_eq!(output.status.code(), Some(78));
        assert_eq!(
            std::str::from_utf8(&output.stderr)?.trim_end(),
            "The Python runner has been retired. Start Gobby through gdaemon."
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn refused_daemon_releases_lease_to_standby() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let mut supervisor = db
            .supervisor_for_mode(home.path(), "import sys; sys.exit(78)", RunnerMode::Rust, |_| {})
            .await?;
        let mut standby = db.lease("standby")?;
        assert!(!standby.try_acquire().await?);
        let (_tx, rx) = watch::channel(false);
        assert_eq!(
            timeout(Duration::from_secs(10), supervisor.run(rx.clone())).await??,
            SupervisorExit::Refused
        );
        assert!(
            standby.try_acquire().await?,
            "refusal releases lease to healthy standby"
        );
        assert_eq!(standby.fence().map(|f| f.epoch), Some(2));
        let healthy_home=TempDir::new()?;
        let claim=claim_pid_file(&healthy_home.path().join("gobby.pid"),Role::Daemon)?.context("standby PID claim")?;
        let script="import os,pathlib; (pathlib.Path(os.environ['GOBBY_HOME'])/'ready').write_text('healthy'); open(int(os.environ['GOBBY_SUPERVISOR_FD']),'rb').read()";
        let argv=serde_json::to_string(&["uv","run","--no-sync","python","-c",script])?;
        let mut config=backend_config(healthy_home.path(), &argv)?;
        config.drain_timeout=Duration::from_millis(100);
        let mut healthy=BackendSupervisor::with_runner(Some(Arc::new(NamedLock::new(standby))),claim,config,RunnerMode::Rust);
        let (stop,stop_rx)=watch::channel(false);
        let task=tokio::spawn(async move {healthy.run(stop_rx).await});
        let _abort=AbortOnDrop(task.abort_handle());
        assert_eq!(wait_for_file(&healthy_home.path().join("ready")).await?,"healthy");
        stop.send(true)?;
        assert_eq!(timeout(Duration::from_secs(5),task).await???,SupervisorExit::Stopped);
        assert_eq!(
            timeout(Duration::from_secs(10), supervisor.run(rx)).await??,
            SupervisorExit::Refused
        );
        let mut standby=db.lease("next-standby")?;
        assert!(standby.try_acquire().await?, "refused is never a contender");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn lifecycle_backend_disables_environment_sync() -> Result<()> {
    let home = TempDir::new()?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .context("fixture PID claim")?;
    // The explicit flag keeps RED safe before the fixture exports UV_NO_SYNC.
    let script = "import os,pathlib,sys; (pathlib.Path(os.environ['GOBBY_HOME'])/'sync').write_text(os.environ.get('UV_NO_SYNC', 'missing')); sys.exit(78)";
    let argv = serde_json::to_string(&["uv", "run", "--no-sync", "python", "-c", script])?;
    let config = backend_config(home.path(), &argv)?;
    let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust);
    let (_stop, rx) = watch::channel(false);
    assert_eq!(
        timeout(Duration::from_secs(10), supervisor.run(rx)).await??,
        SupervisorExit::Refused
    );
    assert_eq!(fs::read_to_string(home.path().join("sync"))?, "1");
    Ok(())
}

#[tokio::test]
async fn supervisor_restarts_crashed_backend() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let script = r#"import os,pathlib,time
p=pathlib.Path(os.environ['GOBBY_HOME'])/'starts'
n=len(p.read_text())+1 if p.exists() else 1
p.write_text('a'*n)
(p.parent/f'spawn-{n}').write_text(str(time.monotonic()))
if n<3: raise SystemExit(1)
(pathlib.Path(os.environ['GOBBY_HOME'])/'stable').write_text('ready')
open(int(os.environ['GOBBY_SUPERVISOR_FD']),'rb').read()
"#;
        let mut supervisor = db
            .supervisor_for_mode(home.path(), script, RunnerMode::Rust, |_| {})
            .await?;
        let mut state = supervisor.subscribe();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let outcome = supervisor.run(rx).await;
            (outcome, supervisor)
        });
        let _abort = AbortOnDrop(task.abort_handle());
        let first =
            wait_for_status(&mut state, |s| matches!(s, BackendStatus::Backoff { .. })).await?;
        assert_eq!(
            first,
            BackendStatus::Backoff {
                delay: Duration::from_secs(1)
            }
        );
        wait_for_status(&mut state, |s| matches!(s, BackendStatus::Starting { .. })).await?;
        let second =
            wait_for_status(&mut state, |s| matches!(s, BackendStatus::Backoff { .. })).await?;
        assert_eq!(
            second,
            BackendStatus::Backoff {
                delay: Duration::from_secs(2)
            }
        );
        wait_for_status(&mut state, |s| matches!(s, BackendStatus::Starting { .. })).await?;
        assert_eq!(wait_for_file(&home.path().join("stable")).await?, "ready");
        let first: f64 = fs::read_to_string(home.path().join("spawn-1"))?.parse()?;
        let second: f64 = fs::read_to_string(home.path().join("spawn-2"))?.parse()?;
        let third: f64 = fs::read_to_string(home.path().join("spawn-3"))?.parse()?;
        assert!(
            second - first >= 1.0,
            "first crash waits at least one second"
        );
        assert!(
            third - second >= 2.0,
            "second crash waits at least two seconds"
        );
        tx.send(true)?;
        let (outcome, _supervisor) = timeout(Duration::from_secs(5), task).await??;
        assert_eq!(outcome?, SupervisorExit::Stopped);
        assert_eq!(fs::read_to_string(home.path().join("starts"))?, "aaa");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn backend_write_token_rotates_per_spawn_over_the_pipe_only() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let script = r#"import os,pathlib,json,sys
home=pathlib.Path(os.environ['GOBBY_HOME']); fd=int(os.environ['GOBBY_SUPERVISOR_FD'])
line=os.read(fd,4096); token=line.decode().removesuffix('\n')
n=len(list(home.glob('token-*')))+1
(home/f'token-{n}').write_text(json.dumps({'line':line.decode(),'env':any(token in v for v in os.environ.values()),'argv':any(token in a for a in sys.argv)}))
if n<2: raise SystemExit(1)
os.read(fd,1)
"#;
        let mut lease = db.lease("token-rotation")?;
        ensure!(lease.try_acquire().await?, "fixture must hold lease");
        let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
            .context("fixture PID claim")?;
        let argv = serde_json::to_string(&["uv", "run", "--no-sync", "python", "-c", script])?;
        let mut config = backend_config(home.path(), &argv)?;
        config.drain_timeout = Duration::from_millis(100);
        let slot = config.write_token.clone();
        assert_eq!(slot.authorize(None), Err(WriteRefused::NoBackend));
        let mut supervisor = BackendSupervisor::with_runner(Some(Arc::new(NamedLock::new(lease))), claim, config, RunnerMode::Rust);
        let (stop, stop_rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(stop_rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        let mut tokens = Vec::new();
        for n in 1..=2 {
            let report: serde_json::Value =
                serde_json::from_str(&wait_for_file(&home.path().join(format!("token-{n}"))).await?)?;
            assert_eq!(report["env"], json!(false), "token never travels in env");
            assert_eq!(report["argv"], json!(false), "token never travels in argv");
            let line = report["line"].as_str().context("token line")?;
            let token = line.strip_suffix('\n').context("token is one newline-ended line")?;
            assert_eq!(token.len(), 43, "32 random bytes, base64url without padding");
            tokens.push(token.to_owned());
        }
        assert_ne!(tokens[0], tokens[1], "each spawn mints a fresh token");
        assert_eq!(slot.authorize(Some(&tokens[1])), Ok(()));
        assert_eq!(slot.authorize(Some(&tokens[0])), Err(WriteRefused::WrongToken));
        stop.send(true)?;
        assert_eq!(timeout(Duration::from_secs(5), task).await???, SupervisorExit::Stopped);
        assert_eq!(slot.authorize(Some(&tokens[1])), Err(WriteRefused::NoBackend));
        Ok(())
    })
    .await
}

#[test]
fn crash_backoff_caps_at_thirty_seconds() {
    let delays: Vec<_> = (0..8).map(|n| crash_delay(n).as_secs()).collect();
    assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30, 30]);
    assert_eq!(crash_delay(u32::MAX), Duration::from_secs(30));
}

const MARKED_INTENT_EXIT: &str = r#"import asyncio
import json
import os
import time
from pathlib import Path

with (Path(os.environ['GOBBY_HOME']) / 'starts').open('a') as starts:
    starts.write('a')

import recovery_worker as worker
from gobby.shutdown_intent import write_shutdown_intent

async def write_intent_then_exit(_spawn):
    while not (worker.HOME / 'release-marker-exit').exists():
        await asyncio.sleep(worker.POLL_SECONDS)
    marker = worker._script()['shutdown_marker']
    if 'source' in marker:
        write_shutdown_intent(**marker, home=worker.HOME)
    else:
        marker['timestamp'] = time.time()
        (worker.HOME / 'shutdown_intent_active.json').write_text(json.dumps(marker))
    os._exit(0)

worker._exit_on_spawn_marker = write_intent_then_exit
worker.main()
"#;

async fn marker_exit_supervisor(
    db: &TestDb,
    home: &Path,
    marker: serde_json::Value,
) -> Result<BackendSupervisor> {
    fs::write(
        home.join("fixture.json"),
        serde_json::to_vec(&json!({"exit_on_spawn_marker": true, "shutdown_marker": marker}))?,
    )?;
    db.marked_supervisor_with(home, MARKED_INTENT_EXIT, |_| {})
        .await
}

async fn wait_for_marker_exit(
    supervisor: &mut BackendSupervisor,
    home: &Path,
    shutdown: watch::Receiver<bool>,
    deadline: Duration,
) -> Result<SupervisorExit> {
    let worker = supervisor.worker_ops();
    let release = async {
        while worker.current().is_none() {
            sleep(Duration::from_millis(10)).await;
        }
        fs::write(home.join("release-marker-exit"), "")?;
        Ok(())
    };
    let (outcome, ()) = timeout(deadline, async {
        tokio::try_join!(supervisor.run(shutdown), release)
    })
    .await??;
    Ok(outcome)
}

#[tokio::test]
async fn terminal_drain_marker_reaches_runtime_owner() -> Result<()> {
    database_case(async |db| {
        for (intent, expected) in [
            ("stop", SupervisorExit::StopTerminals),
            ("restart", SupervisorExit::RestartTerminals),
        ] {
            let home = TempDir::new()?;
            let marker = json!({"intent": intent, "details": {"drain_terminals": true}});
            let mut supervisor = marker_exit_supervisor(db, home.path(), marker).await?;
            let (stop, rx) = watch::channel(false);
            assert_eq!(
                wait_for_marker_exit(
                    &mut supervisor,
                    home.path(),
                    rx.clone(),
                    Duration::from_secs(5)
                )
                .await?,
                expected
            );
            let pid_file = home.path().join("gobby.pid");
            if expected == SupervisorExit::RestartTerminals {
                assert!(
                    claim_pid_file(&pid_file, Role::Daemon)?.is_none(),
                    "host restart lost native PID ownership"
                );
                stop.send(true)?;
                assert_eq!(supervisor.run(rx).await?, SupervisorExit::Stopped);
            }
            // A fresh claim proves that stop released ownership.
            let successor = claim_pid_file(&pid_file, Role::Daemon)?
                .context("stopped supervisor retained native PID ownership")?;
            drop(successor);
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn healthy_backend_resets_crash_backoff() -> Result<()> {
    use gobby_daemon::lifecycle::worker_channel::WORKER_FENCING_EPOCH_ENV;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let home = TempDir::new()?;
    let control = tokio::net::UnixListener::bind(home.path().join("exit.sock"))?;
    let script = r#"import asyncio
import os

import recovery_worker as worker

async def exit_after_release(spawn):
    if spawn == 1:
        while not (worker.HOME / 'exit-first').exists():
            await asyncio.sleep(worker.POLL_SECONDS)
    elif spawn == 2:
        reader, writer = await asyncio.open_unix_connection(worker.HOME / 'exit.sock')
        writer.write(b'ready')
        await writer.drain()
        await reader.readexactly(1)
    else:
        return
    os._exit(1)

worker._exit_on_spawn_marker = exit_after_release
worker.main()
"#;
    std::fs::write(
        home.path().join("fixture.json"),
        r#"{"exit_on_spawn_marker":true}"#,
    )?;
    let argv = backend_argv(script)?;
    let mut config = backend_config(home.path(), &argv)?;
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    config.environment.insert(
        "PYTHONPATH".into(),
        std::env::join_paths([
            crate_dir.join("tests/fixtures"),
            crate_dir.join("../../src"),
        ])?,
    );
    // This lease-free integration fixture uses the same epoch as the unit-test supervisor.
    config
        .environment
        .insert(WORKER_FENCING_EPOCH_ENV.into(), "1".into());
    config
        .environment
        .insert("GOBBY_TEST_PROTECT".into(), "1".into());
    config.drain_timeout = Duration::from_millis(100);
    let claim =
        claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("test PID claim")?;
    let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust);
    let worker = supervisor.worker_ops();
    let wait_for_attachment = |previous| {
        let worker = &worker;
        async move {
            timeout(Duration::from_secs(60), async {
                loop {
                    if let Some(client) = worker.current()
                        && Some(client.generation()) != previous
                    {
                        return client.generation();
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .context("waiting for the next marked worker attachment")
        }
    };
    let mut state = supervisor.subscribe();
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(async move { supervisor.run(rx).await });
    let _abort = AbortOnDrop(task.abort_handle());
    let first_generation = wait_for_attachment(None).await?;
    std::fs::write(home.path().join("exit-first"), "")?;
    wait_for_status(&mut state, |s| matches!(s, BackendStatus::Backoff { .. })).await?;
    wait_for_attachment(Some(first_generation)).await?;
    let (mut control, _) = timeout(Duration::from_secs(5), control.accept()).await??;
    let mut ready = [0; 5];
    timeout(Duration::from_secs(5), control.read_exact(&mut ready)).await??;
    assert_eq!(&ready, b"ready");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    control.write_all(b"x").await?;
    wait_for_status(&mut state, |s| matches!(s, BackendStatus::Backoff { .. })).await?;
    assert_eq!(
        *state.borrow(),
        BackendStatus::Backoff {
            delay: Duration::from_secs(1)
        }
    );
    stop.send(true)?;
    assert_eq!(
        timeout(Duration::from_secs(5), task).await???,
        SupervisorExit::Stopped
    );
    Ok(())
}

#[tokio::test]
async fn exited_backend_leaves_no_process_group_descendant() -> Result<()> {
    use gobby_daemon::lifecycle::worker_channel::WORKER_FENCING_EPOCH_ENV;
    use tokio::io::AsyncWriteExt;
    for code in [1, 78, 0] {
        let home = TempDir::new()?;
        let control = tokio::net::UnixListener::bind(home.path().join("exit.sock"))?;
        let script = format!(
            r#"import asyncio
import os
import subprocess
import sys

import recovery_worker as worker
from gobby.shutdown_intent import write_shutdown_intent

async def exit_with_descendant(spawn):
    if spawn != 1:
        return
    child = subprocess.Popen([sys.executable, '-c', 'import signal; signal.pause()'])
    (worker.HOME / 'descendant').write_text(str(child.pid))
    reader, writer = await asyncio.open_unix_connection(worker.HOME / 'exit.sock')
    await reader.readexactly(1)
    if {code} == 0:
        write_shutdown_intent('test', 'restart', home=worker.HOME)
    os._exit({code})

worker._exit_on_spawn_marker = exit_with_descendant
worker.main()
"#
        );
        fs::write(
            home.path().join("fixture.json"),
            r#"{"exit_on_spawn_marker":true}"#,
        )?;
        let argv = backend_argv(&script)?;
        let mut config = backend_config(home.path(), &argv)?;
        marked_worker_environment()?(&mut config);
        config
            .environment
            .insert(WORKER_FENCING_EPOCH_ENV.into(), "1".into());
        let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
            .context("test PID claim")?;
        let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust);
        let mut state = supervisor.subscribe();
        let worker = supervisor.worker_ops();
        let attachment = async |previous| {
            timeout(
                Duration::from_secs(15),
                next_marked_generation(&worker, previous),
            )
            .await
            .context("waiting for a marked worker with a distinct generation")
        };
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        let pid: i32 = wait_for_file(&home.path().join("descendant"))
            .await?
            .parse()?;
        let first_generation = attachment(None).await?;
        let (mut control, _) = timeout(Duration::from_secs(5), control.accept()).await??;
        control.write_all(b"x").await?;
        if code == 78 {
            wait_for_status(&mut state, |s| matches!(s, BackendStatus::Refused { .. })).await?;
        } else if code == 1 {
            wait_for_status(&mut state, |s| matches!(s, BackendStatus::Backoff { .. })).await?;
        } else {
            attachment(Some(first_generation)).await?;
        }
        if code != 78 {
            stop.send(true)?;
        }
        timeout(Duration::from_secs(5), task).await???;
        timeout(Duration::from_secs(5), async {
            let mut poll = tokio::time::interval(Duration::from_millis(20));
            loop {
                // SAFETY: signal zero observes only the PID written by this test's backend.
                if unsafe { libc::kill(pid, 0) } != 0 {
                    break;
                }
                poll.tick().await;
            }
        })
        .await
        .context("descendant survived leader exit")?;
    }
    Ok(())
}

#[tokio::test]
async fn python_written_shutdown_marker_is_a_golden() -> Result<()> {
    let home = TempDir::new()?;
    let raw = include_bytes!("../../../tests/fixtures/shutdown_intent_restart.json");
    let mut marker = IntentMarker::new(home.path());
    marker.before_spawn().await?;
    fs::write(home.path().join("shutdown_intent_active.json"), raw)?;
    assert_eq!(marker.after_exit(2010.0).await?, Some(Intent::Restart));
    assert_eq!(
        fs::read(home.path().join("shutdown_intent_active.json"))?,
        raw
    );
    Ok(())
}

#[tokio::test]
async fn standby_does_not_spawn_a_backend() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let lease = db.lease("standby")?;
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
        let command = serde_json::to_string(&[
            "uv",
            "run",
            "--no-sync",
            "python",
            "-c",
            "raise RuntimeError('standby spawned')",
        ])?;
        let config = backend_config(home.path(), &command)?;
        let mut supervisor = BackendSupervisor::with_runner(
            Some(Arc::new(NamedLock::new(lease))),
            claim,
            config,
            RunnerMode::Rust,
        );
        let (_tx, rx) = watch::channel(false);
        assert_eq!(supervisor.run(rx).await?, SupervisorExit::Standby);
        assert_eq!(*supervisor.subscribe().borrow(), BackendStatus::Standby);
        let mut contender = db.lease("active")?;
        assert!(contender.try_acquire().await?);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn pre_spawn_stop_marker_and_shutdown_in_backoff_do_not_respawn() -> Result<()> {
    database_case(async |db| {
        let home=TempDir::new()?;
        let marker=home.path().join("shutdown_intent_active.json");
        let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs_f64();
        let raw=serde_json::to_vec(&json!({"intent":"stop","timestamp":now,"sender_pid":1}))?;
        fs::write(&marker,&raw)?;
        let script="import os,pathlib; (pathlib.Path(os.environ['GOBBY_HOME'])/'starts').write_text('x'); raise SystemExit(1)";
        let mut supervisor=db.supervisor_for_mode(home.path(),script,RunnerMode::Rust,|_| {}).await?;
        let mut state=supervisor.subscribe();
        let (tx,rx)=watch::channel(false);
        let task=tokio::spawn(async move {supervisor.run(rx).await});
        let _abort=AbortOnDrop(task.abort_handle());
        assert_eq!(wait_for_status(&mut state,|s|matches!(s,BackendStatus::Backoff{..})).await?,
            BackendStatus::Backoff{delay:Duration::from_secs(1)});
        tx.send(true)?;
        assert_eq!(timeout(Duration::from_millis(500),task).await???,SupervisorExit::Stopped);
        assert_eq!(fs::read_to_string(home.path().join("starts"))?,"x");
        assert_eq!(fs::read(marker)?,raw,"pre-spawn marker kept for hooks");
        Ok(())
    }).await
}

/// Grace between SIGTERM and SIGKILL for the tests that check the TERM marker. A TERM handler
/// can run late under host load, so the grace must outlast it. At 100 ms the kill won that
/// race and both tests failed with ENOENT reading the marker.
const TERM_GRACE: Duration = Duration::from_secs(2);

/// The native drain uses the stop budget even when the test config sets a shorter grace.
const LEASE_LOSS_JOIN_LIMIT: Duration = budget::ESCALATION.saturating_add(Duration::from_secs(5));

const IGNORE_TERM: &str = r#"import os,pathlib,signal,time
home=pathlib.Path(os.environ['GOBBY_HOME'])
def term(*args):
    time.sleep(.3)
    (home/'term').write_text('TERM')
signal.signal(signal.SIGTERM,term)
(home/'ready').write_text(str(os.getpid()))
while True: time.sleep(.01)
"#;

#[tokio::test]
async fn shutdown_sends_term_then_bounded_kill() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        fs::write(
            home.path().join("fixture.json"),
            r#"{"on_sigterm":"ignore","linger_after_eof":true}"#,
        )?;
        let mut supervisor = db
            .marked_supervisor_with(
                home.path(),
                "import stop_worker\nstop_worker.main()",
                |_| {},
            )
            .await?;
        let worker = supervisor.worker_ops();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        timeout(Duration::from_secs(60), async {
            while worker.current().is_none() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("waiting for the marked worker before shutdown")?;
        let pid: i32 = fs::read_to_string(home.path().join("fixture-booted"))?.parse()?;
        let started = Instant::now();
        tx.send(true)?;
        // The marked worker ignores TERM and EOF, so Rust waits its full native drain budget.
        assert_eq!(
            timeout(budget::ESCALATION + Duration::from_secs(2), task).await???,
            SupervisorExit::Stopped
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= budget::WORKER_WAIT,
            "reaped too early: {elapsed:?}"
        );
        assert!(elapsed < budget::ESCALATION, "reaped too late: {elapsed:?}");
        let signals = fs::read_to_string(home.path().join("sigterm.jsonl"))?;
        let received: serde_json::Value =
            serde_json::from_str(signals.lines().next().context("missing SIGTERM record")?)?;
        assert_eq!(received["pid"], pid);
        // SAFETY: signal zero only probes the already reaped isolated child.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert!(claim_pid_file(&home.path().join("gobby.pid"), Role::Maintenance)?.is_some());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn lease_loss_drains_the_backend_before_releasing_pid() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let mut lease = db.lease("loss-owner")?;
        ensure!(lease.try_acquire().await?);
        let application = lease.application_name().to_string();
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("claim")?;
        let argv = backend_argv(IGNORE_TERM)?;
        let mut config = backend_config(home.path(), &argv)?;
        config
            .environment
            .insert("HOME".into(), home.path().as_os_str().to_owned());
        config.drain_timeout = TERM_GRACE;
        config.heartbeat_interval = Duration::from_millis(100);
        let mut supervisor = BackendSupervisor::with_runner(
            Some(Arc::new(NamedLock::new(lease))),
            claim,
            config,
            RunnerMode::Rust,
        );
        let (_tx, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        let pid: i32 = wait_for_file(&home.path().join("ready")).await?.parse()?;
        let rows = db
            .admin
            .query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name=$1",
                &[&application],
            )
            .await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            timeout(LEASE_LOSS_JOIN_LIMIT, task)
                .await
                .context("joining supervisor after lease session loss")???,
            SupervisorExit::LeaseLost
        );
        assert_eq!(fs::read_to_string(home.path().join("term"))?, "TERM");
        // SAFETY: signal zero probes only the known isolated backend PID.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        let mut standby = db.lease("after-loss")?;
        assert!(standby.try_acquire().await?);
        assert!(claim_pid_file(&home.path().join("gobby.pid"), Role::Maintenance)?.is_some());
        Ok(())
    })
    .await
}

/// A Rust-mode worker that never answers its handshake and exits at SIGTERM. A lease loss during
/// the handshake drains it with the Rust-mode drain, which ends at the worker's exit; Python's
/// drain would sleep its whole 17 s `drain_timeout` first.
#[tokio::test]
async fn lease_loss_drain_uses_the_rust_mode_drain() -> Result<()> {
    const SILENT_TERM_EXITS: &str =
        r#"trap 'exit 0' TERM; echo $$ > "$GOBBY_HOME/ready"; while :; do sleep 0.05; done"#;
    database_case(async |db| {
        let home = TempDir::new()?;
        let mut lease = db.lease("rust-loss-owner")?;
        ensure!(lease.try_acquire().await?);
        let application = lease.application_name().to_string();
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("claim")?;
        let argv = serde_json::to_string(&["/bin/sh", "-c", SILENT_TERM_EXITS])?;
        let mut config = BackendConfig::from_command_json(home.path(), Some(&argv))?;
        config.heartbeat_interval = Duration::from_millis(100);
        ensure!(config.drain_timeout == Duration::from_secs(17));
        let mut supervisor = BackendSupervisor::with_runner(
            Some(Arc::new(NamedLock::new(lease))),
            claim,
            config,
            RunnerMode::Rust,
        );
        let (_tx, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        let pid: i32 = wait_for_file(&home.path().join("ready"))
            .await?
            .trim()
            .parse()?;
        let lost = Instant::now();
        let rows = db
            .admin
            .query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name=$1",
                &[&application],
            )
            .await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            timeout(Duration::from_secs(30), task).await???,
            SupervisorExit::LeaseLost
        );
        let elapsed = lost.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "the lease-loss drain took {elapsed:?}; the Rust-mode drain ends at the worker's exit"
        );
        // SAFETY: signal zero probes only the known isolated backend PID.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        Ok(())
    })
    .await
}

/// A supervisor built without a backend child, on an acquired lease, whose configured command
/// is the stand-in that leaves `backend-started` in the home if it is ever spawned.
struct ChildlessRun {
    home: TempDir,
    application: String,
    observer: watch::Receiver<LeaseState>,
    supervisor: BackendSupervisor,
}

async fn childless(db: &TestDb, machine: &str) -> Result<ChildlessRun> {
    let home = TempDir::new()?;
    let mut lease = db.lease(machine)?;
    ensure!(lease.try_acquire().await?, "fixture must hold lease");
    let application = lease.application_name().to_owned();
    let observer = lease.subscribe();
    let claim =
        claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
    let mut config = BackendConfig::from_command_json(home.path(), Some(BACKEND_COMMAND))?;
    config
        .environment
        .insert("GOBBY_HOME".into(), home.path().as_os_str().to_owned());
    config.heartbeat_interval = Duration::from_millis(100);
    Ok(ChildlessRun {
        home,
        application,
        observer,
        supervisor: BackendSupervisor::with_runner(
            Some(Arc::new(NamedLock::new(lease))),
            claim,
            config,
            RunnerMode::Python,
        )
        .without_child(),
    })
}

#[tokio::test]
async fn supervisor_without_child_holds_the_lease_and_spawns_nothing() -> Result<()> {
    database_case(async |db| {
        let run = childless(db, "no-child-owner").await?;
        let marker = run.home.path().join("backend-started");
        let mut status = run.supervisor.subscribe();
        let mut supervisor = run.supervisor;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());

        let seen = wait_for_status(&mut status, |current| {
            matches!(current, BackendStatus::Stopped)
        })
        .await;
        let current = status.borrow().clone();
        assert!(
            seen.is_ok(),
            "the lifetime never published Stopped: {seen:?}; status {current:?}, \
             backend-started exists: {}",
            marker.exists()
        );
        // Ten heartbeats pass with the status unchanged.
        let left = status_within(&mut status, Duration::from_secs(1), |current| {
            *current != BackendStatus::Stopped
        })
        .await;
        assert!(!left, "the status left Stopped: {:?}", *status.borrow());
        assert!(!marker.exists(), "a backend child was spawned");
        assert_eq!(*status.borrow(), BackendStatus::Stopped);
        assert_eq!(
            *run.observer.borrow(),
            LeaseState::Active,
            "the lease is held"
        );

        stop.send(true)?;
        assert_eq!(
            timeout(Duration::from_secs(10), task).await???,
            SupervisorExit::Stopped
        );
        let mut after = db.lease("after-no-child")?;
        assert!(after.try_acquire().await?, "the lease was released at stop");
        assert!(
            claim_pid_file(&run.home.path().join("gobby.pid"), Role::Maintenance)?.is_some(),
            "the PID claim was released at stop"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn supervisor_without_child_ends_at_lease_loss() -> Result<()> {
    database_case(async |db| {
        let run = childless(db, "no-child-loss-owner").await?;
        let marker = run.home.path().join("backend-started");
        let mut status = run.supervisor.subscribe();
        let mut supervisor = run.supervisor;
        let (_stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());

        let seen = wait_for_status(&mut status, |current| {
            matches!(current, BackendStatus::Stopped)
        })
        .await;
        let current = status.borrow().clone();
        assert!(
            seen.is_ok(),
            "the lifetime never published Stopped: {seen:?}; status {current:?}, \
             backend-started exists: {}",
            marker.exists()
        );
        let rows = db
            .admin
            .query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name=$1",
                &[&run.application],
            )
            .await?;
        assert_eq!(rows.len(), 1);

        assert_eq!(
            timeout(Duration::from_secs(10), task).await???,
            SupervisorExit::LeaseLost
        );
        assert_eq!(*status.borrow(), BackendStatus::Stopped);
        assert!(!marker.exists(), "a backend child was spawned");
        Ok(())
    })
    .await
}

const EOF_BACKEND: &str = r#"import os,pathlib,json,stat
home=pathlib.Path(os.environ['GOBBY_HOME']); fd=int(os.environ['GOBBY_SUPERVISOR_FD'])
opened=[]
details={}
for candidate in range(3,512):
    try:
        info=os.fstat(candidate); opened.append(candidate)
        details[str(candidate)]={'mode':stat.S_IFMT(info.st_mode),'device':info.st_dev,'inode':info.st_ino}
        if pathlib.Path('/proc/self/fd').is_dir():
            details[str(candidate)]['target']=os.readlink('/proc/self/fd/'+str(candidate))
    except OSError: pass
expected=sorted([fd,int(os.environ['GOBBY_WORKER_CHANNEL_FD']),int(os.environ['GOBBY_WORKER_CREDENTIAL_FD'])])
(home/'descriptors').write_text(json.dumps({'pid':os.getpid(),'open':opened,'expected':expected,'details':details,'cargo_makeflags':os.environ.get('CARGO_MAKEFLAGS'),'makeflags':os.environ.get('MAKEFLAGS')}))
assert os.read(fd,4096).endswith(b'\n')
assert os.read(fd,1)==b''
(home/'eof').write_text('EOF')
"#;

#[tokio::test]
async fn supervisor_death_gives_backend_eof() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let command = backend_argv(EOF_BACKEND)?;
        let peer_path = Path::new(env!("CARGO_BIN_EXE_gdaemon"))
            .parent()
            .context("debug target directory")?
            .join("examples/backend_supervisor_fixture");
        assert!(
            peer_path.is_file(),
            "build backend_supervisor_fixture example first"
        );
        // The peer runs from its private home with a cleared environment, so it can find no
        // Gobby project above its working directory and sees only the entries set here.
        let mut peer = tokio::process::Command::from(isolated_command(&peer_path, home.path()))
            .env("DATABASE_URL", &db.url)
            .env("GOBBY_BACKEND_COMMAND", command)
            .env("GOBBY_LIFECYCLE_PEER_HOME", home.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let report: serde_json::Value =
            serde_json::from_str(&wait_for_file(&home.path().join("descriptors")).await?)?;
        assert_eq!(
            report["open"], report["expected"],
            "only the liveness, worker channel and worker credential FDs survive exec: {report}"
        );
        assert!(claim_pid_file(&home.path().join("gobby.pid"), Role::Maintenance)?.is_none());
        peer.start_kill()?;
        assert!(
            !timeout(Duration::from_secs(5), peer.wait())
                .await??
                .success()
        );
        assert_eq!(wait_for_file(&home.path().join("eof")).await?, "EOF");
        assert!(
            claim_pid_file(&home.path().join("gobby.pid"), Role::Maintenance)?.is_some(),
            "orphan cannot retain supervisor PID lock"
        );
        let mut standby = db.lease("after-death")?;
        assert!(standby.try_acquire().await?);
        Ok(())
    })
    .await
}

const MARKED_SHUTDOWN_SEQUENCE: &str = r#"import asyncio
import json
import os
import time
from pathlib import Path

home = Path(os.environ['GOBBY_HOME'])
with (home / 'starts').open('a') as starts:
    starts.write('a')

import recovery_worker as worker
from gobby.shutdown_intent import write_shutdown_intent

async def apply_shutdown_step(spawn):
    sequence = worker._script()['shutdown_sequence']
    if spawn > len(sequence):
        return
    while not (home / f'release-shutdown-{spawn}').exists():
        await asyncio.sleep(worker.POLL_SECONDS)
    step = sequence[spawn - 1]
    if step.get('future'):
        marker = {'intent': step['intent'], 'timestamp': time.time() + 60}
        (home / 'shutdown_intent_active.json').write_text(json.dumps(marker))
    elif 'intent' in step:
        write_shutdown_intent('test', step['intent'], home=home)
    if 'exit_code' in step:
        os._exit(step['exit_code'])

worker._exit_on_spawn_marker = apply_shutdown_step
worker.main()
"#;

async fn marked_shutdown_sequence(
    db: &TestDb,
    home: &Path,
    sequence: serde_json::Value,
    tune: impl FnOnce(&mut BackendConfig),
) -> Result<BackendSupervisor> {
    fs::write(
        home.join("fixture.json"),
        serde_json::to_vec(&json!({"exit_on_spawn_marker": true, "shutdown_sequence": sequence}))?,
    )?;
    db.marked_supervisor_with(home, MARKED_SHUTDOWN_SEQUENCE, tune)
        .await
}

async fn next_marked_generation(worker: &WorkerOps, previous: Option<u64>) -> u64 {
    loop {
        if let Some(client) = worker.current()
            && Some(client.generation()) != previous
        {
            return client.generation();
        }
        sleep(Duration::from_millis(10)).await;
    }
}

async fn release_shutdown_steps(worker: &WorkerOps, home: &Path, count: usize) -> Result<()> {
    let mut previous = None;
    for spawn in 1..=count {
        previous = Some(next_marked_generation(worker, previous).await);
        fs::write(home.join(format!("release-shutdown-{spawn}")), "")?;
    }
    Ok(())
}

async fn run_shutdown_sequence(
    supervisor: &mut BackendSupervisor,
    home: &Path,
    shutdown: watch::Receiver<bool>,
    count: usize,
) -> Result<SupervisorExit> {
    let worker = supervisor.worker_ops();
    let (outcome, ()) = timeout(Duration::from_secs(15), async {
        tokio::try_join!(
            supervisor.run(shutdown),
            release_shutdown_steps(&worker, home, count)
        )
    })
    .await??;
    Ok(outcome)
}

#[tokio::test]
async fn shutdown_intent_marker_drives_respawn() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let mut supervisor = marked_shutdown_sequence(
            db,
            home.path(),
            json!([{"intent":"restart","exit_code":0}, {"exit_code":1}, {"intent":"stop","exit_code":0}]),
            |_| {},
        )
        .await?;
        let mut status = supervisor.subscribe();
        let worker = supervisor.worker_ops();
        let (_tx, rx) = watch::channel(false);
        let started = Instant::now();
        let drive = async {
            let is_backoff = |state: &BackendStatus| matches!(state, BackendStatus::Backoff { .. });
            let first = next_marked_generation(&worker, None).await;
            fs::write(home.path().join("release-shutdown-1"), "")?;
            let second = tokio::select! {
                biased;
                backoff = wait_for_status(&mut status, is_backoff) => {
                    anyhow::bail!("the announced restart entered crash backoff: {:?}", backoff?);
                }
                generation = next_marked_generation(&worker, Some(first)) => generation,
            };
            fs::write(home.path().join("release-shutdown-2"), "")?;
            assert_eq!(
                wait_for_status(&mut status, is_backoff).await?,
                BackendStatus::Backoff { delay: Duration::from_secs(1) }
            );
            next_marked_generation(&worker, Some(second)).await;
            fs::write(home.path().join("release-shutdown-3"), "")?;
            Ok(())
        };
        let (outcome, ()) = timeout(Duration::from_secs(15), async {
            tokio::try_join!(supervisor.run(rx), drive)
        })
        .await??;
        assert_eq!(outcome, SupervisorExit::Stopped);
        assert!(started.elapsed() >= Duration::from_secs(1), "consumed restart must back off second crash");
        assert_eq!(fs::read_to_string(home.path().join("starts"))?, "aaa");
        assert_eq!(db.epoch().await?, 1, "backend-only restart preserves lease epoch");
        assert!(claim_pid_file(&home.path().join("gobby.pid"), Role::Maintenance)?.is_some(), "stop releases PID ownership");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn backend_stop_marker_exits_without_respawn() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let marker = json!({"source": "test_stop", "intent": "stop"});
        let mut supervisor = marker_exit_supervisor(db, home.path(), marker).await?;
        let (_tx, rx) = watch::channel(false);
        assert_eq!(
            wait_for_marker_exit(&mut supervisor, home.path(), rx, Duration::from_secs(10)).await?,
            SupervisorExit::Stopped
        );
        assert_eq!(fs::read_to_string(home.path().join("starts"))?, "a");
        assert!(!home.path().join("shutdown_intent_active.json").exists());
        assert!(claim_pid_file(&home.path().join("gobby.pid"), Role::Maintenance)?.is_some());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn full_restart_marker_exits_without_respawn_and_survives_for_successor() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let marker = json!({
            "source": "cli_restart",
            "intent": "restart",
            "details": {"restart_scope": "supervisor"}
        });
        let mut supervisor = marker_exit_supervisor(db, home.path(), marker).await?;
        let (_tx, rx) = watch::channel(false);
        assert_eq!(
            wait_for_marker_exit(&mut supervisor, home.path(), rx, Duration::from_secs(10)).await?,
            SupervisorExit::Stopped
        );
        assert_eq!(fs::read_to_string(home.path().join("starts"))?, "a");
        let path = home.path().join("shutdown_intent_active.json");
        let bytes = fs::read(&path)?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes)?["intent"],
            "restart"
        );
        assert!(claim_pid_file(&home.path().join("gobby.pid"), Role::Maintenance)?.is_some());
        let mut successor = IntentMarker::new(home.path());
        successor.before_spawn().await?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs_f64();
        assert_eq!(successor.after_exit(now).await?, None);
        assert_eq!(fs::read(path)?, bytes);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn future_shutdown_marker_uses_crash_backoff() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let mut supervisor = marked_shutdown_sequence(
            db,
            home.path(),
            json!([{"intent":"restart","future":true,"exit_code":1}]),
            |_| {},
        )
        .await?;
        let worker = supervisor.worker_ops();
        let mut state = supervisor.subscribe();
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        timeout(
            Duration::from_secs(15),
            release_shutdown_steps(&worker, home.path(), 1),
        )
        .await??;
        assert_eq!(
            wait_for_status(&mut state, |status| matches!(
                status,
                BackendStatus::Backoff { .. }
            ))
            .await?,
            BackendStatus::Backoff {
                delay: Duration::from_secs(1)
            }
        );
        stop.send(true)?;
        assert_eq!(
            timeout(Duration::from_secs(5), task).await???,
            SupervisorExit::Stopped
        );
        assert!(home.path().join("shutdown_intent_active.json").is_file());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn future_shutdown_marker_is_inert_until_its_timestamp() -> Result<()> {
    for intent in ["restart", "stop"] {
        let home = TempDir::new()?;
        let path = home.path().join("shutdown_intent_active.json");
        let mut marker = IntentMarker::new(home.path());
        marker.before_spawn().await?;
        let raw = serde_json::to_vec(&json!({"intent": intent, "timestamp": 1000.0}))?;
        fs::write(&path, &raw)?;
        assert_eq!(marker.after_exit(999.0).await?, None);
        assert_eq!(fs::read(&path)?, raw, "future marker is preserved");
        let expected = if intent == "restart" {
            Intent::Restart
        } else {
            Intent::Stop
        };
        assert_eq!(marker.after_exit(1000.0).await?, Some(expected));
        assert_eq!(
            marker.after_exit(1000.0).await?,
            None,
            "fresh action is one-use"
        );
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_marker_is_fresh_changed_and_used_once() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let path = home.path().join("shutdown_intent_active.json");
    let restart = serde_json::to_vec(&json!({
        "intent": "restart", "timestamp": 1000.0, "sender_pid": 42, "source": "cli_restart"
    }))?;
    let mut marker = IntentMarker::new(home.path());
    marker.before_spawn().await?;
    fs::write(&path, &restart)?;
    assert_eq!(marker.after_exit(1010.0).await?, Some(Intent::Restart));
    assert_eq!(
        fs::read(&path)?,
        restart,
        "hook suppression marker stays present"
    );
    assert_eq!(
        marker.after_exit(1010.0).await?,
        None,
        "consumed bytes cannot act twice"
    );
    marker.before_spawn().await?;
    assert_eq!(
        marker.after_exit(1010.0).await?,
        None,
        "pre-spawn bytes are not a new intent"
    );
    fs::write(&path, br#"{"intent":"stop","timestamp":900.0}"#)?;
    assert_eq!(
        marker.after_exit(1020.0).await?,
        None,
        "age equal to 120s is stale"
    );
    fs::write(&path, br#"{"intent":"stop","timestamp":1011.0}"#)?;
    assert_eq!(marker.after_exit(1020.0).await?, Some(Intent::Stop));
    fs::write(&path, &restart)?;
    assert_eq!(
        marker.after_exit(1020.0).await?,
        None,
        "replayed consumed bytes stay inert"
    );
    Ok(())
}

const FRONT_DOOR_SECRET: &str = "lifecycle-front-door-secret";

const SECRET_BACKEND: &str = r#"import os,pathlib,json,sys
home=pathlib.Path(os.environ['GOBBY_HOME']); value=os.environ.get('GOBBY_FRONT_DOOR_SECRET_FD'); secret=None
if value is not None:
    with os.fdopen(int(value),'rb') as pipe: secret=pipe.read().decode()
(home/'secret').write_text(json.dumps({'secret':secret,'environ':dict(os.environ),'argv':sys.orig_argv}))
os.read(int(os.environ['GOBBY_SUPERVISOR_FD']),1)
"#;

#[tokio::test]
async fn front_door_secret_reaches_backend_only_on_its_pipe() -> Result<()> {
    let home = TempDir::new()?;
    let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
        .context("fixture PID claim")?;
    let argv = serde_json::to_string(&["uv", "run", "--no-sync", "python", "-c", SECRET_BACKEND])?;
    let mut config = backend_config(home.path(), &argv)?;
    config.front_door_secret = Some(FRONT_DOOR_SECRET.into());
    config.drain_timeout = Duration::from_millis(100);
    let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust);
    let (stop, stop_rx) = watch::channel(false);
    let task = tokio::spawn(async move { supervisor.run(stop_rx).await });
    let _abort = AbortOnDrop(task.abort_handle());
    let report: serde_json::Value =
        serde_json::from_str(&wait_for_file(&home.path().join("secret")).await?)?;
    assert_eq!(
        report["secret"], FRONT_DOOR_SECRET,
        "the secret arrives on its pipe"
    );
    assert!(report["environ"].get("GOBBY_FRONT_DOOR_SECRET").is_none());
    assert!(
        !report["environ"].to_string().contains(FRONT_DOOR_SECRET),
        "no environment value carries the secret"
    );
    assert!(
        !report["argv"].to_string().contains(FRONT_DOOR_SECRET),
        "argv never carries the secret"
    );
    stop.send(true)?;
    assert_eq!(
        timeout(Duration::from_secs(5), task).await???,
        SupervisorExit::Stopped
    );
    Ok(())
}

/// A backend that announces its own restart and then never exits must not hold the supervisor
/// in `Starting` forever. The announced intent is applied after the exit grace, which respawns
/// the backend; the respawned backend announces a stop that the supervisor also applies.
#[tokio::test]
async fn lingering_backend_after_announced_restart_is_drained_and_respawned() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let mut supervisor = marked_shutdown_sequence(
            db,
            home.path(),
            json!([{"intent":"restart"}, {"intent":"stop"}]),
            |config| config.exit_grace = Duration::from_millis(100),
        )
        .await?;
        let (_tx, rx) = watch::channel(false);
        assert_eq!(
            run_shutdown_sequence(&mut supervisor, home.path(), rx, 2).await?,
            SupervisorExit::Stopped,
            "the announced restart and stop are applied to lingering backends"
        );
        assert_eq!(fs::read_to_string(home.path().join("starts"))?, "aa");
        Ok(())
    })
    .await
}

/// A lease lock another task holds past the supervisor's bound fails the supervisor with an error
/// naming the holder, instead of waiting on the lock indefinitely.
#[tokio::test]
async fn lease_lock_held_by_another_task_fails_the_supervisor_at_its_bound() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let lease = Arc::new(NamedLock::new(db.lease("lock-holder")?));
        let _held = lease.lock_as("test lease holder").await;
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
        let argv = backend_argv("pass")?;
        let mut config = backend_config(home.path(), &argv)?;
        config.lease_lock_limit = Duration::from_millis(300);
        config.report_interval = Duration::from_millis(100);
        let mut supervisor =
            BackendSupervisor::with_runner(Some(lease.clone()), claim, config, RunnerMode::Rust);
        let (_stop, rx) = watch::channel(false);
        // The wait reason the front door reports, observed while the supervisor waits.
        let mut wait = supervisor.subscribe_wait();
        let observe = async {
            while wait.changed().await.is_ok() {
                if let Some(reason) = wait.borrow().clone() {
                    return Some(reason);
                }
            }
            None
        };
        let (outcome, observed) = tokio::join!(
            timeout(Duration::from_secs(10), supervisor.run(rx)),
            timeout(Duration::from_secs(5), observe),
        );
        let reason = observed?.expect("the supervisor publishes its wait reason");
        assert!(
            reason.contains("test lease holder"),
            "the wait reason must name the holder: {reason}"
        );
        let error = outcome?.expect_err("a lock held past the bound must fail the supervisor");
        assert!(
            format!("{error:#}").contains("test lease holder"),
            "the error must name the holder: {error:#}"
        );
        assert!(
            wait.borrow()
                .as_deref()
                .is_some_and(|reason| reason.contains("test lease holder")),
            "the front door must retain the blocker after supervision fails: {:?}",
            *wait.borrow()
        );
        Ok(())
    })
    .await
}

const IDLE_MARKED_WORKER: &str = "import recovery_worker\nrecovery_worker.main()";

/// While a backend has not exited, the supervisor reports what it waits on at the configured
/// cadence, so a stuck start is visible in the daemon log instead of silent.
#[tokio::test]
async fn silent_backend_wait_is_reported_each_interval() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let (line_tx, mut lines) = tokio::sync::mpsc::unbounded_channel::<String>();
        let mut supervisor = db
            .marked_supervisor_with(home.path(), IDLE_MARKED_WORKER, move |config| {
                config.report_interval = Duration::from_millis(100);
                config.reporter = Arc::new(move |line: &str| {
                    let _ = line_tx.send(line.to_owned());
                });
            })
            .await?;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let mut reports = Vec::new();
        timeout(Duration::from_secs(10), async {
            while reports.len() < 3 {
                reports.push(lines.recv().await.expect("report channel open"));
            }
        })
        .await?;
        stop.send(true)?;
        assert_eq!(
            timeout(Duration::from_secs(10), task).await???,
            SupervisorExit::Stopped
        );
        while let Ok(line) = lines.try_recv() {
            reports.push(line);
        }
        assert!(
            reports
                .iter()
                .all(|line| line.contains("backend pid") && line.contains("waiting on its exit")),
            "{reports:?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn silent_backend_wait_writes_progress_to_startup_timings() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        // The readiness bootstrap creates this file; the supervisor adds progress only to it.
        let timings = home.path().join("logs").join("startup-timings.jsonl");
        std::fs::create_dir_all(timings.parent().context("timings parent")?)?;
        std::fs::write(&timings, "")?;
        let mut supervisor = db
            .marked_supervisor_with(home.path(), IDLE_MARKED_WORKER, |config| {
                config.report_interval = Duration::from_millis(100);
            })
            .await?;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let observed = timeout(Duration::from_secs(10), async {
            let mut poll = tokio::time::interval(Duration::from_millis(50));
            loop {
                poll.tick().await;
                let text = std::fs::read_to_string(&timings).unwrap_or_default();
                let progress = text
                    .lines()
                    .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                    .filter(|record| record["state"] == "progress")
                    .count();
                if progress >= 3 {
                    return progress;
                }
            }
        })
        .await;
        stop.send(true)?;
        assert_eq!(
            timeout(Duration::from_secs(10), task).await???,
            SupervisorExit::Stopped
        );
        ensure!(
            observed.is_ok(),
            "no progress reached startup timings during a silent wait: {:?}",
            std::fs::read_to_string(&timings).unwrap_or_default()
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn lease_lock_wait_writes_progress_to_startup_timings() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        // The harness creates this file before launch, so a wait that blocks before the
        // bootstrap child starts is recorded too.
        let timings = home.path().join("logs").join("startup-timings.jsonl");
        std::fs::create_dir_all(timings.parent().context("timings parent")?)?;
        std::fs::write(&timings, "")?;
        let lease = Arc::new(NamedLock::new(db.lease("lock-holder")?));
        let _held = lease.lock_as("test lease holder").await;
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
        let argv = backend_argv("pass")?;
        let mut config = backend_config(home.path(), &argv)?;
        config.lease_lock_limit = Duration::from_secs(1);
        config.report_interval = Duration::from_millis(100);
        let mut supervisor =
            BackendSupervisor::with_runner(Some(lease.clone()), claim, config, RunnerMode::Rust);
        let (_stop, rx) = watch::channel(false);
        let outcome = timeout(Duration::from_secs(10), supervisor.run(rx)).await?;
        outcome.expect_err("a lock held past the bound must fail the supervisor");
        let text = std::fs::read_to_string(&timings)?;
        let progress = text
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|record| record["state"] == "progress")
            .count();
        ensure!(
            progress >= 3,
            "no progress reached startup timings during a lease-lock wait: {text:?}"
        );
        Ok(())
    })
    .await
}

/// A frame publisher with no subscribers.
struct NoFrames;

impl FramePublisher for NoFrames {
    fn publish_frames(
        &self,
        _filter: &serde_json::Value,
        _frames: Vec<String>,
    ) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// A configuration store holding no row.
struct NoStoredEpoch;

impl ConfigEpochSource for NoStoredEpoch {
    fn read(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ConfigEpoch>> + Send + '_>> {
        Box::pin(async { Ok(ConfigEpoch::unpublished()) })
    }
}

const READY_UNTIL_EOF: &str = "import os,pathlib; (pathlib.Path(os.environ['GOBBY_HOME'])/'ready').write_text('ready'); open(int(os.environ['GOBBY_SUPERVISOR_FD']),'rb').read()";
/// A loss the pre-release monitor publishes without the lease lock leaves the session open. The
/// next lifetime acquires afresh and publishes Active.
#[tokio::test]
async fn authority_published_lost_without_the_lock_is_acquired_afresh() -> Result<()> {
    database_case(async |db| {
        let mut owner = db.lease("published-loss")?;
        assert!(owner.try_acquire().await?);
        let old = owner.fence().context("first authority")?.epoch;
        owner.loss().publish();
        assert_eq!(*owner.subscribe().borrow(), LeaseState::Lost);
        assert!(
            owner.try_acquire().await?,
            "the lease was not acquired again after its published loss"
        );
        assert_eq!(
            *owner.subscribe().borrow(),
            LeaseState::Active,
            "the lease watch stayed Lost after the lease was acquired again"
        );
        assert_eq!(
            owner.fence().context("new authority")?.epoch,
            old + 1,
            "a lease published as lost reused its spent authority"
        );
        owner.release().await
    })
    .await
}

/// Takes the lease a terminated session held, once PostgreSQL has freed its lock. The
/// bound is a hang guard: the terminated backend frees the lock as it exits.
async fn take_freed_lease(db: &TestDb, machine: &str) -> Result<ActiveDaemonLease> {
    let mut peer = db.lease(machine)?;
    timeout(Duration::from_secs(10), async {
        while !peer.try_acquire().await? {
            sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the terminated session's lease was never freed")??;
    Ok(peer)
}

impl TestDb {
    /// The fencing epoch of the lifecycle fixtures' deployment row.
    async fn epoch(&self) -> Result<i64> {
        Ok(self
            .admin
            .query_one(
                &format!(
                    "SELECT fencing_epoch FROM {}.deployment_runtime \
                     WHERE deployment_token = 'lifecycle-test'",
                    self.schema
                ),
                &[],
            )
            .await?
            .try_get(0)?)
    }
}

/// Ends the lease's dedicated PostgreSQL session, as a crashed or partitioned database would.
async fn terminate_lease_session(db: &TestDb, application: &str) -> Result<()> {
    let rows = db
        .admin
        .query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name=$1",
            &[&application],
        )
        .await?;
    ensure!(rows.len() == 1, "the lease session was not terminated");
    Ok(())
}

/// Waits until no session holds the lease's PostgreSQL lock. The bound is a hang guard.
async fn wait_until_unowned(db: &TestDb) -> Result<()> {
    let probe = db.lease("probe")?;
    timeout(Duration::from_secs(10), async {
        while probe.owner().await?.is_some() {
            sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the lease lock was never freed")?
}

/// Calls a native lease admin route in-process and decodes its JSON body.
pub(super) async fn lease_admin(
    state: &RuntimeState,
    method: Method,
    path: &str,
) -> Result<(StatusCode, serde_json::Value)> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())?;
    let response = gobby_daemon::lease::admin_api::handle(state, request).await;
    let status = response.status();
    let body = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
    Ok((status, body))
}

/// A family whose hooks report and can pause. `activate` signals `activating`, waits for
/// `proceed` when given.
/// `deactivate` records the lease state it first ran under, signals `deactivating`, and waits
/// for `resume` when given.
struct PausesHooks {
    lease: watch::Receiver<LeaseState>,
    activating: Arc<Notify>,
    proceed: Option<Arc<Notify>>,
    at_deactivate: Arc<Mutex<Option<LeaseState>>>,
    deactivating: Arc<Notify>,
    resume: Option<Arc<Notify>>,
}

impl PausesHooks {
    /// Hooks that never pause, with fresh handles.
    fn new(lease: watch::Receiver<LeaseState>) -> Self {
        Self {
            lease,
            activating: Arc::new(Notify::new()),
            proceed: None,
            at_deactivate: Arc::default(),
            deactivating: Arc::new(Notify::new()),
            resume: None,
        }
    }
}

impl RouteFamily<FrontDoorState> for PausesHooks {
    fn name(&self) -> &'static str {
        "fixture_pauses_hooks"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<FrontDoorState> {
        axum::Router::new()
    }

    fn activate<'a>(
        &'a self,
        _activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            // `notify_one` stores a permit, so a test that waits later still sees the signal.
            self.activating.notify_one();
            if let Some(proceed) = &self.proceed {
                proceed.notified().await;
            }
            Ok(())
        })
    }

    fn deactivate<'a>(&'a self, _mode: StopMode) -> BoxFut<'a, Result<(), StopFailure>> {
        Box::pin(async move {
            let state = *self.lease.borrow();
            self.at_deactivate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert(state);
            self.deactivating.notify_one();
            if let Some(resume) = &self.resume {
                resume.notified().await;
            }
            Ok(())
        })
    }
}

/// A runtime started through `RuntimeState::run` on a fresh lease, with its handles.
struct Runtime {
    state: Arc<RuntimeState>,
    worker: WorkerOps,
    lease: Arc<NamedLock<ActiveDaemonLease>>,
    observer: watch::Receiver<LeaseState>,
    application: String,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<Result<()>>,
    home: TempDir,
}

impl Runtime {
    async fn wait_for_worker_attachment(&self, previous: Option<u64>) -> Result<u64> {
        timeout(Duration::from_secs(60), async {
            loop {
                if let Some(client) = self.worker.current()
                    && Some(client.generation()) != previous
                {
                    return client.generation();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("waiting for a marked worker attachment")
    }

    async fn wait_for_terminal_restart(&self) -> Result<()> {
        let first = self.wait_for_worker_attachment(None).await?;
        fs::write(self.home.path().join("release-terminal-restart"), "")?;
        self.wait_for_worker_attachment(Some(first)).await?;
        Ok(())
    }
}

/// Starts `RuntimeState::run` with one family built from the lease's watch,
/// a 100 ms heartbeat and a `TERM_GRACE` drain unless `tune` changes them.
async fn start_runtime(
    db: &TestDb,
    machine: &str,
    script: &str,
    tune: impl FnOnce(&mut BackendConfig),
    family: impl FnOnce(watch::Receiver<LeaseState>) -> &'static dyn RouteFamily<FrontDoorState>,
) -> Result<Runtime> {
    start_runtime_serving(db, machine, script, (None, None), tune, family).await
}

fn hub_bootstrap() -> HubDatabaseBootstrap {
    HubDatabaseBootstrap {
        mode: RunMode::Hub,
        hub_daemon_url: None,
        hub_cert: None,
        database_url: None,
        api_key: None,
        daemon_url: None,
        bind_host: "127.0.0.1".into(),
        daemon_port: 0,
        websocket_port: 0,
        ui_port: 0,
        lease_heartbeat_timeout: gobby_core::bootstrap::DEFAULT_LEASE_HEARTBEAT_TIMEOUT,
        front_door: Default::default(),
    }
}

/// [`start_runtime`] with the families' serve pool and the public sockets.
async fn start_runtime_serving(
    db: &TestDb,
    machine: &str,
    script: &str,
    (serve_pool, native_ws): (Option<Arc<Pool>>, Option<NativeWs>),
    tune: impl FnOnce(&mut BackendConfig),
    family: impl FnOnce(watch::Receiver<LeaseState>) -> &'static dyn RouteFamily<FrontDoorState>,
) -> Result<Runtime> {
    let home = TempDir::new()?;
    let lease = db.lease(machine)?;
    let application = lease.application_name().to_owned();
    let observer = lease.subscribe();
    let lease = Arc::new(NamedLock::new(lease));
    let claim =
        claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
    let argv = backend_argv(script)?;
    let mut config = backend_config(home.path(), &argv)?;
    config
        .environment
        .insert("HOME".into(), home.path().as_os_str().to_owned());
    config.drain_timeout = TERM_GRACE;
    config.heartbeat_interval = Duration::from_millis(100);
    tune(&mut config);
    let write_token = config.write_token.clone();
    let supervisor =
        BackendSupervisor::with_runner(Some(Arc::clone(&lease)), claim, config, RunnerMode::Rust);
    let worker = supervisor.worker_ops();
    let state = Arc::new(RuntimeState {
        mode: RunMode::Hub,
        lease: Some(Arc::clone(&lease)),
        lease_state: Some(observer.clone()),
        backend: supervisor.subscribe(),
        backend_wait: supervisor.subscribe_wait(),
        write_token,
        terminal_route: Default::default(),
    });
    let family = family(observer.clone());
    let families = prepare(PrepareInputs {
        serve_pool,
        home: home.path().to_owned(),
        routes: BTreeMap::from([(family.name().to_owned(), RouteBackend::Native)]),
        publisher: Arc::new(NoFrames),
        backend: None,
        lease: Some(observer.clone()),
        epoch_source: Arc::new(NoStoredEpoch),
        cpu_count: 8,
        families: vec![family],
        extensions: Extensions::new(),
        startup: None,
    })
    .await
    .map_err(|failure| anyhow::anyhow!("{}: {}", failure.family, failure.message))?;
    let bootstrap = hub_bootstrap();
    let terminals = terminal_route_latch(&bootstrap.front_door.routes)?;
    let owner_home = home.path().to_owned();
    let (stop, shutdown) = watch::channel(false);
    let runner = Arc::clone(&state);
    let task = tokio::spawn(async move {
        runner
            .run(
                supervisor,
                shutdown,
                bootstrap,
                terminals,
                owner_home,
                (families, Default::default()),
                native_ws,
            )
            .await
    });
    Ok(Runtime {
        state,
        worker,
        lease,
        observer,
        application,
        stop,
        task,
        home,
    })
}

/// Counts its starts in `starts`. After the first worker attaches, the test releases it to
/// announce a terminal restart and exit. Later workers stay attached until the supervisor
/// closes their channel. The next lifetime's pre-spawn snapshot makes the old marker inert.
const RESTARTS_TERMINALS_ONCE: &str = r#"import asyncio
import os
from pathlib import Path

home = Path(os.environ['GOBBY_HOME'])
with (home / 'starts').open('a') as starts:
    starts.write('a')
(home / 'fixture.json').write_text('{"exit_on_spawn_marker":true}')

import recovery_worker as worker
from gobby.shutdown_intent import write_shutdown_intent

async def restart_after_attachment(spawn):
    if spawn != 1:
        return
    while not (home / 'release-terminal-restart').exists():
        await asyncio.sleep(worker.POLL_SECONDS)
    write_shutdown_intent('test', 'restart', os.getpid(), home=home,
                          details={'drain_terminals': True})
    os._exit(0)

worker._exit_on_spawn_marker = restart_after_attachment
worker.main()
"#;

const LINGERS_DURING_FIRST_DRAIN: &str = r#"import os
from pathlib import Path

home = Path(os.environ['GOBBY_HOME'])
(home / 'fixture.json').write_text(
    '{"by_spawn":{"1":{"on_sigterm":"ignore","linger_after_eof":true}}}'
)

import stop_worker

stop_worker.main()
"#;

#[tokio::test]
async fn a_promote_while_a_lost_lease_drains_is_refused_and_installs_no_epoch() -> Result<()> {
    database_case(async |db| {
        let runtime = start_runtime(
            db,
            "drain-promote-owner",
            LINGERS_DURING_FIRST_DRAIN,
            marked_worker_environment()?,
            |lease| Box::leak(Box::new(PausesHooks::new(lease))),
        )
        .await?;
        let _abort = AbortOnDrop(runtime.task.abort_handle());
        let mut observer = runtime.observer.clone();
        runtime.wait_for_worker_attachment(None).await?;
        let pid: i32 = fs::read_to_string(runtime.home.path().join("fixture-booted"))?.parse()?;
        ensure!(
            db.epoch().await? == 1,
            "the runtime did not acquire the first epoch"
        );
        terminate_lease_session(db, &runtime.application).await?;
        timeout(
            Duration::from_secs(10),
            observer.wait_for(|state| *state == LeaseState::Lost),
        )
        .await
        .context("the lost lease was never published")??;
        let signals = wait_for_file(&runtime.home.path().join("sigterm.jsonl")).await?;
        let received: serde_json::Value =
            serde_json::from_str(signals.lines().next().context("missing SIGTERM record")?)?;
        assert_eq!(received["pid"], pid);
        wait_until_unowned(db).await?;
        ensure!(
            !runtime.task.is_finished(),
            "the runtime ended before the drain"
        );
        // SAFETY: signal zero probes only the PID written by this test's backend.
        ensure!(
            unsafe { libc::kill(pid, 0) } == 0,
            "the backend was gone before the promote"
        );

        let (status, body) =
            lease_admin(&runtime.state, Method::POST, "/api/admin/lease/promote").await?;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "a promote during the lost lease's drain was not refused: {body}"
        );
        assert_eq!(body["detail"], LIFETIME_OPEN, "{body}");
        assert_eq!(db.epoch().await?, 1, "a refused promote installed an epoch");
        let (status, body) =
            lease_admin(&runtime.state, Method::POST, "/api/admin/lease/recover").await?;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "a recover during the lost lease's drain was not refused: {body}"
        );
        timeout(
            budget::ESCALATION + Duration::from_secs(10),
            observer.wait_for(|state| *state == LeaseState::Active),
        )
        .await
        .context("the run loop never acquired the lease again after the drain")??;
        assert_eq!(
            db.epoch().await?,
            2,
            "the run loop's own acquisition after the drain is the only new epoch"
        );
        runtime.stop.send(true)?;
        timeout(Duration::from_secs(30), runtime.task).await???;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_promote_after_the_lease_is_released_and_before_the_services_stop_is_refused()
-> Result<()> {
    database_case(async |db| {
        let resume = Arc::new(Notify::new());
        let deactivating = Arc::new(Notify::new());
        let (hook_resume, hook_deactivating) = (Arc::clone(&resume), Arc::clone(&deactivating));
        let runtime = start_runtime(
            db,
            "stopping-owner",
            IDLE_MARKED_WORKER,
            marked_worker_environment()?,
            move |lease| {
                Box::leak(Box::new(PausesHooks {
                    resume: Some(hook_resume),
                    deactivating: hook_deactivating,
                    ..PausesHooks::new(lease)
                }))
            },
        )
        .await?;
        let _abort = AbortOnDrop(runtime.task.abort_handle());
        runtime.wait_for_worker_attachment(None).await?;
        runtime.stop.send(true)?;
        timeout(Duration::from_secs(30), deactivating.notified())
            .await
            .context("the families were never deactivated")?;
        ensure!(
            !runtime.task.is_finished(),
            "the runtime ended before its services stopped"
        );

        let (status, body) =
            lease_admin(&runtime.state, Method::POST, "/api/admin/lease/promote").await?;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "a promote on a stopping daemon was not refused: {body}"
        );
        assert_eq!(body["detail"], LIFETIME_OPEN, "{body}");
        assert_eq!(db.epoch().await?, 1, "a stopping daemon installed an epoch");
        resume.notify_one();
        timeout(Duration::from_secs(30), runtime.task).await???;
        let (status, body) =
            lease_admin(&runtime.state, Method::POST, "/api/admin/lease/promote").await?;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "a promote after the runtime returned was not refused: {body}"
        );
        assert_eq!(
            db.epoch().await?,
            1,
            "a daemon that has stopped installed an epoch"
        );
        Ok(())
    })
    .await
}

/// Opens one guarded transaction; `Some` is the authority it was refused for.
async fn refusal(pool: &Pool) -> Result<Option<StaleAuthority>> {
    let outcome: Result<u64, TransactionError> = pool
        .transaction(None, async |txn| txn.execute("SELECT 1", &[]).await)
        .await;
    match outcome {
        Ok(_) => Ok(None),
        Err(TransactionError::Stale(stale)) => Ok(Some(stale)),
        Err(error) => Err(error.into()),
    }
}

/// Waits until the pool refuses as revoked. A lost lease refuses with the same value, so its
/// mark must be gone too. The bound is a hang guard.
async fn wait_until_revoked(pool: &Pool) -> Result<()> {
    timeout(Duration::from_secs(30), async {
        while pool.authority_lost() || refusal(pool).await? != Some(StaleAuthority::revoked()) {
            sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await
    .context("the serve pool was not revoked after its services stopped")?
}

#[tokio::test]
async fn the_serve_pool_writes_only_inside_an_admitted_lifetime() -> Result<()> {
    database_case(async |db| {
        db.admin
            .batch_execute(&format!(
                "GRANT USAGE ON SCHEMA {0} TO gobby_daemon_runtime; \
                 GRANT SELECT ON {0}.deployment_runtime TO gobby_daemon_runtime",
                db.schema
            ))
            .await?;
        let pool = db.pool()?;
        let prepared = TempDir::new()?;
        fs::write(prepared.path().join("machine_id"), "serve-pool-owner")?;
        RuntimeState::prepare(
            &hub_bootstrap(),
            prepared.path(),
            "secret",
            Some(Arc::clone(&pool)),
        )?
        .context("PID claim")?;
        assert_eq!(
            refusal(&pool).await?,
            Some(StaleAuthority::revoked()),
            "a prepared runtime's serve pool wrote before any lifetime"
        );

        let (activating, deactivating, resume) = (
            Arc::new(Notify::new()),
            Arc::new(Notify::new()),
            Arc::new(Notify::new()),
        );
        let hooks = (
            Arc::clone(&activating),
            Arc::clone(&deactivating),
            Arc::clone(&resume),
        );
        let runtime = start_runtime_serving(
            db,
            "serve-pool-owner",
            IDLE_MARKED_WORKER,
            (Some(Arc::clone(&pool)), None),
            marked_worker_environment()?,
            move |lease| {
                Box::leak(Box::new(PausesHooks {
                    activating: hooks.0,
                    deactivating: hooks.1,
                    resume: Some(hooks.2),
                    ..PausesHooks::new(lease)
                }))
            },
        )
        .await?;
        let _abort = AbortOnDrop(runtime.task.abort_handle());
        timeout(Duration::from_secs(30), activating.notified())
            .await
            .context("the first lifetime was never admitted")?;
        assert_eq!(refusal(&pool).await?, None, "the first lifetime's write");

        // A peer holds the lease from here, so the runtime stays between lifetimes.
        terminate_lease_session(db, &runtime.application).await?;
        let mut peer = take_freed_lease(db, "serve-pool-peer").await?;
        timeout(Duration::from_secs(30), deactivating.notified())
            .await
            .context("the lost lifetime's services were never stopped")?;
        assert_eq!(
            refusal(&pool).await?,
            Some(StaleAuthority::revoked()),
            "a stopping service is refused by its lost lease, before any epoch is read"
        );
        assert!(
            pool.authority_lost(),
            "a stopping service keeps the lost authority it was admitted under"
        );
        resume.notify_one();
        wait_until_revoked(&pool).await?;

        peer.release().await?;
        timeout(Duration::from_secs(30), activating.notified())
            .await
            .context("the second lifetime was never admitted")?;
        assert_eq!(db.epoch().await?, 3);
        assert_eq!(refusal(&pool).await?, None, "the second lifetime's write");

        resume.notify_one();
        runtime.stop.send(true)?;
        timeout(Duration::from_secs(30), runtime.task).await???;
        assert_eq!(
            refusal(&pool).await?,
            Some(StaleAuthority::revoked()),
            "the serve pool wrote after the runtime stopped"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_lease_lock_wait_that_ends_supervision_publishes_the_lease_as_lost() -> Result<()> {
    database_case(async |db| {
        let home = TempDir::new()?;
        let mut lease = db.lease("lock-wait-owner")?;
        ensure!(lease.try_acquire().await?, "fixture must hold lease");
        let application = lease.application_name().to_owned();
        let observer = lease.subscribe();
        let lease = Arc::new(NamedLock::new(lease));
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
        let argv = backend_argv(IGNORE_TERM)?;
        let mut config = backend_config(home.path(), &argv)?;
        config
            .environment
            .insert("HOME".into(), home.path().as_os_str().to_owned());
        config.drain_timeout = TERM_GRACE;
        config.heartbeat_interval = Duration::from_millis(100);
        config.lease_lock_limit = Duration::from_millis(500);
        let mut supervisor = BackendSupervisor::with_runner(
            Some(Arc::clone(&lease)),
            claim,
            config,
            RunnerMode::Rust,
        );
        let (_stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        wait_for_file(&home.path().join("ready")).await?;
        let held = lease.lock_as("test lease holder").await;
        // The heartbeat's lock wait fails at its bound, and supervision ends in the drain.
        wait_for_file(&home.path().join("term")).await?;

        assert_eq!(
            *observer.borrow(),
            LeaseState::Lost,
            "a lock wait that ended supervision left the lease watch reading Active"
        );
        assert!(
            held.fence().is_none(),
            "a lease published lost still offers its fence"
        );
        let probe = db.lease("lock-wait-probe")?;
        assert_eq!(
            probe.owner().await?.map(|owner| owner.application_name),
            Some(application),
            "the failed lock wait touched the lease session"
        );
        drop(held);
        assert_eq!(
            timeout(LEASE_LOSS_JOIN_LIMIT, task)
                .await
                .context("joining supervisor after lease-lock heartbeat failure")???,
            SupervisorExit::LeaseLost
        );
        let mut peer = db.lease("lock-wait-peer")?;
        assert!(
            peer.try_acquire().await?,
            "the lease was not released after supervision ended"
        );
        peer.release().await
    })
    .await
}

#[tokio::test]
async fn a_restart_of_the_terminals_hands_the_lease_to_the_next_lifetime_at_the_same_epoch()
-> Result<()> {
    database_case(async |db| {
        let at_deactivate: Arc<Mutex<Option<LeaseState>>> = Arc::default();
        let hook_seen = Arc::clone(&at_deactivate);
        let runtime = start_runtime(
            db,
            "restart-owner",
            RESTARTS_TERMINALS_ONCE,
            marked_worker_environment()?,
            move |lease| {
                Box::leak(Box::new(PausesHooks {
                    at_deactivate: hook_seen,
                    ..PausesHooks::new(lease)
                }))
            },
        )
        .await?;
        let _abort = AbortOnDrop(runtime.task.abort_handle());
        let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut watched = runtime.observer.clone();
        let counted = Arc::clone(&changes);
        let counter = tokio::spawn(async move {
            if watched
                .wait_for(|state| *state == LeaseState::Active)
                .await
                .is_err()
            {
                return;
            }
            while watched.changed().await.is_ok() {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let _counter = AbortOnDrop(counter.abort_handle());
        runtime.wait_for_terminal_restart().await?;

        // Every assertion but the last is made before the stop, whose release publishes.
        assert_eq!(
            fs::read_to_string(runtime.home.path().join("starts"))?,
            "aa"
        );
        assert_eq!(
            *at_deactivate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(LeaseState::Active),
            "the first lifetime's teardown did not run under the kept lease"
        );
        assert_eq!(
            changes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the lease watch changed between the two lifetimes"
        );
        assert_eq!(*runtime.observer.borrow(), LeaseState::Active);
        assert_eq!(db.epoch().await?, 1, "the restart rotated the epoch");
        assert_eq!(
            runtime
                .lease
                .lock_as("test")
                .await
                .fence()
                .map(|fence| fence.epoch),
            Some(1),
            "the next lifetime does not hold the first epoch"
        );
        let (status, body) =
            lease_admin(&runtime.state, Method::GET, "/api/admin/lease/status").await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["mode"], "active", "{body}");
        runtime.stop.send(true)?;
        timeout(Duration::from_secs(30), runtime.task).await???;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_restart_of_the_terminals_keeps_the_sockets_open_until_the_stop() -> Result<()> {
    database_case(async |db| {
        let mut socket = OpenSocket::start().await;
        let runtime = start_runtime_serving(
            db,
            "restart-sockets-owner",
            RESTARTS_TERMINALS_ONCE,
            (None, Some(socket.native())),
            marked_worker_environment()?,
            |lease| Box::leak(Box::new(PausesHooks::new(lease))),
        )
        .await?;
        let _abort = AbortOnDrop(runtime.task.abort_handle());
        runtime.wait_for_terminal_restart().await?;
        socket.relays().await;
        runtime.stop.send(true)?;
        timeout(Duration::from_secs(30), runtime.task).await???;
        assert_eq!(socket.closed().await, (1001, "Server shutting down".into()));
        Ok(())
    })
    .await
}

/// The lease session's last statement and when its state last changed (seconds since the
/// epoch). The fixture role owns both sessions, so `query` is readable.
async fn lease_session_activity(db: &TestDb, application: &str) -> Result<(String, f64)> {
    let rows = db
        .admin
        .query(
            "SELECT query, EXTRACT(EPOCH FROM state_change)::double precision \
             FROM pg_stat_activity WHERE application_name = $1",
            &[&application],
        )
        .await?;
    ensure!(rows.len() == 1, "the lease session is not listed once");
    Ok((rows[0].try_get(0)?, rows[0].try_get(1)?))
}
/// Waits for the paused activation, ends the lease session under it, waits until the lease
/// sees its socket closed, and returns a peer that holds the freed lease. The peer keeps the
/// run loop in standby afterwards, so no second activation pauses.
async fn end_the_session_during_activation(
    db: &TestDb,
    runtime: &Runtime,
    activating: &Notify,
) -> Result<ActiveDaemonLease> {
    timeout(Duration::from_secs(30), activating.notified())
        .await
        .context("the family was never activated")?;
    terminate_lease_session(db, &runtime.application).await?;
    timeout(Duration::from_secs(10), async {
        while runtime.lease.lock_as("test").await.fence().is_some() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the lease never saw its session closed")?;
    take_freed_lease(db, "activation-peer").await
}

#[tokio::test]
async fn a_lease_session_that_ends_during_activation_leaves_no_active_watch_at_the_stop()
-> Result<()> {
    database_case(async |db| {
        let (activating, proceed) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let deactivating = Arc::new(Notify::new());
        let at_deactivate: Arc<Mutex<Option<LeaseState>>> = Arc::default();
        let (hook_activating, hook_proceed) = (Arc::clone(&activating), Arc::clone(&proceed));
        let (hook_deactivating, hook_seen) =
            (Arc::clone(&deactivating), Arc::clone(&at_deactivate));
        let runtime = start_runtime(
            db,
            "activation-owner",
            READY_UNTIL_EOF,
            |_| {},
            move |lease| {
                Box::leak(Box::new(PausesHooks {
                    activating: hook_activating,
                    proceed: Some(hook_proceed),
                    at_deactivate: hook_seen,
                    deactivating: hook_deactivating,
                    ..PausesHooks::new(lease)
                }))
            },
        )
        .await?;
        let _abort = AbortOnDrop(runtime.task.abort_handle());
        let mut peer = end_the_session_during_activation(db, &runtime, &activating).await?;
        proceed.notify_one();
        timeout(Duration::from_secs(30), deactivating.notified())
            .await
            .context("the families were never deactivated")?;

        let seen = *at_deactivate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            matches!(seen, Some(state) if state != LeaseState::Active),
            "the families were deactivated under an Active watch on a dead lease: {seen:?}"
        );
        runtime.stop.send(true)?;
        timeout(Duration::from_secs(30), runtime.task).await???;
        peer.release().await
    })
    .await
}

#[tokio::test]
async fn a_lease_lock_error_at_the_lifetime_start_leaves_no_active_watch_at_the_stop() -> Result<()>
{
    database_case(async |db| {
        let (activating, proceed) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let deactivating = Arc::new(Notify::new());
        let at_deactivate: Arc<Mutex<Option<LeaseState>>> = Arc::default();
        let (hook_activating, hook_proceed) = (Arc::clone(&activating), Arc::clone(&proceed));
        let hook_deactivating = Arc::clone(&deactivating);
        let hook_seen = Arc::clone(&at_deactivate);
        let runtime = start_runtime(
            db,
            "entry-lock-owner",
            READY_UNTIL_EOF,
            |config| config.lease_lock_limit = Duration::from_millis(500),
            move |lease| {
                Box::leak(Box::new(PausesHooks {
                    activating: hook_activating,
                    proceed: Some(hook_proceed),
                    at_deactivate: hook_seen,
                    deactivating: hook_deactivating,
                    ..PausesHooks::new(lease)
                }))
            },
        )
        .await?;
        let _abort = AbortOnDrop(runtime.task.abort_handle());
        timeout(Duration::from_secs(30), activating.notified())
            .await
            .context("the family was never activated")?;
        let held = runtime.lease.lock_as("test lease holder").await;
        proceed.notify_one();
        timeout(Duration::from_secs(30), deactivating.notified())
            .await
            .context("the families were never deactivated")?;
        drop(held);
        let joined = timeout(Duration::from_secs(30), runtime.task).await??;

        let seen = *at_deactivate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            seen,
            Some(LeaseState::Lost),
            "a lease lock error at the lifetime start left the watch Active through the stop"
        );
        assert!(
            joined.is_err(),
            "the runtime did not fail on the lease lock error: {joined:?}"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn the_supervised_lifetime_spawns_only_after_a_heartbeat_on_the_lease_session() -> Result<()>
{
    database_case(async |db| {
        let home = TempDir::new()?;
        let mut lease = db.lease("admission-heartbeat-owner")?;
        ensure!(lease.try_acquire().await?, "fixture must hold lease");
        let application = lease.application_name().to_owned();
        let (before, changed_before) = lease_session_activity(db, &application).await?;
        ensure!(
            before != "SELECT 1",
            "the acquisition's last statement was already a heartbeat"
        );
        let lease = Arc::new(NamedLock::new(lease));
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
        let mut config = backend_config(home.path(), &backend_argv(READY_UNTIL_EOF)?)?;
        config
            .environment
            .insert("HOME".into(), home.path().as_os_str().to_owned());
        config.heartbeat_interval = Duration::from_secs(3600);
        let mut supervisor =
            BackendSupervisor::with_runner(Some(lease), claim, config, RunnerMode::Rust);
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        wait_for_file(&home.path().join("ready")).await?;
        let (after, changed_after) = lease_session_activity(db, &application).await?;

        assert_eq!(
            after, "SELECT 1",
            "the worker was spawned with no heartbeat on the lease session"
        );
        assert!(
            changed_after > changed_before,
            "the lease session did not run a statement before spawn"
        );
        stop.send(true)?;
        assert_eq!(
            timeout(Duration::from_secs(30), task).await???,
            SupervisorExit::Stopped
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn failed_periodic_admission_releases_the_lease_and_spawns_no_worker() -> Result<()> {
    use gobby_core::{bootstrap::RunMode, family::FamilyContext, recovery_step::RecoveryProgress};
    use gobby_daemon::lifecycle::{recovery::driver::RecoveryDriver, worker_handshake::RunnerMode};
    use gobby_daemon::periodic::{AdmissionDeps, Cadence, GroupOrigin, GroupSpec, Registry};

    database_case(async |db| {
        let home = TempDir::new()?;
        let mut lease = db.lease("periodic-admission-owner")?;
        ensure!(lease.try_acquire().await?, "fixture must hold the lease");
        let lease = Arc::new(NamedLock::new(lease));
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
        let config = backend_config(home.path(), &backend_argv(READY_UNTIL_EOF)?)?;
        let recovery = RecoveryDriver::new(
            &[],
            Vec::new(),
            Vec::new(),
            FamilyContext::unconfigured(),
            RecoveryProgress::new(),
            RunMode::Standalone,
            0,
        );
        let registry = || {
            // The monitor group requires a native binding that this registry omits.
            Arc::new(Registry::new(vec![GroupSpec {
                group: "agent-monitor".into(),
                origin: GroupOrigin::WorkerRow,
                segments: Vec::new(),
                slots: Vec::new(),
                node_slots: None,
                hub_only: true,
                iteration_timeout: None,
                cadence: Cadence {
                    first_run: Duration::ZERO,
                    next: Duration::from_secs(1),
                },
            }]))
        };
        let mut supervisor = BackendSupervisor::with_runner(
            Some(Arc::clone(&lease)),
            claim,
            config,
            RunnerMode::Rust,
        )
        .with_recovery(Arc::new(recovery))
        .with_periodic(registry, AdmissionDeps { hub: true });
        let (_stop, rx) = watch::channel(false);
        let error = timeout(Duration::from_secs(10), supervisor.run(rx))
            .await?
            .expect_err("missing native binding must refuse lease work");

        assert!(format!("{error:#}").contains("UnknownStep"), "{error:#}");
        assert!(!home.path().join("ready").exists());
        assert!(
            lease.lock_as("test").await.fence().is_none(),
            "the failed lifetime kept its lease"
        );
        let mut after = db.lease("after-failed-admission")?;
        assert!(
            after.try_acquire().await?,
            "the lease was released at the failure"
        );
        after.release().await
    })
    .await
}

/// Counts starts before importing the marked fixture, then crashes when the test releases it.
const EXITS_WHEN_TOLD: &str = r#"import asyncio
import os
from pathlib import Path

home = Path(os.environ['GOBBY_HOME'])
with (home / 'starts').open('a') as starts:
    starts.write('a')
(home / 'fixture.json').write_text('{"exit_on_spawn_marker":true}')

import recovery_worker as worker

async def exit_when_released(_spawn):
    while not (home / 'leave').exists():
        await asyncio.sleep(worker.POLL_SECONDS)
    os._exit(1)

worker._exit_on_spawn_marker = exit_when_released
worker.main()
"#;

/// A supervisor on an acquired lease, with the handles the lease lock wait tests read.
struct Supervised {
    home: TempDir,
    lease: Arc<NamedLock<ActiveDaemonLease>>,
    observer: watch::Receiver<LeaseState>,
    application: String,
    supervisor: BackendSupervisor,
    worker: WorkerOps,
    /// Every line the supervisor reports, a lease lock wait's included.
    lines: UnboundedReceiver<String>,
}

/// Builds a [`Supervised`] with a 100 ms heartbeat and the native drain, applying `tune` last.
async fn supervised(
    db: &TestDb,
    machine: &str,
    script: &str,
    tune: impl FnOnce(&mut BackendConfig),
) -> Result<Supervised> {
    let home = TempDir::new()?;
    let mut lease = db.lease(machine)?;
    ensure!(lease.try_acquire().await?, "fixture must hold lease");
    let application = lease.application_name().to_owned();
    let observer = lease.subscribe();
    let lease = Arc::new(NamedLock::new(lease));
    let claim =
        claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
    let argv = backend_argv(script)?;
    let mut config = backend_config(home.path(), &argv)?;
    config
        .environment
        .insert("HOME".into(), home.path().as_os_str().to_owned());
    marked_worker_environment()?(&mut config);
    config.heartbeat_interval = Duration::from_millis(100);
    let (line_tx, lines) = tokio::sync::mpsc::unbounded_channel::<String>();
    config.reporter = Arc::new(move |line: &str| {
        let _ = line_tx.send(line.to_owned());
    });
    tune(&mut config);
    let supervisor =
        BackendSupervisor::with_runner(Some(Arc::clone(&lease)), claim, config, RunnerMode::Rust);
    let worker = supervisor.worker_ops();
    Ok(Supervised {
        home,
        lease,
        observer,
        application,
        supervisor,
        worker,
        lines,
    })
}

/// A startup budget far above the supervised heartbeat's own lock bound, and a report each
/// 100 ms, so a lease lock wait is reported almost at once.
fn long_lock_budget(config: &mut BackendConfig) {
    config.lease_lock_limit = Duration::from_secs(30);
    config.report_interval = Duration::from_millis(100);
}

/// Waits until the supervisor reports a wait on the lease lock the test holds, which shows
/// that a heartbeat is queued on it. The bound is a hang guard.
async fn wait_for_lock_wait(lines: &mut UnboundedReceiver<String>) -> Result<()> {
    timeout(Duration::from_secs(5), async {
        while let Some(line) = lines.recv().await {
            if line.contains("lease lock held by test lease holder") {
                return Ok(());
            }
        }
        anyhow::bail!("the reporter closed before a lease lock wait was reported")
    })
    .await
    .context("no lease lock wait was reported")?
}

/// A hold on the marker read after an exit: the sender that sets it, the signal that the
/// supervisor is parked in the read, and the hold to pass to `hold_exit_reads`.
fn exit_read_hold() -> (watch::Sender<bool>, Arc<Notify>, ExitReadHold) {
    let (held, receiver) = watch::channel(false);
    let parked = Arc::new(Notify::new());
    let hold = ExitReadHold {
        held: receiver,
        parked: Arc::clone(&parked),
    };
    (held, parked, hold)
}

/// Whether the process `pid` is gone within `bound`, probed every 10 ms.
async fn gone_within(pid: i32, bound: Duration) -> bool {
    timeout(bound, async {
        // SAFETY: signal zero only probes the PID this test's backend wrote.
        while unsafe { libc::kill(pid, 0) } == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

/// Whether the lease watch reads `state` within `bound`.
async fn lease_within(
    observer: &mut watch::Receiver<LeaseState>,
    bound: Duration,
    state: LeaseState,
) -> bool {
    timeout(bound, observer.wait_for(|current| *current == state))
        .await
        .is_ok_and(|seen| seen.is_ok())
}

/// Whether the backend status satisfies `predicate` within `bound`.
async fn status_within(
    status: &mut watch::Receiver<BackendStatus>,
    bound: Duration,
    predicate: impl Fn(&BackendStatus) -> bool,
) -> bool {
    timeout(bound, status.wait_for(|current| predicate(current)))
        .await
        .is_ok_and(|seen| seen.is_ok())
}

async fn supervised_worker_pid(worker: &WorkerOps, home: &Path) -> Result<i32> {
    timeout(Duration::from_secs(60), async {
        while worker.current().is_none() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for the marked worker attachment before the lock probe")?;
    Ok(fs::read_to_string(home.join("fixture-booted"))?.parse()?)
}

async fn supervised_worker_sigterm(home: &Path, pid: i32) -> Result<()> {
    let signals = wait_for_file(&home.join("sigterm.jsonl")).await?;
    let received: serde_json::Value =
        serde_json::from_str(signals.lines().next().context("missing SIGTERM record")?)?;
    assert_eq!(received["pid"], pid);
    Ok(())
}

#[tokio::test]
async fn a_heartbeat_that_misses_the_lease_lock_marks_the_fence_before_lost_is_seen() -> Result<()>
{
    database_case(async |db| {
        let run = supervised(
            db,
            "mark-lock-wait-owner",
            LINGERS_DURING_FIRST_DRAIN,
            |config| config.lease_lock_limit = Duration::from_millis(500),
        )
        .await?;
        let mut supervisor = run.supervisor;
        let (_stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        supervised_worker_pid(&run.worker, run.home.path()).await?;
        let held = run.lease.lock_as("test lease holder").await;
        let parked = Parked::on(&held)?;

        timeout(Duration::from_secs(30), async {
            while parked.marked().is_none() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("the lease was never published lost")?;
        drop(held);

        assert_eq!(parked.marked(), MARKED_FIRST);
        timeout(Duration::from_secs(60), task)
            .await
            .context("the supervisor never ended")??
            .ok();
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_lease_lock_wait_in_the_pre_release_heartbeat_does_not_hold_the_worker_drain()
-> Result<()> {
    database_case(async |db| {
        let run = supervised(
            db,
            "drain-lock-wait-owner",
            LINGERS_DURING_FIRST_DRAIN,
            |config| config.lease_lock_limit = Duration::from_secs(10),
        )
        .await?;
        let mut supervisor = run.supervisor;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        let pid = supervised_worker_pid(&run.worker, run.home.path()).await?;
        let stopped_at = Instant::now();
        stop.send(true)?;
        // The TERM record shows the drain is running before the lock is taken.
        supervised_worker_sigterm(run.home.path(), pid).await?;
        let held = run.lease.lock_as("test lease holder").await;

        let gone = gone_within(pid, budget::ESCALATION.saturating_sub(stopped_at.elapsed())).await;
        assert!(
            gone,
            "the backend outlived its drain bound while a heartbeat waited on the lease lock"
        );
        drop(held);
        assert_eq!(
            timeout(Duration::from_secs(30), task).await???,
            SupervisorExit::Stopped
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_shutdown_while_a_heartbeat_waits_on_the_lease_lock_sends_term_at_once() -> Result<()> {
    database_case(async |db| {
        let mut run = supervised(
            db,
            "shutdown-lock-wait-owner",
            LINGERS_DURING_FIRST_DRAIN,
            long_lock_budget,
        )
        .await?;
        let mut supervisor = run.supervisor;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        let pid = supervised_worker_pid(&run.worker, run.home.path()).await?;
        let held = run.lease.lock_as("test lease holder").await;
        let held_at = Instant::now();
        wait_for_lock_wait(&mut run.lines).await?;
        let stopped_at = Instant::now();
        stop.send(true)?;

        timeout(
            Duration::from_secs(3),
            supervised_worker_sigterm(run.home.path(), pid),
        )
        .await
        .context(
            "no TERM reached the backend within 3 s of a stop sent during a lease lock wait",
        )??;
        let lost = lease_within(
            &mut run.observer,
            (HEARTBEAT_LOCK_LIMIT + Duration::from_secs(3)).saturating_sub(held_at.elapsed()),
            LeaseState::Lost,
        )
        .await;
        assert!(
            lost,
            "the lease watch did not read Lost at the heartbeat's own lock bound"
        );
        let gone = gone_within(pid, budget::ESCALATION.saturating_sub(stopped_at.elapsed())).await;
        assert!(
            gone,
            "the backend outlived its drain bound while a heartbeat waited on the lease lock"
        );
        drop(held);
        assert_eq!(
            timeout(Duration::from_secs(30), task).await???,
            SupervisorExit::Stopped
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_worker_exit_is_seen_while_a_heartbeat_waits_on_the_lease_lock() -> Result<()> {
    database_case(async |db| {
        let mut run = supervised(
            db,
            "exit-lock-wait-owner",
            EXITS_WHEN_TOLD,
            long_lock_budget,
        )
        .await?;
        let mut status = run.supervisor.subscribe();
        let mut supervisor = run.supervisor;
        let (_stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        supervised_worker_pid(&run.worker, run.home.path()).await?;
        let held = run.lease.lock_as("test lease holder").await;
        let held_at = Instant::now();
        wait_for_lock_wait(&mut run.lines).await?;
        fs::write(run.home.path().join("leave"), "leave")?;

        let backoff = status_within(&mut status, Duration::from_secs(3), |current| {
            matches!(current, BackendStatus::Backoff { .. })
        })
        .await;
        assert!(
            backoff,
            "the worker's exit was not acted on while a heartbeat waited on the lease lock: {:?}",
            *status.borrow()
        );
        let lost = lease_within(
            &mut run.observer,
            (HEARTBEAT_LOCK_LIMIT + Duration::from_secs(3)).saturating_sub(held_at.elapsed()),
            LeaseState::Lost,
        )
        .await;
        assert!(
            lost,
            "the lease watch did not read Lost at the heartbeat's own lock bound"
        );
        assert_eq!(
            fs::read_to_string(run.home.path().join("starts"))?,
            "a",
            "a worker was spawned without a verified heartbeat"
        );
        drop(held);
        assert_eq!(
            timeout(Duration::from_secs(30), task).await???,
            SupervisorExit::LeaseLost
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_lease_is_published_lost_before_its_release_waits_on_the_lease_lock() -> Result<()> {
    database_case(async |db| {
        let mut run = supervised(db, "release-wait-owner", IDLE_MARKED_WORKER, |config| {
            config.lease_lock_limit = Duration::from_secs(30);
            // No heartbeat is due again once the first has run, so none can be the publisher.
            config.heartbeat_interval = Duration::from_secs(3600);
        })
        .await?;
        let mut status = run.supervisor.subscribe();
        let mut supervisor = run.supervisor;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        supervised_worker_pid(&run.worker, run.home.path()).await?;
        let held = run.lease.lock_as("test lease holder").await;
        ensure!(
            *run.observer.borrow() == LeaseState::Active,
            "the lease was not Active before stop"
        );
        stop.send(true)?;

        let lost = lease_within(&mut run.observer, Duration::from_secs(3), LeaseState::Lost).await;
        assert!(
            lost,
            "the lease watch read Active while the release waited on the lease lock"
        );
        let stopped = status_within(&mut status, Duration::from_secs(3), |current| {
            matches!(current, BackendStatus::Stopped)
        })
        .await;
        assert!(stopped, "the lifetime never reached its release");
        assert!(
            held.fence().is_none(),
            "a lease published lost still offers its fence"
        );
        let probe = db.lease("release-wait-probe")?;
        assert_eq!(
            probe.owner().await?.map(|owner| owner.application_name),
            Some(run.application.clone()),
            "the lease session no longer holds the lease lock before its release"
        );
        assert!(
            !task.is_finished(),
            "the lifetime ended while its release waited on the lease lock"
        );
        drop(held);
        assert_eq!(
            timeout(Duration::from_secs(30), task).await???,
            SupervisorExit::Stopped
        );
        assert_eq!(*run.observer.borrow(), LeaseState::Standby);
        assert!(
            probe.owner().await?.is_none(),
            "the release left the lease lock held"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_heartbeat_queued_on_the_lease_lock_is_polled_through_a_pending_marker_read_after_a_worker_exit()
-> Result<()> {
    database_case(async |db| {
        let mut run = supervised(db, "exit-read-owner", EXITS_WHEN_TOLD, long_lock_budget).await?;
        let (hold, parked, exit_hold) = exit_read_hold();
        run.supervisor.hold_exit_reads(exit_hold);
        let mut status = run.supervisor.subscribe();
        let mut supervisor = run.supervisor;
        let (_stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        supervised_worker_pid(&run.worker, run.home.path()).await?;
        let held = run.lease.lock_as("test lease holder").await;
        wait_for_lock_wait(&mut run.lines).await?;
        hold.send(true)?;
        fs::write(run.home.path().join("leave"), "leave")?;

        let in_read = timeout(Duration::from_secs(3), parked.notified())
            .await
            .is_ok();
        assert!(
            in_read,
            "the worker's exit was not seen while a heartbeat waited on the lease lock"
        );
        drop(held);
        let returned = timeout(Duration::from_secs(3), run.lease.lock_as("test probe"))
            .await
            .is_ok();
        assert!(
            returned,
            "the heartbeat queued on the lease lock was not polled during the marker read"
        );
        terminate_lease_session(db, &run.application).await?;
        let lost = lease_within(&mut run.observer, Duration::from_secs(3), LeaseState::Lost).await;
        assert!(
            lost,
            "a heartbeat that failed beside the marker read did not publish Lost"
        );
        assert!(
            matches!(*status.borrow(), BackendStatus::Stopped),
            "the marker read ended before its hold was released: {:?}",
            *status.borrow()
        );
        hold.send(false)?;
        let backoff = status_within(&mut status, Duration::from_secs(3), |current| {
            matches!(current, BackendStatus::Backoff { .. })
        })
        .await;
        assert!(
            backoff,
            "the marker read's own result was not acted on: {:?}",
            *status.borrow()
        );
        assert_eq!(
            timeout(Duration::from_secs(30), task).await???,
            SupervisorExit::LeaseLost
        );
        assert_eq!(
            fs::read_to_string(run.home.path().join("starts"))?,
            "a",
            "a worker was spawned on a lost lease"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_heartbeat_queued_on_the_lease_lock_is_polled_through_a_pending_marker_read_after_a_shutdown_drain()
-> Result<()> {
    database_case(async |db| {
        let mut run = supervised(
            db,
            "drain-read-owner",
            "import stop_worker\nstop_worker.main()",
            long_lock_budget,
        )
        .await?;
        let (hold, parked, exit_hold) = exit_read_hold();
        run.supervisor.hold_exit_reads(exit_hold);
        let mut supervisor = run.supervisor;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        supervised_worker_pid(&run.worker, run.home.path()).await?;
        let held = run.lease.lock_as("test lease holder").await;
        wait_for_lock_wait(&mut run.lines).await?;
        hold.send(true)?;
        stop.send(true)?;

        let in_read = timeout(TERM_GRACE + Duration::from_secs(3), parked.notified())
            .await
            .is_ok();
        assert!(
            in_read,
            "the shutdown drain did not reach its marker read while a heartbeat waited on the lease lock"
        );
        drop(held);
        let returned = timeout(Duration::from_secs(3), run.lease.lock_as("test probe"))
            .await
            .is_ok();
        assert!(
            returned,
            "the heartbeat queued on the lease lock was not polled during the marker read"
        );
        hold.send(false)?;
        assert_eq!(
            timeout(Duration::from_secs(30), task).await???,
            SupervisorExit::Stopped
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_lease_lock_held_for_four_seconds_costs_no_lifetime() -> Result<()> {
    database_case(async |db| {
        let mut run = supervised(db, "short-lock-owner", EXITS_WHEN_TOLD, long_lock_budget).await?;
        let mut supervisor = run.supervisor;
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(async move { supervisor.run(rx).await });
        let _abort = AbortOnDrop(task.abort_handle());
        let pid = supervised_worker_pid(&run.worker, run.home.path()).await?;
        run.observer.borrow_and_update();
        let held = run.lease.lock_as("test lease holder").await;
        let held_at = Instant::now();
        wait_for_lock_wait(&mut run.lines).await?;
        // The lock is held for 4 s from taking it, one status probe's worth and less than the
        // heartbeat's own lock bound, and the watch is watched for 1 s after it is dropped.
        let hold = Duration::from_secs(4).saturating_sub(held_at.elapsed());
        let changed_while_held = timeout(hold, run.observer.changed()).await.is_ok();
        drop(held);
        let changed_after = timeout(Duration::from_secs(1), run.observer.changed())
            .await
            .is_ok();

        assert!(
            !changed_while_held && !changed_after,
            "a 4 s lease lock hold changed the lease watch to {:?}",
            *run.observer.borrow()
        );
        assert_eq!(*run.observer.borrow(), LeaseState::Active);
        assert_eq!(
            fs::read_to_string(run.home.path().join("starts"))?,
            "a",
            "a 4 s lease lock hold cost the worker"
        );
        // SAFETY: signal zero only probes the PID this test's backend wrote.
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            0,
            "a 4 s lease lock hold cost the worker"
        );
        assert!(
            !task.is_finished(),
            "a 4 s lease lock hold ended the lifetime"
        );
        stop.send(true)?;
        assert_eq!(
            timeout(Duration::from_secs(30), task).await???,
            SupervisorExit::Stopped
        );
        Ok(())
    })
    .await
}

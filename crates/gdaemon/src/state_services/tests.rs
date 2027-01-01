pub(crate) mod comms_end;
mod exit_budget;
#[cfg(unix)]
mod restart;

use super::*;
use gobby_core::bootstrap::RouteBackend;
use gobby_terminals::host::{EpochAuthority, EpochBinding, HostFailure, HostOptions};
use gobby_terminals::ws::TerminalLease;
use serde_json::Value;
use std::{pin::Pin, time::Duration};
use uuid::Uuid;

#[test]
fn report_terminal_host_failure_marks_and_returns_line() {
    let ctx = FamilyContext::unconfigured();

    let line = report_terminal_host_failure(&ctx, "boom");

    assert_eq!(line, "gdaemon terminal host: boom");
    assert!(ctx.degraded().contains("gterm_host"));
}

struct NoFrames;

impl gobby_core::family::FramePublisher for NoFrames {
    fn publish_frames(
        &self,
        _: &Value,
        _: Vec<String>,
    ) -> std::result::Result<(), gobby_core::family::PublishRefused> {
        Err(gobby_core::family::PublishRefused)
    }
}

/// A process with a terminal handle, a serve pool that is never connected, and the
/// terminal family activated as `backend`.
fn terminal_process(backend: RouteBackend) -> Result<ProcessFamilies> {
    terminal_process_with(backend, gobby_core::family::Extensions::new())
}

/// [`terminal_process`] with `extensions` in its context beside the terminal handle.
pub(super) fn terminal_process_with(
    backend: RouteBackend,
    mut extensions: gobby_core::family::Extensions,
) -> Result<ProcessFamilies> {
    use gobby_core::family::{ConfigEpoch, ContextParts, config_channel};
    extensions.insert(TerminalHandle::default());
    let pool = Pool::build(
        "postgresql://fixture@127.0.0.1:1/fixture",
        gobby_core::postgres_pool::PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-terminal-ws-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?;
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let family = crate::front_door::routes::FAMILIES
        .iter()
        .copied()
        .find(|family| family.name() == gobby_terminals::FAMILY_NAME)
        .context("the terminal family is registered")?;
    Ok(ProcessFamilies {
        ctx: FamilyContext::new(ContextParts {
            publisher: Arc::new(NoFrames),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::new(pool)),
            config,
            home: std::path::PathBuf::new(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        }),
        activation: vec![ActivationEntry { family, backend }],
        config_read: true,
        start_warnings: Vec::new(),
    })
}

#[tokio::test]
async fn the_terminal_lease_is_bound_at_start_and_settled_at_stop() -> Result<()> {
    use gobby_terminals::family::WsRoutes;
    use gobby_terminals::leases::{Error, Requester, Viewer};
    use gobby_terminals::repository::Backend;
    let home = tempfile::tempdir()?;
    for (route, backend, bound) in [
        (RouteBackend::Proxy, RouteBackend::Native, true),
        (RouteBackend::Proxy, RouteBackend::Proxy, false),
        // The owner of the host always serves its viewers, because Python cannot reach it.
        (RouteBackend::Native, RouteBackend::Native, true),
    ] {
        let families = terminal_process(backend)?;
        let handle = families
            .ctx
            .extension::<TerminalHandle>()
            .context("the process has a terminal handle")?;
        let mut bootstrap =
            gobby_core::bootstrap::parse_hub_database_bootstrap("bind_host: 127.0.0.1\n")?
                .context("fixture bootstrap")?;
        let name = gobby_terminals::FAMILY_NAME.to_owned();
        bootstrap.front_door.routes.insert(name, route);
        let latch = RouteLatch::new(route, WsRoutes::Registered)?;
        let token = TokenSlot::default();
        let services = ActiveServices::start(
            &bootstrap,
            &latch,
            home.path(),
            token,
            (&families, None),
            &NativeRoutes::default(),
            None,
        )
        .await?;
        let lease = handle.current();
        assert_eq!(lease.is_some(), bound, "{route:?} {backend:?}");
        let requester = Requester {
            connection: Uuid::from_u128(1),
            caller: Uuid::nil(),
        };
        let attach = async |lease: &TerminalLease| {
            let terminal = Uuid::from_u128(3);
            lease
                .registry()
                .attach(terminal, requester, Viewer::Web, Backend::Native)
                .await
        };
        if let Some(lease) = &lease {
            attach(lease).await?;
        }
        services.stop(false, None).await?;
        assert!(handle.current().is_none(), "{route:?} {backend:?}");
        if let Some(lease) = lease {
            assert!(matches!(attach(&lease).await, Err(Error::AdmissionClosed)));
            assert!(
                lease.registry().close_admission().await.is_empty(),
                "the stop finalized the live attachment"
            );
        }
    }
    Ok(())
}

struct EmptyAuthority;
impl EpochAuthority for EmptyAuthority {
    fn bindings<'a>(
        &'a self,
        _: &'a str,
    ) -> Pin<
        Box<dyn Future<Output = std::result::Result<Vec<EpochBinding>, HostFailure>> + Send + 'a>,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// The host's executable under `home`. Its installed process-identity contract requires
/// basename gterm.
pub(crate) fn host_binary(home: &Path) -> Result<std::path::PathBuf> {
    let binary = home.join("gterm");
    gobby_test_support::signed_bash::link_signed_bash(&binary)?;
    Ok(binary)
}

/// A live host process under `home`, the pipe that keeps it alive, and the family that
/// drains it with `grace`. The caller holds the pipe, because `Child::wait` closes a
/// stdin it still owns, so the host ends only by a signal.
pub(crate) fn running_host(
    home: &Path,
    binary: &Path,
    grace: Duration,
) -> Result<(
    tokio::process::Child,
    tokio::process::ChildStdin,
    gobby_terminals::family::TerminalFamily,
)> {
    // A shell builtin blocks on the held stdin without spawning another process.
    let mut host = tokio::process::Command::new(binary)
        .args(["-c", "read -r line"])
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = host.stdin.take().context("host stdin")?;
    std::fs::write(
        home.join("gterm.pid"),
        host.id().context("host pid")?.to_string(),
    )?;
    let latch = RouteLatch::new(
        gobby_core::bootstrap::RouteBackend::Native,
        gobby_terminals::family::WsRoutes::Registered,
    )?;
    let family = gobby_terminals::family::TerminalFamily::new(
        &latch,
        HostOptions {
            socket_dir: home.to_owned(),
            shutdown_grace: grace,
            ..HostOptions::default()
        },
        Arc::new(EmptyAuthority),
    );
    Ok((host, stdin, family))
}

/// Recovers `inventory` as the current host's and then loses that host, through the settler
/// and the effects that the daemon itself uses.
pub(crate) async fn lose_terminal_host(
    pool: &Arc<gobby_core::postgres_pool::Pool>,
    machine: Uuid,
    fence: gobby_core::write_fence::WriteFence,
    sessions: gobby_sessions::mutate::StatusSink,
    inventory: &gobby_terminals::control::Inventory,
) -> Result<()> {
    let supervisor = Arc::new(gobby_terminals::host::HostSupervisor::new(
        HostOptions::default(),
        Arc::new(EmptyAuthority),
    ));
    let settler = gobby_terminals::settler::Settler::new(
        Arc::clone(pool),
        machine,
        fence,
        Duration::from_secs(150),
        host_owner::OwnerEffects::fixture(
            machine,
            Arc::clone(pool),
            supervisor,
            sessions,
            Arc::new(NoFrames),
        ),
    );
    let epochs = gobby_terminals::host::EpochSnapshot {
        machine_id: machine,
        current_epoch: Some(inventory.epoch.clone()),
        exited_epochs: std::collections::BTreeSet::new(),
    };
    settler.recover(&epochs, inventory, &[]).await?;
    settler.host_died().await
}

/// The settler of a daemon that launches on the native host itself, with the effects that the
/// daemon uses.
pub(crate) fn launching_settler(
    pool: &Arc<gobby_core::postgres_pool::Pool>,
    fence: gobby_core::write_fence::WriteFence,
    spawn_in_doubt: Duration,
    supervisor: Arc<gobby_terminals::host::HostSupervisor>,
    options: HostOptions,
    occupancy: Arc<gobby_agents::spawn_occupancy::SpawnOccupancy>,
    launching: gobby_terminals::local_spawn::Launching,
) -> Result<gobby_terminals::settler::Settler<impl gobby_terminals::settler::HostEffects>> {
    let machine = Uuid::parse_str(&options.machine_id)?;
    let effects = host_owner::OwnerEffects::fixture(
        machine,
        Arc::clone(pool),
        supervisor,
        Arc::new(|_| {}),
        Arc::new(NoFrames),
    )
    .with_launches(options, occupancy, launching);
    Ok(gobby_terminals::settler::Settler::new(
        Arc::clone(pool),
        machine,
        fence,
        spawn_in_doubt,
        effects,
    ))
}

/// Launches reach the native host only while its owner runs.
#[cfg(unix)]
#[tokio::test]
async fn the_owner_of_the_host_binds_selected_launches_until_it_stops() -> Result<()> {
    use crate::hub_launch::native::NativeLaunches;
    let mut extensions = gobby_core::family::Extensions::new();
    extensions.insert(NativeLaunches::default());
    let families = terminal_process_with(RouteBackend::Native, extensions)?;
    let launches = families
        .ctx
        .extension::<NativeLaunches>()
        .context("native launches are selected")?;
    assert!(launches.runtime().is_none(), "nothing owns the host yet");
    let pool = families
        .ctx
        .serve_pool()
        .context("the process has a serve pool")?;
    let options = HostOptions {
        machine_id: Uuid::from_u128(5).to_string(),
        ..HostOptions::default()
    };
    let supervisor = Arc::new(gobby_terminals::host::HostSupervisor::new(
        options.clone(),
        Arc::new(EmptyAuthority),
    ));
    let (_streams, received) = tokio::sync::mpsc::unbounded_channel();
    let fence = gobby_core::write_fence::WriteFence::new("fixture", 1);

    let owner = host_owner::HostOwner::start(
        &families.ctx,
        &pool,
        supervisor,
        &options,
        Some((fence, received)),
    )?;
    assert!(launches.runtime().is_some(), "the owner binds its spawner");

    drop(owner);
    assert!(
        launches.runtime().is_none(),
        "a stopped owner launches nothing"
    );
    Ok(())
}

/// Services that own only `terminals` and `retention`.
pub(crate) fn services(
    terminals: Option<gobby_terminals::family::TerminalFamily>,
    retention: Option<JoinHandle<()>>,
) -> ActiveServices {
    ActiveServices {
        retention_stop: watch::channel(false).0,
        retention,
        liveness: None,
        bm25_repair: None,
        config_publication: None,
        comms: None,
        terminals,
        #[cfg(unix)]
        composer: None,
        #[cfg(unix)]
        host_owner: None,
        terminal_ws: None,
        active_pool_binding: None,
        activated: Vec::new(),
    }
}

/// Runs the services' stop to T4's end and returns its result and how long it took; None
/// when it was still running 4 s past that end.
async fn stop_by_t4(services: ActiveServices, drain: bool) -> Option<(Result<()>, Duration)> {
    let start = Instant::now();
    let stop = services.stop(drain, Some(start + T4_SERVICES));
    let result = tokio::time::timeout(T4_SERVICES + Duration::from_secs(4), stop).await;
    result.ok().map(|result| (result, start.elapsed()))
}

/// How late past its allocation T4 may end on a loaded host.
const T4_TOLERANCE: Duration = Duration::from_millis(500);

pub(crate) fn assert_at_t4(took: Duration) {
    assert!(
        took >= T4_SERVICES && took <= T4_SERVICES + T4_TOLERANCE,
        "T4 ended at its allocation: took {took:?}"
    );
}

/// Ends the spawned task when the test does.
pub(crate) struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn hanging_retention() -> (JoinHandle<()>, AbortOnDrop) {
    let task = tokio::spawn(std::future::pending::<()>());
    let abort = AbortOnDrop(task.abort_handle());
    (task, abort)
}

#[tokio::test]
async fn slow_t4_ends_at_its_allocation() -> Result<()> {
    // A retention task that ignores its stop.
    let (task, abort) = hanging_retention();
    let (result, took) = stop_by_t4(services(None, Some(task)), false)
        .await
        .context("a hanging retention task held T4 past its allocation")?;
    result.context("a stop left its hanging retention task behind")?;
    assert_at_t4(took);
    // The stop does not join the task it aborts; the runtime ends it on its next pass.
    tokio::task::yield_now().await;
    assert!(
        abort.0.is_finished(),
        "the hanging retention task was aborted"
    );

    // A terminal drain whose host outlives its grace, with that retention task after it.
    let home = gobby_test_support::signed_bash::launch_dir()?;
    let binary = host_binary(home.path())?;
    let (mut host, _stdin, family) = running_host(home.path(), &binary, Duration::from_secs(30))?;
    let (task, _abort) = hanging_retention();
    let (result, took) = stop_by_t4(services(Some(family), Some(task)), true)
        .await
        .context("a hanging terminal drain held T4 past its allocation")?;
    let error = result.expect_err("an explicit drain that did not finish is an error");
    assert!(
        format!("{error:#}").contains("explicit terminal drain failed"),
        "{error:#}"
    );
    assert_at_t4(took);
    host.kill().await?;
    Ok(())
}

#[tokio::test]
async fn the_host_and_retention_run_until_the_sockets_have_ended() -> Result<()> {
    let home = gobby_test_support::signed_bash::launch_dir()?;
    let binary = host_binary(home.path())?;
    let (mut host, _stdin, family) =
        running_host(home.path(), &binary, Duration::from_millis(100))?;
    let (retention_stop, mut stopped) = watch::channel(false);
    let mut observed = stopped.clone();
    let retention = tokio::spawn(async move {
        let _ = stopped.wait_for(|stopped| *stopped).await;
    });
    let running = retention.abort_handle();
    let services = ActiveServices {
        retention_stop,
        ..services(Some(family), Some(retention))
    };
    let host_ref = &mut host;
    let sockets = async move {
        // Long enough for a host drain or a retention stop that did not wait to show.
        let early = tokio::time::timeout(Duration::from_millis(300), async {
            tokio::select! {
                _ = host_ref.wait() => "the terminal host",
                _ = observed.wait_for(|stopped| *stopped) => "retention",
            }
        })
        .await;
        assert!(early.is_err(), "{early:?} stopped before the sockets");
        assert!(!running.is_finished(), "retention ended before the sockets");
        None
    };
    services
        .stop_around(true, TeardownWait::fixed(None), async {
            TeardownWait::fixed(sockets.await)
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(2), host.wait()).await??;
    Ok(())
}

/// A marker binding whose write fails.
struct FailedPublish;

impl crate::lifecycle::backend::MarkerPublish for FailedPublish {
    fn publish(
        &self,
        _: &Path,
        _: &crate::lifecycle::shutdown_intent::MarkerSlot,
        _: u64,
        _: &str,
        _: crate::lifecycle::shutdown_intent::MarkerIntent,
        _: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> std::io::Result<crate::lifecycle::shutdown_intent::Published> {
        Err(std::io::Error::other("injected marker write failure"))
    }
}

#[tokio::test]
async fn failed_publication_stop_with_terminals_drains_native_host_at_t4() -> Result<()> {
    use crate::lifecycle::{
        backend::{BackendConfig, BackendStatus, BackendSupervisor},
        pid_file::{Role, claim_pid_file},
        shutdown_intent::MarkerIntent,
        stop::control::{MarkerSpec, StopIntent, StopRequest},
        worker_handshake::RunnerMode,
    };
    let home = gobby_test_support::signed_bash::launch_dir()?;
    let binary = host_binary(home.path())?;
    let (mut host, _stdin, family) =
        running_host(home.path(), &binary, Duration::from_millis(100))?;
    let services = services(Some(family), None);
    let claim =
        claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("test claim")?;
    let config = BackendConfig::from_command_json(home.path(), None)?;
    let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust)
        .without_child()
        .with_marker_publish(Arc::new(FailedPublish));
    let control = supervisor.stop_control();
    let mut status = supervisor.subscribe();
    let (_stop, shutdown) = watch::channel(false);
    let observed = async {
        status
            .wait_for(|status| matches!(status, BackendStatus::Stopped))
            .await
            .context("the childless lifetime began")?;
        let request = StopRequest {
            intent: StopIntent::Stop,
            drain_terminals: true,
            source: "http_shutdown",
            marker: Some(MarkerSpec {
                source: "http_shutdown",
                intent: MarkerIntent::Stop,
                details: serde_json::Map::new(),
            }),
        };
        let reservation = control.begin(Instant::now());
        anyhow::ensure!(
            reservation.is_ok_and(|reservation| reservation.hand_off(request).is_ok()),
            "the running supervisor receives the committed stop"
        );
        Ok(())
    };
    let lifetime = async {
        let exit = supervisor.run(shutdown).await?;
        let drains = exit.drains_terminals();
        // The stop's own T4 allocation, as the runtime owner passes it.
        let stopped = services
            .stop(drains, supervisor.teardown_end(T4_SERVICES))
            .await;
        anyhow::Ok((drains, stopped))
    };
    let (ended, observed) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(20), lifetime),
        observed
    );
    observed?;
    let (drains, stopped) = ended??;
    assert!(drains, "the request's drain survives a failed publication");
    stopped?;
    assert!(
        !home.path().join("shutdown_intent_active.json").exists(),
        "the failed publication left no marker to read"
    );
    tokio::time::timeout(Duration::from_secs(2), host.wait()).await??;
    Ok(())
}

#[tokio::test]
async fn explicit_drain_stops_host_default_stop_preserves_it() -> Result<()> {
    use crate::lifecycle::{
        backend::{BackendConfig, BackendSupervisor},
        pid_file::{Role, claim_pid_file},
        worker_handshake::RunnerMode,
    };
    // The marked worker uses the checkout's dependencies for its startup handshake.
    // Its shutdown-intent writer runs in the isolated, dependency-free uv environment.
    const MARKED_SHUTDOWN: &str = r#"
import asyncio
import os
import sys

import recovery_worker as worker

async def write_intent_then_exit(spawn):
    await worker._park("shutdown-worker-ready", f"recovery-exit-{spawn}")
    writer = await asyncio.create_subprocess_exec(
        "uv", "run", "--offline", "--no-sync", "python", "-c", sys.argv[1]
    )
    os._exit(await writer.wait())

worker._exit_on_spawn_marker = write_intent_then_exit
worker.main()
"#;
    let fixture_home = tempfile::tempdir()?;
    let runtime = fixture_home.path().join("uv-environment");
    let cache = fixture_home.path().join("uv-cache");
    let mut environment = std::collections::BTreeMap::from([
        (
            "UV_PROJECT_ENVIRONMENT".into(),
            runtime.clone().into_os_string(),
        ),
        ("UV_CACHE_DIR".into(), cache.clone().into_os_string()),
    ]);
    assert!(runtime.starts_with(fixture_home.path()));
    assert!(cache.starts_with(fixture_home.path()));
    assert!(
        !runtime.exists(),
        "fixture must start with a cold uv environment"
    );
    assert!(!cache.exists(), "fixture must start with a cold uv cache");
    // The shutdown helper uses only stdlib; prepare its interpreter without
    // installing the application's dependencies or downloading Python.
    let prewarm = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new("uv")
            .args(["venv", "--quiet", "--no-python-downloads"])
            .arg(&runtime)
            .envs(&environment)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("temporary uv fixture prewarm exceeded 30s")??;
    anyhow::ensure!(
        prewarm.status.success(),
        "temporary uv fixture prewarm failed: {}",
        String::from_utf8_lossy(&prewarm.stderr)
    );
    assert!(
        runtime.join("bin/python").is_file(),
        "cold uv startup must finish inside the temp home before the supervisor deadline"
    );
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = crate_dir.join("../..");
    let worker_python = root.join(".venv/bin/python");
    environment.insert(
        "PYTHONPATH".into(),
        std::env::join_paths([crate_dir.join("tests/fixtures"), root.join("src")])?,
    );
    environment.insert("GOBBY_TEST_PROTECT".into(), "1".into());
    for drain in [false, true] {
        let home = gobby_test_support::signed_bash::launch_dir()?;
        std::fs::write(
            home.path().join("fixture.json"),
            r#"{"exit_on_spawn_marker":true}"#,
        )?;
        let binary = host_binary(home.path())?;
        let (mut host, _stdin, family) =
            running_host(home.path(), &binary, Duration::from_millis(100))?;
        let services = services(Some(family), None);
        let script = format!(
            "import os,pathlib,json,time; p=pathlib.Path(os.environ['GOBBY_HOME']); (p/'shutdown_intent_active.json').write_text(json.dumps({{'intent':'stop','timestamp':time.time(),'details':{{'drain_terminals':{}}}}})); raise SystemExit(0)",
            if drain { "True" } else { "False" }
        );
        let config = BackendConfig {
            home: home.path().to_owned(),
            command: vec![
                worker_python.clone().into_os_string(),
                "-c".into(),
                MARKED_SHUTDOWN.into(),
                script.into(),
            ],
            environment: environment.clone(),
            front_door_secret: None,
            drain_timeout: Duration::from_secs(17),
            heartbeat_interval: Duration::from_secs(1),
            write_token: gobby_terminals::write_api::TokenSlot::default(),
            exit_grace: Duration::from_secs(60),
            report_interval: Duration::from_secs(60),
            lease_lock_limit: Duration::from_secs(120),
            reporter: Arc::new(|line: &str| crate::logging::raw_stderr(line)),
        };
        for key in ["UV_PROJECT_ENVIRONMENT", "UV_CACHE_DIR"] {
            let path = std::path::PathBuf::from(
                config
                    .environment
                    .get(std::ffi::OsStr::new(key))
                    .context(key)?,
            );
            assert!(
                path.starts_with(fixture_home.path()),
                "fixture {key} escaped temp home"
            );
        }
        let claim =
            claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("test claim")?;
        let mut supervisor = BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust);
        let worker = supervisor.worker_ops();
        let (_stop, shutdown) = watch::channel(false);
        let run = async {
            tokio::time::timeout(Duration::from_secs(65), supervisor.run(shutdown))
                .await
                .context("waiting for the marked worker to finish with its shutdown intent")?
        };
        let release = async {
            tokio::time::timeout(Duration::from_secs(60), worker.wait_for_attachment())
                .await
                .context("waiting for the marked shutdown worker to attach")??;
            std::fs::write(home.path().join("recovery-exit-1"), "")?;
            Ok(())
        };
        let (outcome, ()) = tokio::try_join!(run, release)?;
        assert_eq!(outcome.drains_terminals(), drain);
        services.stop(outcome.drains_terminals(), None).await?;
        if drain {
            tokio::time::timeout(Duration::from_secs(2), host.wait()).await??;
        } else {
            assert!(
                host.try_wait()?.is_none(),
                "default stop killed the detached host"
            );
            host.kill().await?;
        }
    }
    Ok(())
}

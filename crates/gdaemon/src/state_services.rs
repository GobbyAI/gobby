//! Terminal authority and retention exist only while the native runtime is active.

#[cfg(test)]
#[path = "../tests/fixtures/host_process.rs"]
mod host_process_fixture;

use crate::family_start::{FAMILY_STOP_BUDGET, ProcessFamilies};
use crate::front_door::FrontDoorState;
use crate::lifecycle::stop::budget::by_end;
use anyhow::{Context, Result};
use gobby_core::bootstrap::{HubDatabaseBootstrap, RouteBackend};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{
    ActivationEntry, StopMode, activate_families, deactivate_families,
};
use gobby_core::postgres_pool::Pool;
use gobby_terminals::control::Snapshot;
use gobby_terminals::family::{RouteLatch, SupervisorMode};
use gobby_terminals::frames::RenderEncoding;
use gobby_terminals::repository::{self, Terminal};
use gobby_terminals::write::BoxFuture;
use gobby_terminals::write_api::{Route, TokenSlot};
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream, Locator,
    TerminalEffects, TerminalHandle, TerminalLease,
};
use std::{path::Path, sync::Arc};
use tokio::{sync::watch, task::JoinHandle, time::Instant};
use uuid::Uuid;

pub(crate) struct ActiveServices {
    retention_stop: watch::Sender<bool>,
    retention: Option<JoinHandle<()>>,
    terminals: Option<gobby_terminals::family::TerminalFamily>,
    terminal_ws: Option<Arc<TerminalHandle>>,
    /// The families this lease activated, deactivated at stop.
    activated: Vec<ActivationEntry<FrontDoorState>>,
}

impl ActiveServices {
    /// The write route, present while these services own the terminals.
    pub(crate) fn route(&self) -> Option<Arc<Route>> {
        self.terminals
            .as_ref()
            .and_then(gobby_terminals::family::TerminalFamily::route)
    }

    /// Starts the lease's services: the native pools at their share, the terminal host when
    /// this daemon owns the terminals, retention, and then the families' activation.
    pub(crate) async fn start(
        bootstrap: &HubDatabaseBootstrap,
        terminals: &RouteLatch,
        home: &Path,
        token: TokenSlot,
        families: &ProcessFamilies,
    ) -> Result<Self> {
        let mode = terminals.select(crate::front_door::routes::terminal_route(
            &bootstrap.front_door.routes,
        ))?;
        let (retention_stop, retention_shutdown) = watch::channel(false);
        let mut services = Self {
            retention_stop,
            retention: None,
            terminals: None,
            terminal_ws: None,
            activated: Vec::new(),
        };
        if let Some(url) = &bootstrap.database_url {
            let machine = gobby_core::machine::read_machine_id_from_home(home)?;
            let pools = crate::native_pools::build_set(url, mode == SupervisorMode::Owner)?;
            if let (Some(writes), Some(authority)) =
                (pools.terminal_writes, pools.terminal_authority)
            {
                services.terminals = start_terminal_host(
                    terminals,
                    &pools.active,
                    home,
                    &machine,
                    (writes, authority),
                    token,
                    &families.ctx,
                )
                .await?;
            }
            services.retention = Some(tokio::spawn(crate::retention::run(
                pools.active,
                uuid::Uuid::parse_str(&machine)?,
                retention_shutdown,
            )));
        }
        match activate_families(&families.activation, &families.ctx, FAMILY_STOP_BUDGET).await {
            Ok(report) => {
                for failure in report.ordinary {
                    tracing::warn!(
                        target: "gobby.daemon",
                        "family {} activated degraded: {}",
                        failure.family,
                        failure.message
                    );
                }
            }
            Err(failure) => {
                // The runner already unwound the families of this pass.
                services.stop(false, None).await?;
                anyhow::bail!(
                    "family {} failed to activate: {}",
                    failure.family,
                    failure.message
                );
            }
        }
        services.activated = families.activation.clone();
        services.terminal_ws = bind_terminal_ws(families, mode);
        Ok(services)
    }

    /// Stops the lease's services in order: the families, sharing one stop deadline; the
    /// terminal host, drained or left running; then retention. A drain fails on the first
    /// family that could not deactivate. `end`, a committed stop's T4, cuts each step still
    /// running: a cut drain is an error, and any other cut step is logged and aborted.
    pub(crate) async fn stop(self, drain: bool, end: Option<Instant>) -> Result<()> {
        let deadline = Instant::now() + FAMILY_STOP_BUDGET;
        let deadline = end.map_or(deadline, |end| deadline.min(end));
        if let Some(lease) = self.terminal_ws.as_ref().and_then(|handle| handle.retire())
            && by_end(Some(deadline), lease.registry().close_admission())
                .await
                .is_none()
        {
            left("the terminal WebSocket registry")?;
        }
        let mode = if drain {
            StopMode::Drain
        } else {
            StopMode::Stop
        };
        let failures = deactivate_families(&self.activated, mode, deadline).await;
        for failure in &failures {
            tracing::warn!(
                target: "gobby.daemon",
                "family {} deactivate: {}",
                failure.family,
                failure.message
            );
        }
        let terminals = match self.terminals {
            Some(family) if drain => by_end(end, family.drain())
                .await
                .context("the drain exceeded its teardown allocation")
                .and_then(|drained| Ok(drained?))
                .context("explicit terminal drain failed"),
            Some(family) => by_end(end, family.stop())
                .await
                .map_or_else(|| left("the terminal host"), Ok),
            None => Ok(()),
        };
        // A failed drain still stops and joins retention before it is reported.
        self.retention_stop.send_replace(true);
        let retention = match self.retention {
            Some(mut task) => match by_end(end, &mut task).await {
                Some(joined) => joined.context("token-event retention task failed"),
                None => {
                    task.abort();
                    left("the token-event retention task")
                }
            },
            None => Ok(()),
        };
        terminals?;
        retention?;
        if drain && let Some(failure) = failures.into_iter().next() {
            anyhow::bail!(
                "family {} did not drain: {}",
                failure.family,
                failure.message
            );
        }
        Ok(())
    }
}

fn bind_terminal_ws(
    families: &ProcessFamilies,
    mode: SupervisorMode,
) -> Option<Arc<TerminalHandle>> {
    if mode == SupervisorMode::Owner
        || !families.activation.iter().any(|entry| {
            entry.backend == RouteBackend::Native
                && entry.family.name() == gobby_terminals::FAMILY_NAME
        })
    {
        return None;
    }
    let handle = families.ctx.extension::<TerminalHandle>()?;
    let pool = families.ctx.serve_pool()?;
    handle.bind(TerminalLease::new(Arc::new(TerminalWsEffects { pool })));
    Some(handle)
}

struct TerminalWsEffects {
    pool: Arc<Pool>,
}

impl TerminalEffects for TerminalWsEffects {
    fn terminal(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| repository::get(tx, id).await)
                .await
                .map_err(|_| EffectUnavailable)
        })
    }

    fn machine_owner(
        &self,
        machine: Uuid,
    ) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| {
                    let row = tx
                        .query_opt(
                            "SELECT owner_user_id FROM machines WHERE id = $1",
                            &[&machine],
                        )
                        .await?;
                    anyhow::Ok(row.map(|owner| owner.try_get(0)).transpose()?)
                })
                .await
                .map_err(|_| EffectUnavailable)
        })
    }

    // Claims and the host and worker adapters land together after the effect tests.
    fn locate<'a>(
        &'a self,
        _terminal: &'a Terminal,
    ) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        Box::pin(async { Err(AttachFailure::RuntimeUnavailable) })
    }

    fn open<'a>(
        &'a self,
        _locator: &'a Locator,
        _encoding: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        Box::pin(async { Err(AttachFailure::ProxyUnavailable) })
    }

    fn history<'a>(
        &'a self,
        _terminal: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        Box::pin(async { Err(EffectUnavailable) })
    }

    fn create(&self, _request: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        Box::pin(async {
            CreateOutcome {
                terminal_id: None,
                success: false,
                error: Some("terminal_manager_unavailable".to_owned()),
                error_detail: Some("terminal manager unavailable".to_owned()),
            }
        })
    }

    fn kill<'a>(&'a self, _terminal: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async { Err("terminal manager unavailable".to_owned()) })
    }
}

/// Logs a step that T4's end cut; the stop goes on without it.
fn left(step: &str) -> Result<()> {
    tracing::warn!(target: "gobby.daemon", "{step} exceeded the teardown allocation");
    Ok(())
}

/// Starts the terminal host this daemon owns, on its write and authority pools. A host
/// whose start fails is kept (its supervisor retries) and marks the context degraded.
async fn start_terminal_host(
    terminals: &RouteLatch,
    active: &Pool,
    home: &Path,
    machine: &str,
    (writes, authority): (Pool, Pool),
    token: TokenSlot,
    ctx: &FamilyContext,
) -> Result<Option<gobby_terminals::family::TerminalFamily>> {
    let Some(options) =
        gobby_terminals::host::HostOptions::from_pool(active, home, machine.to_owned()).await?
    else {
        return Ok(None);
    };
    let family = gobby_terminals::family::TerminalFamily::new(
        terminals,
        options.clone(),
        Arc::new(gobby_terminals::host::PostgresEpochAuthority::new(
            authority,
        )),
    )
    .with_write_route(&options, Arc::new(writes), token);
    if let Err(error) = family.start().await {
        let line = report_terminal_host_failure(ctx, &error.to_string());
        tracing::warn!(target: "gobby.daemon", "{line}");
    }
    Ok(Some(family))
}

/// Marks the terminal host degraded after its start failed and returns the line that
/// reports the failure.
pub(crate) fn report_terminal_host_failure(ctx: &FamilyContext, error: &str) -> String {
    ctx.degraded().mark("gterm_host");
    format!("gdaemon terminal host: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::stop::budget::T4_SERVICES;
    use gobby_terminals::host::{EpochAuthority, EpochBinding, HostFailure, HostOptions};
    use std::{future::Future, pin::Pin, time::Duration};

    #[test]
    fn report_terminal_host_failure_marks_and_returns_line() {
        let ctx = FamilyContext::unconfigured();

        let line = report_terminal_host_failure(&ctx, "boom");

        assert_eq!(line, "gdaemon terminal host: boom");
        assert!(ctx.degraded().contains("gterm_host"));
    }

    struct EmptyAuthority;
    impl EpochAuthority for EmptyAuthority {
        fn bindings<'a>(
            &'a self,
            _: &'a str,
        ) -> Pin<
            Box<
                dyn Future<Output = std::result::Result<Vec<EpochBinding>, HostFailure>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    /// The host's executable under `home`. Its installed process-identity contract requires
    /// basename gterm.
    fn host_binary(home: &Path) -> Result<std::path::PathBuf> {
        let binary = home.join("gterm");
        super::host_process_fixture::install(&binary)?;
        #[cfg(target_os = "macos")]
        anyhow::ensure!(
            std::process::Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(&binary)
                .output()?
                .status
                .success(),
            "identity fixture executable must be signed before launch"
        );
        Ok(binary)
    }

    /// A live host process under `home`, and the family that drains it with `grace`.
    fn running_host(
        home: &Path,
        binary: &Path,
        grace: Duration,
    ) -> Result<(
        tokio::process::Child,
        gobby_terminals::family::TerminalFamily,
    )> {
        let host = tokio::process::Command::new(binary)
            .arg("600")
            .kill_on_drop(true)
            .spawn()?;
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
        Ok((host, family))
    }

    /// Services that own only `terminals` and `retention`.
    fn services(
        terminals: Option<gobby_terminals::family::TerminalFamily>,
        retention: Option<JoinHandle<()>>,
    ) -> ActiveServices {
        ActiveServices {
            retention_stop: watch::channel(false).0,
            retention,
            terminals,
            terminal_ws: None,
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

    fn assert_at_t4(took: Duration) {
        assert!(
            took >= T4_SERVICES && took <= T4_SERVICES + T4_TOLERANCE,
            "T4 ended at its allocation: took {took:?}"
        );
    }

    /// Ends the spawned task when the test does.
    struct AbortOnDrop(tokio::task::AbortHandle);

    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    fn hanging_retention() -> (JoinHandle<()>, AbortOnDrop) {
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
        let home = tempfile::tempdir()?;
        let binary = host_binary(home.path())?;
        let (mut host, family) = running_host(home.path(), &binary, Duration::from_secs(30))?;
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
        let home = tempfile::tempdir()?;
        let binary = host_binary(home.path())?;
        let (mut host, family) = running_host(home.path(), &binary, Duration::from_millis(100))?;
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
        };
        let fixture_home = tempfile::tempdir()?;
        let runtime = fixture_home.path().join("uv-environment");
        let cache = fixture_home.path().join("uv-cache");
        let environment = std::collections::BTreeMap::from([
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
        for drain in [false, true] {
            let home = tempfile::tempdir_in(fixture_home.path())?;
            let binary = host_binary(home.path())?;
            let (mut host, family) =
                running_host(home.path(), &binary, Duration::from_millis(100))?;
            let services = services(Some(family), None);
            let script = format!(
                "import os,pathlib,json,time; p=pathlib.Path(os.environ['GOBBY_HOME']); (p/'shutdown_intent_active.json').write_text(json.dumps({{'intent':'stop','timestamp':time.time(),'details':{{'drain_terminals':{}}}}})); raise SystemExit(0)",
                if drain { "True" } else { "False" }
            );
            let config = BackendConfig {
                home: home.path().to_owned(),
                command: ["uv", "run", "--no-sync", "python", "-c", &script]
                    .into_iter()
                    .map(std::ffi::OsString::from)
                    .collect(),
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
            let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
                .context("test claim")?;
            let mut supervisor = BackendSupervisor::with_lease(None, claim, config);
            let (_stop, shutdown) = watch::channel(false);
            let outcome =
                tokio::time::timeout(Duration::from_secs(5), supervisor.run(shutdown)).await??;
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
}

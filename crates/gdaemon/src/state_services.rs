//! Terminal authority and retention exist only while the native runtime is active.

#[cfg(all(test, unix))]
mod after_admission_tests;
mod teardown;
pub(crate) mod terminal_effects;
mod terminal_ws;

use crate::family_start::{FAMILY_STOP_BUDGET, ProcessFamilies};
use crate::front_door::FrontDoorState;
use crate::hook_inbox_drain::{HookRecoveryPool, HookRecoveryPoolBinding};
use crate::lifecycle::backend::BackendSupervisor;
use crate::lifecycle::ownership::OwnerSnapshot;
use crate::lifecycle::stop::budget::T4_SERVICES;
use crate::nodes::NativeRoutes;
use crate::startup::StartForm;
use crate::startup::sequence::AfterAdmissionStep;
use crate::websocket::transport::NativeWs;
use anyhow::{Context, Result};
use gobby_core::bootstrap::HubDatabaseBootstrap;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{
    ActivationEntry, StopMode, activate_families, deactivate_families_with,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_terminals::family::{RouteLatch, SupervisorMode};
use gobby_terminals::host::HostOptions;
use gobby_terminals::write_api::{Route, TokenSlot};
use gobby_terminals::ws::{HostAttach, TerminalHandle};
use std::{future::Future, path::Path, sync::Arc, time::Duration};
use teardown::TeardownWait;
use terminal_ws::{bind_terminal_ws, serves_terminal_ws};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

#[cfg(unix)]
mod composer;
#[cfg_attr(not(test), expect(dead_code, reason = "tests first"))]
mod host_health;

pub(crate) struct ActiveServices {
    retention_stop: watch::Sender<bool>,
    retention: Option<JoinHandle<()>>,
    liveness: Option<crate::session_liveness::Lease>,
    bm25_repair: Option<JoinHandle<()>>,
    terminals: Option<gobby_terminals::family::TerminalFamily>,
    #[cfg(unix)]
    composer: Option<composer::ComposerOwner>,
    terminal_ws: Option<Arc<TerminalHandle>>,
    recovery_pool: Option<HookRecoveryPoolBinding>,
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
        (families, owners): (&ProcessFamilies, Option<&OwnerSnapshot>),
        native_routes: &NativeRoutes,
        fence: Option<WriteFence>,
    ) -> Result<Self> {
        let mode = terminals.select(crate::front_door::routes::terminal_host_route(
            &bootstrap.front_door.routes,
        ))?;
        let (retention_stop, retention_shutdown) = watch::channel(false);
        let mut services = Self {
            retention_stop,
            retention: None,
            liveness: None,
            bm25_repair: None,
            terminals: None,
            #[cfg(unix)]
            composer: None,
            terminal_ws: None,
            recovery_pool: None,
            activated: Vec::new(),
        };
        let terminal_ws = serves_terminal_ws(families, mode);
        let mut host = None;
        let mut recovery_pool = None;
        let mut terminal_turn_authority = None;
        if let Some(url) = &bootstrap.database_url {
            let machine = gobby_core::machine::read_machine_id_from_home(home)?;
            let share = crate::native_pools::lease_pool_share(families.ctx.budget());
            let pools = crate::native_pools::build_set(
                url,
                mode == SupervisorMode::Owner,
                fence.as_ref(),
                share,
            )?;
            if let (Some(writes), Some(authority)) =
                (pools.terminal_writes, pools.terminal_authority)
                && let Some(started) = start_terminal_host(
                    terminals,
                    &pools.active,
                    home,
                    (&machine, native_routes),
                    (writes, authority),
                    token,
                    &families.ctx,
                )
                .await?
            {
                services.terminals = Some(started.family);
                #[cfg(unix)]
                {
                    services.composer = Some(started.composer);
                }
            }
            if terminal_ws {
                host = HostOptions::from_pool(&pools.active, home, machine.clone())
                    .await?
                    .map(HostAttach::new);
            }
            let active = Arc::new(pools.active);
            let machine_id = uuid::Uuid::parse_str(&machine)?;
            if terminal_ws && fence.is_some() {
                terminal_turn_authority = Some((Arc::clone(&active), machine_id));
            }
            recovery_pool = Some(Arc::clone(&active));
            let machine_id = uuid::Uuid::parse_str(&machine)?;
            if owners.is_some_and(|owners| owners.native_owns(crate::session_liveness::OWNER)) {
                services.liveness = Some(crate::session_liveness::start(
                    Arc::clone(&active),
                    machine_id,
                    &families.ctx,
                    services
                        .terminals
                        .as_ref()
                        .and_then(|family| family.host_status()),
                ));
            }
            services.retention = Some(tokio::spawn(crate::retention::run(
                active,
                machine_id,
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
        if terminal_ws {
            services.terminal_ws = bind_terminal_ws(families, host, terminal_turn_authority);
        }
        services.bm25_repair = crate::serve::bm25_startup::start(
            &families.ctx,
            bootstrap.database_url.as_deref(),
            fence.as_ref(),
        );
        run_after_admission(&families.ctx, fence).await;
        if let (Some(slot), Some(pool)) =
            (families.ctx.extension::<HookRecoveryPool>(), recovery_pool)
        {
            services.recovery_pool = Some(slot.bind(pool));
        }
        Ok(services)
    }

    /// Stops the lease's services in order: the families, sharing one stop deadline; the
    /// terminal host, drained or left running; then retention. A drain fails on the first
    /// family that could not deactivate. `end`, a committed stop's T4, cuts each step still
    /// running: a cut drain is an error, and any other cut step is logged and aborted.
    pub(crate) async fn stop(self, drain: bool, end: Option<Instant>) -> Result<()> {
        let wait = TeardownWait::fixed(end);
        self.stop_around(drain, wait.clone(), std::future::ready(wait))
            .await
    }

    /// [`Self::stop`] with `sockets` run once the families have deactivated and before the
    /// terminal host stops. It resolves to the end that cuts the steps after it.
    async fn stop_around(
        mut self,
        drain: bool,
        wait: TeardownWait,
        sockets: impl Future<Output = TeardownWait>,
    ) -> Result<()> {
        drop(self.recovery_pool.take());
        let mode = if drain {
            StopMode::Drain
        } else {
            StopMode::Stop
        };
        let family_wait = wait.capped(Instant::now() + FAMILY_STOP_BUDGET);
        let liveness = match self.liveness.take() {
            Some(mut lease) => match family_wait.run(lease.stop()).await {
                Some(joined) => joined.context("session liveness monitor failed"),
                None => left("the session liveness monitor"),
            },
            None => Ok(()),
        };
        if let Some(mut task) = self.bm25_repair {
            task.abort();
            if family_wait.run(&mut task).await.is_none() {
                left("the code-index BM25 repair")?;
            }
        }
        if let Some(lease) = self.terminal_ws.as_ref().and_then(|handle| handle.retire())
            && family_wait.run(lease.settle()).await.is_none()
        {
            left("the terminal WebSocket lease")?;
        }
        let failures =
            deactivate_families_with(&self.activated, mode, |work| family_wait.run(work)).await;
        for failure in &failures {
            tracing::warn!(
                target: "gobby.daemon",
                "family {} deactivate: {}",
                failure.family,
                failure.message
            );
        }
        let wait = sockets.await;
        #[cfg(unix)]
        if let Some(composer) = self.composer.take()
            && wait.run(composer.stop()).await.is_none()
        {
            left("the terminal composer save lane")?;
        }
        let terminals = match self.terminals {
            Some(family) if drain => wait
                .run(family.drain())
                .await
                .context("the drain exceeded its teardown allocation")
                .and_then(|drained| Ok(drained?))
                .context("explicit terminal drain failed"),
            Some(family) => wait
                .run(family.stop())
                .await
                .map_or_else(|| left("the terminal host"), Ok),
            None => Ok(()),
        };
        // A failed drain still stops and joins retention before it is reported.
        self.retention_stop.send_replace(true);
        let retention = match self.retention {
            Some(mut task) => match wait.run(&mut task).await {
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
        liveness?;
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

/// Ends a lifetime's services, None when it started none. `native_ws` is given when the process
/// ends with the lifetime: its sockets shut down once the families have deactivated. Under a
/// committed stop that step is cut [`T4_SERVICES`] before the stop's end, so the terminal host
/// and retention keep their whole allocation after it.
/// For an uncommitted exit, all stages share the deadline set when the process began ending.
/// A later commit can shorten the relevant deadline during any wait.
pub(crate) async fn end_services(
    services: Option<ActiveServices>,
    supervisor: &BackendSupervisor,
    drain: bool,
    native_ws: Option<&NativeWs>,
    uncommitted_end: Option<Instant>,
) -> Result<()> {
    if let Some(native_ws) = native_ws {
        native_ws.begin_shutdown();
    }
    let stop = supervisor.stop_control();
    let services_wait = || {
        TeardownWait::ending(
            &stop,
            supervisor.teardown_end(T4_SERVICES),
            uncommitted_end,
            Duration::ZERO,
        )
    };
    let wait = services_wait();
    let sockets = async {
        let Some(native_ws) = native_ws else {
            return wait.clone();
        };
        let socket_wait =
            TeardownWait::ending(&stop, stop.socket_cut(), uncommitted_end, T4_SERVICES);
        if socket_wait.run(native_ws.shutdown()).await.is_none() {
            tracing::warn!(
                target: "gobby.daemon",
                "the WebSocket shutdown exceeded its teardown allocation"
            );
        }
        services_wait()
    };
    match services {
        Some(services) => services.stop_around(drain, wait.clone(), sockets).await,
        None => {
            sockets.await;
            Ok(())
        }
    }
}

/// Logs a step that T4's end cut; the stop goes on without it.
fn left(step: &str) -> Result<()> {
    tracing::warn!(target: "gobby.daemon", "{step} exceeded the teardown allocation");
    Ok(())
}

/// Starts the terminal host this daemon owns, on its write and authority pools. A host
/// whose start fails is kept (its supervisor retries) and marks the context degraded.
struct StartedTerminalHost {
    family: gobby_terminals::family::TerminalFamily,
    #[cfg(unix)]
    composer: composer::ComposerOwner,
}

async fn start_terminal_host(
    terminals: &RouteLatch,
    active: &Pool,
    home: &Path,
    (machine, native_routes): (&str, &NativeRoutes),
    (writes, authority): (Pool, Pool),
    token: TokenSlot,
    ctx: &FamilyContext,
) -> Result<Option<StartedTerminalHost>> {
    let Some(options) =
        gobby_terminals::host::HostOptions::from_pool(active, home, machine.to_owned()).await?
    else {
        return Ok(None);
    };
    let nodes = match native_routes {
        NativeRoutes::Hub(nodes) => Some(Arc::clone(nodes)),
        NativeRoutes::Standalone(_) => None,
    };
    let family = gobby_terminals::family::TerminalFamily::new(
        terminals,
        options.clone(),
        Arc::new(gobby_terminals::host::PostgresEpochAuthority::new(
            authority,
        )),
    );
    #[cfg(unix)]
    let composer = composer::ComposerOwner::start(ctx, home, &options).await?;
    #[cfg(unix)]
    let family = family.with_composer_saver(Arc::clone(&composer.saver));
    let family = family.with_write_route(
        &options,
        Arc::new(writes),
        token,
        machine.parse()?,
        Arc::new(terminal_effects::NodeRuntime(nodes)),
    );
    if let Err(error) = family.start().await {
        let line = report_terminal_host_failure(ctx, &error.to_string());
        tracing::warn!(target: "gobby.daemon", "{line}");
    }
    Ok(Some(StartedTerminalHost {
        family,
        #[cfg(unix)]
        composer,
    }))
}

/// Runs the no-worker form's [`AfterAdmissionStep`] under the lifetime's admitted fence. A
/// worker-form start, a context with no form or step, and a lifetime with no fence run nothing.
/// The step's error is logged and never ends the lifetime.
async fn run_after_admission(ctx: &FamilyContext, fence: Option<WriteFence>) {
    if ctx.extension::<StartForm>().as_deref() != Some(&StartForm::NoWorker) {
        return;
    }
    let (Some(step), Some(fence)) = (ctx.extension::<AfterAdmissionStep>(), fence) else {
        return;
    };
    if let Err(error) = (step.0)(fence).await {
        tracing::warn!(target: "gobby.daemon", "after-admission step failed: {error:#}");
    }
}

/// Marks the terminal host degraded after its start failed and returns the line that
/// reports the failure.
pub(crate) fn report_terminal_host_failure(ctx: &FamilyContext, error: &str) -> String {
    ctx.degraded().mark("gterm_host");
    format!("gdaemon terminal host: {error}")
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    mod exit_budget;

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
            // Python no longer owns the host, so the write route owns its registry.
            (RouteBackend::Native, RouteBackend::Native, false),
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
            terminals,
            #[cfg(unix)]
            composer: None,
            terminal_ws: None,
            recovery_pool: None,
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
        let (mut host, _stdin, family) =
            running_host(home.path(), &binary, Duration::from_secs(30))?;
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
            let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?
                .context("test claim")?;
            let mut supervisor =
                BackendSupervisor::with_runner(None, claim, config, RunnerMode::Rust);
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
}

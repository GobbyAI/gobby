//! `gdaemon serve`: bind the public HTTP and WS ports and run the front door.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
#[cfg(unix)]
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
#[cfg(unix)]
use futures_util::FutureExt as _;
use gobby_core::bootstrap::{
    DEFAULT_BIND_HOST, DEFAULT_DAEMON_PORT, DEFAULT_WEBSOCKET_PORT, FrontDoorBootstrap,
    HubDatabaseBootstrap, RouteBackend, read_hub_database_bootstrap_file,
};
#[cfg(unix)]
use gobby_core::bootstrap::{RunMode, backend_ports, bootstrap_path};
use gobby_core::family::FamilyContext;
#[cfg(unix)]
use gobby_core::recovery_step::{RecoveryProgress, RecoveryRegistry};
use gobby_core::route_family::RouteFamily;
use tokio::net::TcpListener;
use tokio_rustls::rustls::ServerConfig;

#[cfg(unix)]
use crate::family_start::ActiveConfigSource;
use crate::front_door::admission::agent::{AgentAuthority, HubAgentAuthority};
use crate::front_door::admission::cookie::SessionCookieVerifier;
use crate::front_door::auth::AuthState;
#[cfg(unix)]
use crate::front_door::auth::{KeyResolver, PostgresKeyResolver};
use crate::front_door::compare::CompareLog;
use crate::front_door::health::BackendState;
#[cfg(unix)]
use crate::front_door::internal_call::InternalCaller;
#[cfg(unix)]
use crate::front_door::registry::selectable;
use crate::front_door::routes::{FAMILIES, RouteTable};
#[cfg(unix)]
use crate::front_door::routes::{terminal_route_latch, unimplemented_families};
#[cfg(unix)]
use crate::front_door::tls;
use crate::front_door::{FrontDoor, FrontDoorState};
#[cfg(unix)]
use crate::lifecycle::backend::BackendConfig;
#[cfg(unix)]
use crate::lifecycle::recovery::{RECOVERY_ORDER, driver::RecoveryDriver};
use crate::lifecycle::stop::control::StopControl;
#[cfg(unix)]
use crate::lifecycle::worker_handshake::{RUNNER_DEFAULT, RunnerMode};
#[cfg(unix)]
use crate::mcp::{
    self, caller_sessions::HubCallerSessions, intercept::NativeTools, preflight::WorkerHandle,
    routing::BackendTable, surface::GatewayMount,
};
use crate::nodes::NativeRoutes;
use crate::startup::StartForm;
#[cfg(unix)]
use crate::startup::hub::PgHubConnector;
#[cfg(unix)]
use crate::startup::readiness::{ReadinessProbes, StoredConfigReader};
#[cfg(unix)]
use crate::startup::sequence::{BeforeBind, NativeContentSteps, PgHubStep, StartOutcome};
#[cfg(unix)]
use crate::websocket::broker::BroadcastBrokerPublisher;
use crate::websocket::transport::NativeWs;
#[cfg(unix)]
use gobby_runtime::secrets::SecretStore;

pub use doors::serve_doors;
#[cfg(unix)]
use doors::{shutdown_signal, signal_stop};

/// The routed target of the serve path's records.
const TARGET: &str = "gobby.daemon";

/// How often the configuration poller reads the active configuration.
#[cfg(unix)]
const CONFIG_POLL: Duration = Duration::from_secs(5);

/// Soft `RLIMIT_NOFILE` target, matching the Python runner's `_raise_fd_limit`.
#[cfg(unix)]
const NOFILE_TARGET: libc::rlim_t = 10240;

/// Raise the soft `RLIMIT_NOFILE` toward `target`, capped by the hard limit.
/// launchd starts the front door at 256 and every proxied connection holds two
/// descriptors. Returns the soft limit before and after.
#[cfg(unix)]
fn raise_nofile_limit(target: libc::rlim_t) -> std::io::Result<(libc::rlim_t, libc::rlim_t)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit for getrlimit to fill.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let before = limit.rlim_cur;
    // RLIM_INFINITY is the largest rlim_t, so `min` also covers an unlimited hard limit.
    let raised = target.min(limit.rlim_max);
    if before >= raised {
        return Ok((before, before));
    }
    limit.rlim_cur = raised;
    // SAFETY: `limit` is an initialized rlimit whose soft value does not exceed its hard value.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((before, raised))
}

/// A bound public listener, the loopback backend it proxies to, and whether it
/// is the WebSocket port, whose upgrades are the direct entry.
pub struct PublicListener {
    pub listener: TcpListener,
    pub backend: SocketAddr,
    pub ws_listener: bool,
}

/// What the process does once serve has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServeExit {
    Exit,
    ReExec,
}

impl ServeExit {
    /// The end `stop` asked for. A signal before the end, `signalled`, ends the process.
    pub fn of(stop: Option<&StopControl>, signalled: bool) -> Self {
        match stop {
            Some(stop) if stop.reexec_requested() && !signalled => Self::ReExec,
            _ => Self::Exit,
        }
    }
}

/// Entry point for `gdaemon serve`. Builds a tokio runtime for this subcommand only.
#[cfg(unix)]
pub fn run() -> Result<ServeExit> {
    run_form(
        crate::startup::START_FORM,
        crate::startup::readiness::ProductionProbes::new,
    )
}

/// `gdaemon serve` in `form`, with readiness probes that `probes` builds over the serve pool.
#[cfg(unix)]
pub fn run_form<P, F>(form: StartForm, probes: F) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    run_form_with_runner(form, RUNNER_DEFAULT, probes)
}

/// `gdaemon serve` in `form` with a backend supervisor that serves `runner`.
#[cfg(unix)]
pub fn run_form_with_runner<P, F>(
    form: StartForm,
    runner: RunnerMode,
    probes: F,
) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    run_form_with_runner_and_mount(form, runner, GatewayMount::default(), probes)
}

/// `gdaemon serve` as [`run_form_with_runner`], with the `/mcp` gateway under `mount`.
/// Production passes the compiled default; isolated harnesses select the native mount.
#[cfg(unix)]
pub fn run_form_with_runner_and_mount<P, F>(
    form: StartForm,
    runner: RunnerMode,
    mount: GatewayMount,
    probes: F,
) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use rand::RngCore;
    crate::startup::progress::shared();
    let path = bootstrap_path().context("cannot resolve the Gobby home directory")?;
    // A relative home becomes absolute once, here, so the signing key, admission and the sandbox
    // policy name one directory. Symlinks and `..` stay: the key's creator refuses a `..`.
    let path = std::path::absolute(path).context("cannot make the Gobby home absolute")?;
    let bootstrap = load_enabled_bootstrap(&path)?;
    match raise_nofile_limit(NOFILE_TARGET) {
        Ok((before, after)) => {
            tracing::warn!(target: TARGET, "gdaemon serve: fd soft limit {before} -> {after}");
        }
        Err(error) => tracing::warn!(
            target: TARGET,
            "gdaemon serve: warning: could not raise the fd soft limit: {error}"
        ),
    }
    let native = if bootstrap.mode == RunMode::Node {
        None
    } else {
        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let secret = URL_SAFE_NO_PAD.encode(secret);
        // One pool serves key resolution, the lease, the hub node routes and the families.
        let pool = bootstrap
            .database_url
            .as_deref()
            .map(|url| crate::native_pools::build_serve(url).map(Arc::new))
            .transpose()?;
        let resolver = pool
            .clone()
            .map(|pool| Arc::new(PostgresKeyResolver::new(pool)) as Arc<dyn KeyResolver>);
        let auth = Arc::new(AuthState::new(secret.clone(), resolver, path.clone())?);
        let ports = backend_ports(bootstrap.daemon_port, bootstrap.websocket_port)?;
        let home = path.parent().context("bootstrap has no parent directory")?;
        // The one family list of the process: routes, activation and start all read it.
        let families: &'static [&'static dyn RouteFamily<FrontDoorState>] = Box::leak(
            mount
                .families(&selectable(pool.as_ref(), home))
                .into_boxed_slice(),
        );
        for name in unimplemented_families(families, &bootstrap.front_door.routes) {
            tracing::warn!(
                target: TARGET,
                "gdaemon serve: front_door.routes.{name} requests a native backend gdaemon does not implement; proxying"
            );
        }
        let terminals = terminal_route_latch(&bootstrap.front_door.routes)?;
        Some((secret, auth, ports, pool, terminals, families))
    };
    let tls = tls::load(&bootstrap.front_door.tls, &bootstrap.bind_host)?;
    if let Some(loaded) = &tls {
        for name in &loaded.missing_sans {
            tracing::warn!(
                target: TARGET,
                "gdaemon serve: front_door.tls.sans entry {name} is missing from the existing certificate; \
                 remove both certificate files and restart to regenerate (nodes must log in again)"
            );
        }
        crate::logging::raw_stderr(&format!("front door certificate {}", loaded.fingerprint));
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start the tokio runtime")?;
    let mut stop_control = None;
    let result = runtime.block_on(async {
        let home = path.parent().context("bootstrap has no parent directory")?;
        let Some((secret, auth, (backend_http, _), pool, terminals, families)) = native else {
            let Some((node, claim)) = crate::state::NodeServices::prepare(&bootstrap, &path, home)?
            else {
                return Ok(ServeExit::Exit);
            };
            // A node has no configuration epoch and no backend worker: compiled defaults,
            // and gdaemon rotates its own files.
            crate::logging::activate(crate::logging::LogSettings::for_home(home), None)?;
            let terminal_host = match gobby_core::machine::read_machine_id_from_home(home) {
                Ok(machine_id) => {
                    use crate::nodes::agents::host::{NodeEpochAuthority, node_host_options};
                    let host = gobby_terminals::host::HostSupervisor::new(
                        node_host_options(home, machine_id),
                        Arc::new(NodeEpochAuthority { agents: node.agents.clone() }),
                    );
                    if let Err(error) = host.start().await {
                        tracing::warn!(
                            target: TARGET,
                            "gdaemon node terminal host unavailable (supervisor will retry): {error}"
                        );
                    }
                    Some(host)
                }
                Err(error) => {
                    tracing::warn!(
                        target: TARGET,
                        "gdaemon node terminal host identity unavailable: {error}"
                    );
                    None
                }
            };
            crate::nodes::hooks::drain::boot_release(&node.hook_ledger).await?;
            crate::nodes::agents::workspace::retry_removals(&node.agents).await?;
            let mut heartbeat = crate::heartbeat::HeartbeatHost::new();
            crate::nodes::hooks::drain::register_jobs(&mut heartbeat, node.clone())?;
            crate::nodes::agents::reports::register_jobs(&mut heartbeat, node.clone())?;
            let http = bind_listeners(&bootstrap.bind_host, bootstrap.daemon_port).await?;
            let ws = bind_listeners(&bootstrap.bind_host, bootstrap.websocket_port).await?;
            let doors = http
                .into_iter()
                .map(|listener| (listener, FrontDoor::node(node.clone(), false)))
                .chain(
                    ws.into_iter()
                        .map(|listener| (listener, FrontDoor::node(node.clone(), true))),
                )
                .collect();
            let channel = tokio::spawn(crate::nodes::channel::run_client(
                node.clone(),
                crate::nodes::channel::ChannelTiming::default(),
            ));
            let reporter = tokio::spawn(crate::nodes::agents::reports::report_loop(node.clone()));
            let agents = node.agents.clone();
            let exit_watch = tokio::spawn(async move {
                crate::nodes::agents::launch::watch_exits(&agents).await
            });
            let result = serve_doors(
                doors,
                tls.map(|loaded| loaded.config),
                heartbeat,
                shutdown_signal(RunnerMode::Python),
            )
            .await;
            channel.abort();
            let _ = channel.await;
            reporter.abort();
            let _ = reporter.await;
            exit_watch.abort();
            let _ = exit_watch.await;
            // Stop supervision only; live terminal processes survive a daemon restart.
            drop(terminal_host);
            drop(claim);
            return result.map(|()| ServeExit::Exit);
        };
        let Some((state, mut supervisor)) = crate::state::RuntimeState::prepare_with_runner(
            &bootstrap,
            home,
            &secret,
            pool.clone(),
            runner,
        )?
        else {
            tracing::warn!(
                target: TARGET,
                "gdaemon serve: runtime singleton claim unavailable \
                 (another owner or live service reservation): {}",
                home.join("gobby.pid").display()
            );
            return Ok(ServeExit::Exit);
        };
        // The recovery order runs only for a worker served by the Rust runner.
        let (writer, admission) = crate::state::worker_admission(form, runner).unzip();
        let recovery = writer
            .as_ref()
            .map(|_| (RecoveryRegistry::default(), RecoveryProgress::new()));
        let pool = pool.context("backend requires database_url")?;
        let database_url = bootstrap
            .database_url
            .clone()
            .context("backend requires database_url")?;
        let broker = crate::websocket::broker::BroadcastBroker::default();
        let hub = PgHubStep {
            connector: Arc::new(PgHubConnector::new(database_url)),
            home: home.to_owned(),
            bootstrap_path: path.clone(),
            runtime_role: PgHubStep::RUNTIME_ROLE,
        };
        let secrets = SecretStore::new(Arc::clone(&pool), home.to_owned());
        let reader = StoredConfigReader::new(Arc::clone(&pool), secrets);
        let probes = probes(Arc::clone(&pool));
        let mut extensions = InternalCaller::extensions(
            SocketAddr::from(([127, 0, 0, 1], backend_http)),
            Arc::clone(&auth),
            form,
        );
        let registry = mcp::registry_hook::production_registry(&mcp::registry_hook::ServeDeps {
            pool: Arc::clone(&pool),
        })?;
        let compiled = BackendTable::compiled_default(&registry);
        let table = BackendTable::new(
            compiled.entries().map(|(key, backend)| (key.clone(), backend)),
            mcp::serve_policy(WorkerHandle::new(supervisor.exchange_watch())),
        )?;
        let tools = NativeTools::new(
            registry,
            table,
            Arc::new(HubCallerSessions::new(Arc::clone(&pool))),
        )
        .with_leases(mcp::runtime::shared_hub_leases(Arc::clone(&pool)))
        .with_post_dispatch(mcp::serve_completion(
            WorkerHandle::new(supervisor.exchange_watch()),
            Arc::clone(&pool),
        ))
        .with_proxy(mcp::serve_proxy(
            WorkerHandle::new(supervisor.exchange_watch()),
            mcp::serve_compat_client(
                SocketAddr::from(([127, 0, 0, 1], backend_http)),
                Arc::clone(&auth),
                form,
            ),
        ));
        extensions.insert(tools);
        extensions.insert(crate::front_door::sessions::status_worker(
            supervisor.exchange_watch(),
        ));
        extensions.insert(McpBindHost(bootstrap.bind_host.clone(), mount));
        if let Some((registry, progress)) = &recovery {
            extensions.insert(registry.clone());
            extensions.insert(progress.clone());
        }
        // The admin lifecycle claim is live only when the families see Rust mode here.
        extensions.insert(runner);
        let bin =
            gobby_core::installed_set::native_bin_dir().unwrap_or_else(|| home.join("bin"));
        let (wired, ports) = admin_ports::wire(
            supervisor,
            form,
            runner,
            SocketAddr::from(([127, 0, 0, 1], backend_http)),
            admin_ports::Dirs { home, bin },
            &pool,
        );
        supervisor = wired;
        if let Some(ports) = ports {
            extensions.insert(ports);
        }
        // The hub answers node admission for the Projects family, which reads the authority
        // when it starts and the hub's machine from the home. Without a readable hub machine id
        // the family refuses a node's question as admission unavailable.
        if let Err(error) = gobby_core::machine::read_machine_id_from_home(home) {
            tracing::warn!(
                target: TARGET,
                "gdaemon serve: node admission is unavailable: {error}"
            );
        }
        // One value decides class B for the node admission authority and every listener's front
        // door, so the two cannot name different owners.
        let browser_testing =
            browser_testing_for(form, Arc::new(HubAgentAuthority::new(Arc::clone(&pool))));
        crate::nodes::admission_api::install(
            &mut extensions,
            crate::nodes::admission_api::HubNodeAdmission::new(
                auth.key_resolver(),
                Arc::clone(&pool),
                browser_testing.clone(),
            ),
        );
        let outcome = crate::startup::sequence::before_bind(
            form,
            BeforeBind {
                mode: supervisor.runner_mode(),
                hub: &hub,
                config: &reader,
                probes: &probes,
                content: &NativeContentSteps(Vec::new()),
                prepare: crate::family_start::PrepareInputs {
                    serve_pool: Some(Arc::clone(&pool)),
                    home: home.to_owned(),
                    routes: bootstrap.front_door.routes.clone(),
                    publisher: Arc::new(BroadcastBrokerPublisher::new(broker.clone())),
                    backend: Some(state.backend.clone()),
                    lease: state.lease_state.clone(),
                    epoch_source: Arc::new(ActiveConfigSource {
                        pool: Arc::clone(&pool),
                        token: gobby_core::grant::deployment_token(home),
                    }),
                    cpu_count: std::thread::available_parallelism()
                        .map_or(1, |count| u32::try_from(count.get()).unwrap_or(u32::MAX)),
                    families: families.to_vec(),
                    extensions,
                    startup: None,
                },
                progress: crate::startup::progress::shared(),
                bootstrap_path: path.clone(),
            },
        )
        .await?;
        // A decided refusal is published before any listener serves.
        let started = publish_start_outcome(&supervisor, outcome);
        // An admitted start freezes the native recovery registrations; a refused one runs none.
        let recovery = match (recovery, &started) {
            (Some((registry, progress)), Ok(_)) => Some((registry.freeze(), progress)),
            _ => None,
        };
        let (applier, mut first_read) = match &started {
            Ok(started) => {
                let routed = RoutedActivation {
                    settings: crate::logging::LogSettings::for_home(home),
                    backend_command: routed_backend_command(form, home)?,
                    start_warnings: started.start_warnings.clone(),
                    config: started.ctx.subscribe_config(),
                };
                routed.start(started.config_read).await?
            }
            Err(_) => (None, None),
        };
        let native_routes = if bootstrap.mode == RunMode::Hub {
            NativeRoutes::Hub(Arc::new(crate::nodes::HubNodes {
                db: Arc::clone(&pool),
                registry: Default::default(),
                timing: Default::default(),
            }))
        } else {
            NativeRoutes::Standalone(Some(Arc::clone(&pool)))
        };
        let compare_log = Arc::new(CompareLog::open(home).with_context(|| {
            format!(
                "cannot open the front-door compare log under {}",
                home.display()
            )
        })?);
        let mut listeners = bind(
            &bootstrap.bind_host,
            bootstrap.daemon_port,
            backend_http,
            false,
        )
        .await?;
        listeners.extend(
            bind(
                &bootstrap.bind_host,
                bootstrap.websocket_port,
                backend_http,
                true,
            )
            .await?,
        );
        // A whole start's restart horizon is the instant the listeners that live hooks reach
        // were bound.
        let recovery = recovery.map(|(native, progress)| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            (
                native,
                progress,
                i64::try_from(now.as_millis()).unwrap_or(i64::MAX),
            )
        });
        // The configuration poller runs once the doors are bound.
        let poller = started.as_ref().ok().map(|started| {
            crate::family_start::spawn_config_poller(
                Arc::new(ActiveConfigSource {
                    pool: Arc::clone(&pool),
                    token: gobby_core::grant::deployment_token(home),
                }),
                started.ctx.config_publisher(),
                CONFIG_POLL,
                first_read.take(),
            )
        });
        let native_ws = NativeWs::new(
            broker,
            secret.clone(),
            (form == StartForm::Worker).then(|| state.write_token.clone()),
            SocketAddr::from(([127, 0, 0, 1], backend_http)),
        )
        .with_admission(admission.clone());
        let retire = tokio::spawn({
            let native_ws = native_ws.clone();
            let backend = state.backend.clone();
            async move { native_ws.retire_on_backend_change(backend).await }
        });
        if let Ok(started) = started.as_ref() {
            supervisor = supervisor.with_native_families(&started.activation);
        }
        if let (Some((native, progress, start_horizon_ms)), Ok(started), Some(writer)) =
            (recovery, started.as_ref(), writer)
        {
            supervisor = supervisor.with_recovery(Arc::new(
                RecoveryDriver::new(
                    RECOVERY_ORDER,
                    native,
                    started.activation.clone(),
                    started.ctx.clone(),
                    progress,
                    bootstrap.mode,
                    start_horizon_ms,
                )
                .with_admission(writer),
            ));
        }
        stop_control = (runner == RunnerMode::Rust).then(|| supervisor.stop_control());
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let (context, mut lifecycle) = match started {
            Ok(started) => (
                Some(Arc::new(started.ctx.clone())),
                tokio::spawn(owner_run(
                    state.clone(),
                    match form {
                        StartForm::Worker => supervisor,
                        StartForm::NoWorker => supervisor.without_child(),
                    },
                    shutdown,
                    bootstrap.clone(),
                    terminals,
                    home.to_owned(),
                    started,
                )),
            ),
            Err(_) => (
                None,
                tokio::spawn(crate::state::RuntimeState::hold_refused(supervisor, shutdown)),
            ),
        };
        let served = async {
            let mut owner_result = None;
            let mut signalled = false;
            let mut signal = pin!(signal_stop(shutdown_signal(runner), stop_control.clone()));
            let result = serve_with_runtime(
                listeners,
                &bootstrap.front_door.routes,
                tls.map(|loaded| loaded.config),
                auth,
                ListenerShared {
                    admission,
                    runtime: Some(state),
                    native: native_routes,
                    compare_log: Some(compare_log),
                    families,
                    native_ws: Some(native_ws),
                    context,
                    start_form: Some(form),
                    agent_authority: Some(Arc::new(HubAgentAuthority::new(Arc::clone(&pool)))),
                    session_cookies: Some(Arc::new(SessionCookieVerifier::new(pool))),
                    credential_home: Some(Arc::from(home)),
                    browser_testing,
                },
                async {
                    tokio::select! {
                        () = &mut signal => { signalled = true; },
                        finished = &mut lifecycle => { owner_result = Some(finished); },
                    }
                },
            )
            .await;
            retire.abort();
            // The applier first: a gate still waiting must not see the poller's signal dropped.
            for task in applier.iter().chain(&poller) {
                task.abort();
            }
            stop.send_replace(true);
            match owner_result {
                Some(finished) => finished,
                None => lifecycle.await,
            }
            .context("runtime owner task failed")??;
            // A signal during the teardown counts too.
            signalled = signalled || signal.now_or_never().is_some();
            result.map(|()| ServeExit::of(stop_control.as_ref(), signalled))
        };
        ending::by_teardown(stop_control.as_ref(), served).await
    });
    ending::end_runtime(runtime, stop_control.as_ref());
    ending::log_end(&result, stop_control.as_ref());
    exit_on_readiness_failure(&result);
    result
}

#[cfg(unix)]
struct McpBindHost(String, GatewayMount);

#[cfg(unix)]
pub(crate) async fn install_mcp_runtime(
    mut parts: gobby_core::family::ContextParts,
) -> gobby_core::family::ContextParts {
    // Start with the prepared handles. The final context also owns the runtime itself.
    let ctx = FamilyContext::new(gobby_core::family::ContextParts {
        publisher: Arc::clone(&parts.publisher),
        backend: parts.backend.clone(),
        lease: parts.lease.clone(),
        budget: parts.budget.clone(),
        serve_pool: parts.serve_pool.clone(),
        config: parts.config.clone(),
        home: parts.home.clone(),
        degraded: Default::default(),
        config_publisher: Arc::clone(&parts.config_publisher),
        startup: parts.startup.clone(),
        extensions: parts.extensions.clone(),
    });
    if let Some(host) = ctx.extension::<McpBindHost>()
        && host.1 == GatewayMount::Native
    {
        let runtime =
            mcp::runtime::start(&ctx, &host.0, host.1, mcp::runtime::tailscale_node_name()).await;
        parts.extensions.insert(runtime);
    }
    parts
}

/// Ends the process as Python's runner ends a failed start, with `Fatal error: {message}` on
/// stderr and exit 1 (runner_lifecycle.py:342-348), when readiness ended it. Every other error
/// returns to the caller.
#[cfg(unix)]
fn exit_on_readiness_failure(result: &Result<ServeExit>) {
    if let Err(error) = result
        && let Some(failure) = error.downcast_ref::<crate::startup::readiness::ReadinessFailure>()
    {
        crate::logging::raw_stderr(&format!("Fatal error: {failure}"));
        std::process::exit(1);
    }
}

#[cfg(not(unix))]
pub fn run() -> Result<ServeExit> {
    anyhow::bail!(
        "gdaemon serve is unsupported on Windows; launch the Python daemon with gobby start"
    )
}

/// Publishes a decided refusal on `supervisor` before any listener serves, and hands an
/// admitted start's families on.
#[cfg(unix)]
pub fn publish_start_outcome(
    supervisor: &crate::lifecycle::backend::BackendSupervisor,
    outcome: StartOutcome,
) -> std::result::Result<crate::family_start::ProcessFamilies, String> {
    match outcome {
        StartOutcome::Admitted(families) => Ok(families),
        StartOutcome::Refused(reason) => {
            supervisor.refuse(reason.clone());
            Err(reason)
        }
    }
}

/// Who decides class B cookies for `form`.
pub fn browser_testing_for(
    form: StartForm,
    liveness: Arc<dyn crate::front_door::admission::browser::CapabilityLiveness>,
) -> crate::front_door::admission::browser::BrowserTesting {
    use crate::front_door::admission::browser::{BrowserTesting, BrowserTestingRegistry};
    match form {
        StartForm::Worker => BrowserTesting::default(),
        // With no Python worker, nothing else can mint or verify class B cookies.
        StartForm::NoWorker => BrowserTesting::Native {
            registry: Arc::new(BrowserTestingRegistry::new()),
            liveness,
        },
    }
}

/// The backend command whose handler rotates the log files it shares with gdaemon, if any.
#[cfg(unix)]
fn routed_backend_command(form: StartForm, home: &Path) -> Result<Option<String>> {
    if form == StartForm::NoWorker {
        return Ok(None);
    }
    let command = BackendConfig::from_environment(home)?.command;
    let command: Vec<_> = command.iter().map(|part| part.to_string_lossy()).collect();
    Ok(Some(command.join(" ")))
}

#[cfg(unix)]
async fn owner_run(
    state: Arc<crate::state::RuntimeState>,
    supervisor: crate::lifecycle::backend::BackendSupervisor,
    shutdown: tokio::sync::watch::Receiver<bool>,
    bootstrap: HubDatabaseBootstrap,
    terminals: gobby_terminals::family::RouteLatch,
    home: std::path::PathBuf,
    families: crate::family_start::ProcessFamilies,
) -> Result<()> {
    state
        .run(supervisor, shutdown, bootstrap, terminals, home, families)
        .await
}

/// Routed logging for a hub or standalone start. It activates only after the first
/// successful configuration read; until then the pre-configuration sink (stderr) stays.
#[cfg(unix)]
struct RoutedActivation {
    settings: crate::logging::LogSettings,
    backend_command: Option<String>,
    start_warnings: Vec<String>,
    config: tokio::sync::watch::Receiver<gobby_core::family::ConfigEpoch>,
}

/// The epoch applier task, and the signal the poller fires on its first successful read
/// when activation waits for it.
#[cfg(unix)]
type RoutedTasks = (
    Option<tokio::task::JoinHandle<()>>,
    Option<tokio::sync::oneshot::Sender<()>>,
);

#[cfg(unix)]
impl RoutedActivation {
    /// When the start's own read succeeded, activates now, so files that cannot be opened
    /// fail the start. Otherwise a task waits for the poller's first successful read and
    /// activates then; a failure there is reported on stderr and the pre-configuration
    /// sink stays. Each path activates, applies the current epoch, replays the start's
    /// warnings, then follows the epochs.
    async fn start(self, config_read: bool) -> Result<RoutedTasks> {
        let Self {
            settings,
            backend_command,
            start_warnings,
            mut config,
        } = self;
        // The files open under the epoch current at activation; the applier then applies
        // that epoch from the same channel and reports its rejected settings.
        let activate = move |current: gobby_core::family::ConfigEpoch| {
            crate::logging::activate_at(
                settings,
                backend_command.as_deref(),
                &current.active_values,
            )
        };
        if config_read {
            crate::family_start::activate_after_first_read(None, config.clone(), activate).await?;
            let applier = crate::logging::epoch::spawn_applier(config);
            crate::family_start::replay_start_warnings(&start_warnings);
            return Ok((Some(applier), None));
        }
        let (signal, readable) = tokio::sync::oneshot::channel();
        let applier = tokio::spawn(async move {
            let gate = config.clone();
            match crate::family_start::activate_after_first_read(Some(readable), gate, activate)
                .await
            {
                Ok(()) => {
                    crate::logging::epoch::apply_current(&mut config);
                    crate::family_start::replay_start_warnings(&start_warnings);
                    crate::logging::epoch::follow(config).await;
                }
                Err(error) => crate::logging::raw_stderr(&format!(
                    "gdaemon serve: routed logging did not activate; records stay on stderr: \
                     {error:#}"
                )),
            }
        });
        Ok((Some(applier), Some(signal)))
    }
}

/// Load front-door bootstrap; the contained corpus uses the unsupervised entry.
/// when the front door is disabled.
pub fn load_enabled_bootstrap(path: &Path) -> Result<HubDatabaseBootstrap> {
    let bootstrap =
        read_hub_database_bootstrap_file(path)?.unwrap_or_else(|| HubDatabaseBootstrap {
            mode: gobby_core::bootstrap::RunMode::Standalone,
            hub_daemon_url: None,
            hub_cert: None,
            database_url: None,
            api_key: None,
            daemon_url: None,
            bind_host: DEFAULT_BIND_HOST.to_owned(),
            daemon_port: DEFAULT_DAEMON_PORT,
            websocket_port: DEFAULT_WEBSOCKET_PORT,
            front_door: FrontDoorBootstrap::default(),
        });
    if !bootstrap.front_door.enabled {
        anyhow::bail!(
            "front_door_disabled: front_door.enabled is false in {}; Python binds the public ports and gdaemon serve does not run",
            path.display()
        );
    }
    Ok(bootstrap)
}

/// Bind `host:port`, plus a same-port loopback companion when `host` is a
/// concrete non-loopback address, so a local client dialing loopback always
/// reaches the front door.
pub async fn bind(
    host: &str,
    port: u16,
    backend_port: u16,
    ws_listener: bool,
) -> Result<Vec<PublicListener>> {
    let backend = SocketAddr::from(([127, 0, 0, 1], backend_port));
    Ok(bind_listeners(host, port)
        .await?
        .into_iter()
        .map(|listener| PublicListener {
            listener,
            backend,
            ws_listener,
        })
        .collect())
}

async fn bind_listeners(host: &str, port: u16) -> Result<Vec<TcpListener>> {
    let listener = TcpListener::bind(bind_addr(host, port).await?)
        .await
        .with_context(|| format!("failed to bind {host}:{port}"))?;
    let bound = listener
        .local_addr()
        .context("bound listener has no address")?;
    let mut listeners = vec![listener];
    if let Some(companion) = companion_addr(bound) {
        let listener = TcpListener::bind(companion)
            .await
            .with_context(|| format!("failed to bind the loopback companion {companion}"))?;
        listeners.push(listener);
    }
    Ok(listeners)
}

/// The loopback address of the same family and port a concrete non-loopback
/// bind adds. A wildcard or loopback bind already accepts loopback and gets none.
pub fn companion_addr(bound: SocketAddr) -> Option<SocketAddr> {
    let ip = bound.ip();
    if ip.is_unspecified() || ip.is_loopback() {
        return None;
    }
    let loopback = match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
    };
    Some(SocketAddr::new(loopback, bound.port()))
}

/// Whether a connection that did not open with a TLS handshake may be served
/// in plaintext: only from loopback, counting IPv4-mapped IPv6 peers.
pub fn plaintext_allowed(peer: IpAddr) -> bool {
    peer.to_canonical().is_loopback()
}

/// The address `host` binds, chosen as the Python daemon's uvicorn chooses it: an
/// IPv6 literal binds IPv6 and anything else binds IPv4, so `localhost` is
/// `127.0.0.1` even where the resolver lists `::1` first.
async fn bind_addr(host: &str, port: u16) -> Result<SocketAddr> {
    let ipv6 = host.contains(':');
    tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("failed to resolve bind host {host}"))?
        .find(|addr| addr.is_ipv6() == ipv6)
        .with_context(|| {
            let family = if ipv6 { "IPv6" } else { "IPv4" };
            format!("bind host {host} has no {family} address")
        })
}

/// Serve every listener until `shutdown` resolves. With `tls`, a connection
/// opening with a TLS handshake is served over TLS from any peer, and any
/// other connection is served in plaintext only to a loopback peer.
pub async fn serve(
    listeners: Vec<PublicListener>,
    routes: &BTreeMap<String, RouteBackend>,
    tls: Option<Arc<ServerConfig>>,
    auth: Arc<AuthState>,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let shared = ListenerShared {
        families: FAMILIES,
        ..ListenerShared::default()
    };
    serve_with_runtime(listeners, routes, tls, auth, shared, shutdown).await
}

/// What `run` adds to every listener's [`FrontDoorState`]; `serve` sets only `families`.
#[derive(Default)]
struct ListenerShared {
    /// The worker's admission generation; `None` where no Rust-managed worker serves.
    admission: Option<crate::front_door::worker_admission::AdmissionHandle>,
    #[cfg(unix)]
    runtime: Option<Arc<crate::state::RuntimeState>>,
    native: NativeRoutes,
    compare_log: Option<Arc<CompareLog>>,
    families: &'static [&'static dyn RouteFamily<FrontDoorState>],
    /// One transport shared by every listener; drained after the doors stop.
    native_ws: Option<NativeWs>,
    /// The process's family context; without one each door keeps the unconfigured one.
    context: Option<Arc<FamilyContext>>,
    /// The start form each listener's proxy client is built for; `None` keeps the worker's.
    start_form: Option<StartForm>,
    /// The class A cookie verifier over the serve pool; `None` refuses class A cookies.
    session_cookies: Option<Arc<SessionCookieVerifier>>,
    /// The Gobby home holding the break-glass credential and the capability signing key;
    /// `None` never admits break-glass or an agent bearer.
    credential_home: Option<Arc<Path>>,
    /// The hub liveness and session reads behind agent bearers; `None` refuses them.
    agent_authority: Option<Arc<dyn AgentAuthority>>,
    /// Who decides class B cookies at each listener's native serving points. `run` shares the
    /// value with the node admission authority.
    browser_testing: crate::front_door::admission::browser::BrowserTesting,
}

async fn serve_with_runtime(
    listeners: Vec<PublicListener>,
    routes: &BTreeMap<String, RouteBackend>,
    tls: Option<Arc<ServerConfig>>,
    auth: Arc<AuthState>,
    shared: ListenerShared,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let mut doors = Vec::with_capacity(listeners.len());
    for PublicListener {
        listener,
        backend,
        ws_listener,
    } in listeners
    {
        let mut state = FrontDoorState {
            admission: shared.admission.clone(),
            #[cfg(unix)]
            runtime: shared.runtime.clone(),
            native: shared.native.clone(),
            compare_log: shared.compare_log.clone(),
            ws_listener,
            session_cookies: shared.session_cookies.clone(),
            credential_home: shared.credential_home.clone(),
            agent_authority: shared.agent_authority.clone(),
            browser_testing: shared.browser_testing.clone(),
            ..FrontDoorState::new(backend, BackendState::Down, auth.clone())
        };
        if let Some(native_ws) = &shared.native_ws {
            state.native_ws = native_ws.clone();
        }
        if let Some(context) = &shared.context {
            state.context = Arc::clone(context);
            // CORS is restart-bound, so the door reads it once, from the epoch at its start.
            let epoch = context.config_epoch();
            let policy = crate::front_door::cors::CorsPolicy::from_values(&epoch.active_values);
            state = state.with_cors(policy);
        }
        if let Some(form) = shared.start_form {
            state.client = crate::front_door::proxy::client_for(form);
        }
        let table = RouteTable::new(shared.families, routes, &state);
        doors.push((listener, FrontDoor::new(state, table)));
    }
    let result = serve_doors(doors, tls, crate::heartbeat::HeartbeatHost::new(), shutdown).await;
    if let Some(native_ws) = &shared.native_ws {
        native_ws.shutdown().await;
    }
    result
}

#[cfg(unix)]
mod admin_ports;
mod doors;
#[cfg(unix)]
pub(crate) mod ending;

#[cfg(test)]
mod tests;

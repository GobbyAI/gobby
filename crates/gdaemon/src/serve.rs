//! `gdaemon serve`: bind the public HTTP and WS ports and run the front door.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use gobby_core::bootstrap::{
    DEFAULT_BIND_HOST, DEFAULT_DAEMON_PORT, DEFAULT_WEBSOCKET_PORT, FrontDoorBootstrap,
    HubDatabaseBootstrap, RouteBackend, TlsMode, read_hub_database_bootstrap_file,
};
#[cfg(unix)]
use gobby_core::bootstrap::{RunMode, backend_ports, bootstrap_path};
use gobby_core::family::FamilyContext;
#[cfg(unix)]
use gobby_core::mcp::ToolRegistry;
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
use crate::front_door::routes::{FAMILIES, RouteTable};
#[cfg(unix)]
use crate::front_door::routes::{terminal_route_latch, unimplemented_families};
#[cfg(unix)]
use crate::front_door::tls;
use crate::front_door::{FrontDoor, FrontDoorState};
#[cfg(unix)]
use crate::front_door::{internal_call::InternalCaller, registry::selectable};
#[cfg(unix)]
use crate::lifecycle::pid_file::{InheritedClaimInput, adopt_inherited_claim};
#[cfg(unix)]
use crate::lifecycle::recovery::{RECOVERY_ORDER, driver::RecoveryDriver};
use crate::lifecycle::stop::control::StopControl;
#[cfg(unix)]
use crate::lifecycle::worker_handshake::RunnerMode;
#[cfg(unix)]
use crate::mcp::{
    self,
    caller_sessions::HubCallerSessions,
    dispatch::PreDispatch,
    intercept::NativeTools,
    preflight::WorkerHandle,
    routing::{Backend, BackendTable, ToolKey},
    surface::GatewayMount,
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
use gobby_runtime::active_credentials::ActiveCredentials;
#[cfg(unix)]
use gobby_runtime::secrets::SecretStore;

pub use doors::serve_doors;
#[cfg(unix)]
use doors::{shutdown_signal, signal_stop};
pub use entry::run;
#[cfg(unix)]
pub use entry::{run_form, run_form_with_runner};
#[cfg(unix)]
use owned::{Doors, Owner, serve_owned};
#[cfg(unix)]
use routed::{RoutedActivation, routed_backend_command};

/// The routed target of the serve path's records.
const TARGET: &str = "gobby.daemon";

// The native owner can be enabled once every bundled kind, including skills, is ready.
#[cfg(unix)]
const NATIVE_BUNDLED_CONTENT: bool = false;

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
    run_adopting(form, runner, mount, &[], probes, None)
}

/// Serve's backend table over `registry`: every tool on Proxy except the `native` ones. A
/// `native` key `registry` does not compose is refused.
#[cfg(unix)]
pub fn backend_table(
    registry: &ToolRegistry,
    native: &[ToolKey],
    policy: Option<Arc<dyn PreDispatch>>,
) -> Result<BackendTable> {
    let compiled = BackendTable::compiled_default(registry);
    let mut entries: BTreeMap<_, _> = compiled.entries().map(|(k, b)| (k.clone(), b)).collect();
    for key in native {
        *entries.get_mut(key).with_context(|| {
            format!("{}:{} is not in the gateway registry", key.server, key.tool)
        })? = Backend::Native;
    }
    Ok(BackendTable::new(entries, policy)?)
}

/// `gdaemon serve` as [`run_form_with_runner_and_mount`], with `native_tools` compiled
/// Native. Only isolated harnesses name any: no command, setting or variable reaches this list.
#[cfg(unix)]
pub fn run_form_with_native_tools<P, F>(
    form: StartForm,
    runner: RunnerMode,
    mount: GatewayMount,
    native_tools: &[ToolKey],
    probes: F,
) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    run_adopting(form, runner, mount, native_tools, probes, None)
}

/// The serve body. `inherited` is the handoff tuple `main` captured; it is adopted before any
/// startup effect, and a refusal ends the start before anything is written. `native_tools`
/// are compiled Native ([`run_form_with_native_tools`]).
#[cfg(unix)]
fn run_adopting<P, F>(
    form: StartForm,
    runner: RunnerMode,
    mount: GatewayMount,
    native_tools: &[ToolKey],
    probes: F,
    inherited: Option<InheritedClaimInput>,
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
    let pid_file = path
        .parent()
        .context("bootstrap has no parent directory")?
        .join("gobby.pid");
    let adopted = adopt_inherited_claim(&pid_file, inherited)?;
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
    let diagnostics = crate::startup::diagnostics::StartupDiagnostics::default();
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
            .map(|url| diagnostics.build_serve_pool(url).map(Arc::new))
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
            let Some((node, claim)) =
                crate::state::NodeServices::prepare_claimed(&bootstrap, &path, home, adopted)?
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
            let (host, tls_mode) = (&bootstrap.bind_host, bootstrap.front_door.tls.mode);
            let http = bind_listeners(host, bootstrap.daemon_port, tls_mode).await?;
            let ws = bind_listeners(host, bootstrap.websocket_port, tls_mode).await?;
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
        let Some((state, mut supervisor)) = crate::state::RuntimeState::prepare_claimed(
            &bootstrap,
            home,
            &secret,
            pool.clone(),
            runner,
            adopted,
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
            connector: Arc::new(
                PgHubConnector::new(database_url).with_startup_diagnostics(diagnostics.clone()),
            ),
            home: home.to_owned(),
            bootstrap_path: path.clone(),
            runtime_role: PgHubStep::RUNTIME_ROLE,
        };
        let secrets = SecretStore::new(Arc::clone(&pool), home.to_owned());
        let reader = StoredConfigReader::new(Arc::clone(&pool), secrets)
            .with_startup_diagnostics(diagnostics.clone());
        let probes = probes(Arc::clone(&pool));
        let native_routes = if bootstrap.mode == RunMode::Hub {
            NativeRoutes::Hub(Arc::new(crate::nodes::HubNodes {
                db: Arc::clone(&pool),
                registry: Default::default(),
                timing: Default::default(),
            }))
        } else {
            NativeRoutes::Standalone(Some(Arc::clone(&pool)))
        };
        let mut extensions = InternalCaller::extensions(
            SocketAddr::from(([127, 0, 0, 1], backend_http)),
            Arc::clone(&auth),
            form,
        );
        extensions.insert(Arc::new(crate::agent_effects::AgentEffects::new(
            home.to_owned(),
            match &native_routes {
                NativeRoutes::Hub(nodes) => Some(Arc::clone(nodes)),
                _ => None,
            },
            Arc::clone(&pool),
        )) as Arc<dyn gobby_agents::effects::MachineEffects>);
        extensions.insert(ActiveCredentials::new(Arc::clone(&pool), home));
        let composer_release = (form == StartForm::Worker && runner == RunnerMode::Rust)
            .then(|| crate::front_door::sessions::composer_worker(supervisor.worker_ops()));
        if let Some(port) = composer_release.clone() {
            extensions.insert(port);
        }
        let registry = mcp::registry_hook::production_registry(&mut mcp::registry_hook::ServeDeps {
            pool: Arc::clone(&pool),
            services: &mut extensions,
            composer_release,
            worker_ops: supervisor.worker_ops(),
        })?;
        let policy = mcp::serve_policy(WorkerHandle::new(supervisor.exchange_watch()));
        let table = backend_table(&registry, native_tools, policy)?;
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
        extensions.insert(gobby_sessions::transcript_service::TranscriptHost::new(
            Arc::clone(&pool),
            home.to_owned(),
        ));
        extensions.insert(
            crate::front_door::hook_execution::session_codex_observations(
                std::env::home_dir().as_deref(),
            ),
        );
        extensions.insert(crate::front_door::hook_execution::claude_projects_root(
            std::env::home_dir().as_deref(),
        ));
        extensions.insert(McpBindHost(bootstrap.bind_host.clone(), mount));
        extensions.insert(diagnostics.clone());
        let cron_owner = Arc::new(std::sync::OnceLock::new());
        if let Some((registry, progress)) = &recovery {
            extensions.insert(registry.clone());
            extensions.insert(progress.clone());
            extensions.insert(RecoveryDriver::cron_manual_service(Arc::clone(&cron_owner)));
        }
        let delivery = recovery.as_ref().map(|(_, progress)| {
            let pending = crate::completion_delivery::hub_pending(Arc::clone(&pool));
            let (ops, progress) = (supervisor.worker_ops(), progress.clone());
            crate::completion_delivery::serve_completion(&mut extensions, ops, pending, progress)
        });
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
        if NATIVE_BUNDLED_CONTENT && form == StartForm::Worker && runner == RunnerMode::Rust {
            supervisor =
                supervisor.with_native_templates(native_templates::worker_template_publisher(&pool));
        }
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
        extensions.insert(supervisor.worker_ops());
        extensions.insert(gobby_terminals::ws::TerminalHandle::default());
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
                    diagnostics,
                    config: started.ctx.subscribe_config(),
                };
                routed.start(started.config_read).await?
            }
            Err(_) => (None, None),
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
            bootstrap.front_door.tls.mode,
            backend_http,
            false,
        )
        .await?;
        listeners.extend(
            bind(
                &bootstrap.bind_host,
                bootstrap.websocket_port,
                bootstrap.front_door.tls.mode,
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
            supervisor = supervisor.with_native_families(&started.ctx, &started.activation);
            supervisor = supervisor.with_worker_owners(&started.ctx, &started.activation)?;
        }
        if let (Some((native, progress, start_horizon_ms)), Ok(started), Some(writer)) =
            (recovery, started.as_ref(), writer)
        {
            let driver = Arc::new(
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
            );
            let _ = cron_owner.set(Arc::downgrade(&driver));
            supervisor = supervisor.with_recovery(driver);
        }
        stop_control = (runner == RunnerMode::Rust).then(|| supervisor.stop_control());
        let owner = Owner {
            state,
            supervisor: match form {
                StartForm::Worker => supervisor,
                StartForm::NoWorker => supervisor.without_child(),
            },
            bootstrap: bootstrap.clone(),
            terminals,
            home: home.to_owned(),
            started,
            delivery,
        };
        let doors = Doors {
            listeners,
            routes: &bootstrap.front_door.routes,
            tls: tls.map(|loaded| loaded.config),
            auth,
            shared: ListenerShared {
                admission,
                native: native_routes,
                compare_log: Some(compare_log),
                families,
                native_ws: Some(native_ws),
                start_form: Some(form),
                agent_authority: Some(Arc::new(HubAgentAuthority::new(Arc::clone(&pool)))),
                session_cookies: Some(Arc::new(SessionCookieVerifier::new(pool))),
                credential_home: Some(Arc::from(home)),
                browser_testing,
                ..ListenerShared::default()
            },
        };
        // The applier before the poller: a gate still waiting must not see the poller's signal
        // dropped.
        let tasks = [Some(retire), applier, poller];
        let signal = signal_stop(shutdown_signal(runner), stop_control.clone());
        let served = async {
            let tasks = tasks.into_iter().flatten().collect();
            let signalled = serve_owned(owner, doors, tasks, signal).await?;
            Ok(ServeExit::of(stop_control.as_ref(), signalled))
        };
        ending::by_teardown(stop_control.as_ref(), served).await
    });
    ending::end_runtime(runtime, stop_control.as_ref());
    ending::log_end(&result, stop_control.as_ref());
    entry::exit_on_readiness_failure(&result);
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
    // Before admission, so no family dispatches through an empty slot.
    gobby_workflows::registry::bind_export_home(&ctx);
    mcp::registry_hook::fill_native_tools(&ctx);
    if let Some(host) = ctx.extension::<McpBindHost>()
        && host.1 == GatewayMount::Native
    {
        let runtime =
            mcp::runtime::start(&ctx, &host.0, host.1, mcp::runtime::tailscale_node_name()).await;
        parts.extensions.insert(runtime);
    }
    parts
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
            ui_port: gobby_core::bootstrap::DEFAULT_UI_PORT,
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
/// reaches the front door. With TLS off, only a loopback address is bound.
pub async fn bind(
    host: &str,
    port: u16,
    tls_mode: TlsMode,
    backend_port: u16,
    ws_listener: bool,
) -> Result<Vec<PublicListener>> {
    let backend = SocketAddr::from(([127, 0, 0, 1], backend_port));
    Ok(bind_listeners(host, port, tls_mode)
        .await?
        .into_iter()
        .map(|listener| PublicListener {
            listener,
            backend,
            ws_listener,
        })
        .collect())
}

async fn bind_listeners(host: &str, port: u16, tls_mode: TlsMode) -> Result<Vec<TcpListener>> {
    let addr = bind_addr(host, port).await?;
    // The bootstrap reader accepts a plaintext `localhost` by name; the resolver can answer it
    // with any address.
    if tls_mode == TlsMode::Off && !plaintext_allowed(addr.ip()) {
        anyhow::bail!(
            "refusing to bind {host}:{port} at {addr}: with front_door.tls.mode off, the front \
             door binds only a loopback address"
        );
    }
    let listener = TcpListener::bind(addr)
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
    /// One transport shared by every listener. Its sockets outlive the doors: `serve_owned` ends
    /// them.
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
    serve_doors(doors, tls, crate::heartbeat::HeartbeatHost::new(), shutdown).await
}

#[cfg(unix)]
mod admin_ports;
mod doors;
#[cfg(unix)]
pub(crate) mod ending;
mod entry;
#[cfg(unix)]
mod native_templates;
#[cfg(unix)]
mod owned;
#[cfg(unix)]
mod routed;

#[cfg(test)]
mod tests;

//! `gdaemon serve`: bind the public HTTP and WS ports and run the front door.

pub(crate) mod bm25_startup;

#[cfg(unix)]
pub mod bootstrap_mode;
mod embedding_generation;
pub use embedding_generation::{ServingConsumer, ServingSource, tool_fill::ToolEmbeddingFill};
pub(crate) use embedding_generation::{ServingRegistration, tool_fill::SearchState};

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::{net::SocketAddr, path::Path};

#[cfg(unix)]
use self::bootstrap_mode::read_bootstrap_file as read_hub_database_bootstrap_file;
use anyhow::{Context, Result};
use gobby_core::bootstrap::RunMode;
#[cfg(not(unix))]
use gobby_core::bootstrap::read_hub_database_bootstrap_file;
use gobby_core::bootstrap::{
    DEFAULT_BIND_HOST, DEFAULT_DAEMON_PORT, DEFAULT_WEBSOCKET_PORT, FrontDoorBootstrap,
    HubDatabaseBootstrap, RouteBackend, TlsMode,
};
use gobby_core::family::FamilyContext;
#[cfg(any(unix, windows))]
use gobby_core::mcp::ToolRegistry;
use gobby_core::route_family::RouteFamily;
use gobby_ingress::family::HOOKS_FAMILY;
use tokio::net::TcpListener;
use tokio_rustls::rustls::ServerConfig;

use crate::front_door::admission::agent::AgentAuthority;
use crate::front_door::admission::cookie::SessionCookieVerifier;
use crate::front_door::auth::AuthState;
#[cfg(all(test, unix))]
use crate::front_door::auth::KeyResolver;
use crate::front_door::compare::CompareLog;
use crate::front_door::health::BackendState;
use crate::front_door::registry::activation_plan;
#[cfg(all(test, unix))]
use crate::front_door::routes::terminal_route_latch;
use crate::front_door::routes::{FAMILIES, RouteTable};
use crate::front_door::{FrontDoor, FrontDoorState};
use crate::lifecycle::stop::control::StopControl;
#[cfg(unix)]
use crate::lifecycle::worker_handshake::RunnerMode;
#[cfg(unix)]
use crate::mcp::surface::GatewayMount;
#[cfg(any(unix, windows))]
use crate::mcp::{
    dispatch::PreDispatch,
    routing::{Backend, BackendTable, ToolKey},
};
use crate::nodes::NativeRoutes;
use crate::startup::StartForm;
#[cfg(unix)]
use crate::startup::readiness::ReadinessProbes;
#[cfg(any(unix, windows))]
use crate::startup::sequence::StartOutcome;
use crate::websocket::transport::NativeWs;

#[cfg(test)]
use doors::bind_addr;
use doors::bind_listeners;
pub use doors::{companion_addr, plaintext_allowed, serve_doors};
#[cfg(all(test, unix))]
use doors::{shutdown_signal, signal_stop};
pub use entry::run;
#[cfg(unix)]
pub use entry::{
    run_form, run_form_with_runner, run_form_with_runner_and_mount, run_template_fixture,
};
#[cfg(all(unix, feature = "memory-recovery-fixture"))]
pub use entry::{run_memory_coordination_fixture, run_memory_recovery_fixture};
#[cfg(all(test, unix))]
use fd_limit::{NOFILE_TARGET, raise_nofile_limit};
#[cfg(any(unix, windows))]
pub(crate) use mcp_runtime::{install_mcp_runtime, pipeline_runtime_owner};
#[cfg(all(test, unix))]
use owned::{Doors, Owner, serve_owned};
#[cfg(all(test, unix))]
use routed::{RoutedActivation, routed_backend_command};
#[cfg(any(unix, windows))]
use start::run_adopting;

/// The routed target of the serve path's records.
const TARGET: &str = "gobby.daemon";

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

/// Serve's backend table over `registry`: every tool on Proxy except the `native` ones. A
/// `native` key `registry` does not compose is refused.
#[cfg(any(unix, windows))]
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

/// `native_tools` with the reviewed Memory tools as one set: all of them when this start binds
/// Memory, none when Python serves it.
#[cfg(any(unix, windows))]
fn with_memory_tools(native_tools: &[ToolKey], bound: bool) -> Vec<ToolKey> {
    let memory = entry::MEMORY_TOOLS.map(|(server, tool)| ToolKey::new(server, tool));
    let mut selected: Vec<_> = native_tools
        .iter()
        .filter(|key| !memory.contains(key))
        .cloned()
        .collect();
    if bound {
        selected.extend(memory);
    }
    selected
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
    run_adopting(form, runner, mount, native_tools, probes, None, None)
}

/// Serve with native external MCP ownership for an isolated harness. The daemon CLI cannot select
/// this entry point; the daemon itself always uses the default pool policy. `native_tools` are
/// compiled Native. `leg_free_ws` opts into the socket fixture without a Python counterpart.
#[cfg(any(unix, windows))]
pub fn run_form_with_native_external_mcp<P, F>(
    form: StartForm,
    native_tools: &[ToolKey],
    config: crate::mcp_client::PoolConfig,
    leg_free_ws: bool,
    probes: F,
) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    run_adopting(
        form,
        RunnerMode::Rust,
        GatewayMount::Native,
        native_tools,
        probes,
        None,
        Some(start::ServeFixture::NativeExternalMcp {
            config,
            leg_free_ws,
        }),
    )
}

/// Publishes a decided refusal on `supervisor` before any listener serves, and hands an
/// admitted start's families on.
#[cfg(any(unix, windows))]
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

/// Refuses native Memory without native hooks: its tools rely on the hook door's gateway
/// policy. A node serves neither.
fn refuse_memory_without_hooks(bootstrap: &HubDatabaseBootstrap) -> Result<()> {
    let plan = activation_plan(FAMILIES, &bootstrap.front_door.routes);
    let native = |name: &str| {
        plan.iter()
            .any(|entry| entry.family.name() == name && entry.backend == RouteBackend::Native)
    };
    anyhow::ensure!(
        bootstrap.mode == RunMode::Node || !native("memory") || native(HOOKS_FAMILY),
        "memory_requires_native_hooks: Memory runs in Rust and needs the hooks family in Rust, \
         but front_door.routes.hooks sends hooks to Python; set front_door.routes.memory to \
         proxy in bootstrap.yaml"
    );
    Ok(())
}

/// The route refusals of a start, for the proof that runs before a daemon is stopped.
pub fn check_start_routes(path: &Path) -> Result<()> {
    read_hub_database_bootstrap_file(path)?
        .as_ref()
        .map_or(Ok(()), refuse_memory_without_hooks)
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
            lease_heartbeat_timeout: gobby_core::bootstrap::DEFAULT_LEASE_HEARTBEAT_TIMEOUT,
            front_door: FrontDoorBootstrap::default(),
        });
    if !bootstrap.front_door.enabled {
        anyhow::bail!(
            "front_door_disabled: front_door.enabled is false in {}; Python binds the public ports and gdaemon serve does not run",
            path.display()
        );
    }
    refuse_memory_without_hooks(&bootstrap)?;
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
    #[cfg(any(unix, windows))]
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
        let state = door_state(&shared, backend, ws_listener, &auth);
        let table = RouteTable::new(shared.families, routes, &state);
        doors.push((listener, FrontDoor::new(state, table)));
    }
    serve_doors(doors, tls, crate::heartbeat::HeartbeatHost::new(), shutdown).await
}

/// One backend door's state at its start, from what every listener shares.
fn door_state(
    shared: &ListenerShared,
    backend: SocketAddr,
    ws_listener: bool,
    auth: &Arc<AuthState>,
) -> FrontDoorState {
    let mut state = FrontDoorState {
        admission: shared.admission.clone(),
        #[cfg(any(unix, windows))]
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
        // CORS and the body drain bound are restart-bound, so the door reads them once,
        // from the epoch at its start.
        let epoch = context.config_epoch();
        let policy = crate::front_door::cors::CorsPolicy::from_values(&epoch.active_values);
        state.body_drain = drain::body_drain_from_values(&epoch.active_values);
        state = state.with_cors(policy);
    }
    if let Some(form) = shared.start_form {
        state.client = crate::front_door::proxy::client_for(form);
    }
    state
}

#[cfg(any(unix, windows))]
mod admin_ports;
#[cfg(any(unix, windows))]
mod ai;
#[cfg(any(unix, windows))]
mod code_index_edit;
mod doors;
pub(crate) mod drain;
#[cfg(any(unix, windows))]
pub(crate) mod ending;
mod entry;
#[cfg(unix)]
mod fd_limit;
#[cfg(any(unix, windows))]
mod hook_door;
#[cfg(any(unix, windows))]
mod mcp_runtime;
pub mod native_reload;
#[cfg(any(unix, windows))]
mod native_templates;
#[cfg(any(unix, windows))]
mod owned;
#[cfg(any(unix, windows))]
mod routed;
#[cfg(unix)]
mod service_recovery;
mod speech;
#[cfg(any(unix, windows))]
mod start;

#[cfg(test)]
mod tests;

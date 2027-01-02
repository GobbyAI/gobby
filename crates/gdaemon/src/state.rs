//! Single owner of the machine PID claim and runtime startup.
//!
//! Standalone and hub runtimes take a lease and backend lifecycle. A node takes
//! only the PID claim and NodeServices, without a native runtime or database.

use crate::{
    front_door::relay::HubRelay,
    lease::{ActiveDaemonLease, LeaseLifetime, LeaseState, NamedLock},
    lifecycle::{
        backend::{BackendConfig, BackendStatus, BackendSupervisor, SupervisorExit},
        pid_file::PidFileClaim,
        stop::budget::{T4_SERVICES, TEARDOWN},
        worker_handshake::{RUNNER_DEFAULT, RunnerMode},
    },
    startup::{StartForm, gate::PgStartGate, progress::StartupProgress},
    websocket::transport::NativeWs,
};
use anyhow::{Context, Result};
#[cfg(unix)]
use gobby_core::bootstrap::RouteBackend;
use gobby_core::bootstrap::{HubDatabaseBootstrap, RunMode};
use gobby_core::family::StartupRecorder;
use gobby_core::postgres_pool::Pool;
use gobby_terminals::write_api::{Route, TokenSlot};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

/// The adopted claim when one was handed over, else a direct claim of `home`'s `gobby.pid`.
/// A refused adoption never reaches here, so no refusal falls back to a direct claim.
fn held_or_direct(home: &Path, claim: Option<PidFileClaim>) -> Result<Option<PidFileClaim>> {
    #[cfg(windows)]
    let _ = home;
    match claim {
        Some(claim) => Ok(Some(claim)),
        #[cfg(unix)]
        None => Ok(crate::lifecycle::pid_file::claim_from_environment(
            &home.join("gobby.pid"),
        )?),
        #[cfg(windows)]
        None => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Windows daemon startup requires an existing PID claim",
        )
        .into()),
    }
}

/// Only a Rust-managed worker has a local admission generation.
pub(crate) fn worker_admission(
    form: crate::startup::StartForm,
    mode: RunnerMode,
) -> Option<(
    crate::front_door::worker_admission::AdmissionWriter,
    crate::front_door::worker_admission::AdmissionHandle,
)> {
    (form == crate::startup::StartForm::Worker && mode == RunnerMode::Rust)
        .then(crate::front_door::worker_admission::AdmissionWriter::new)
}

/// Enrollment and hub destination for a node's front door.
pub struct NodeServices {
    pub bootstrap_path: PathBuf,
    pub relay: HubRelay,
    /// Whether attachment requests take the Projects family's relay, read once at start.
    pub serves_attachments: bool,
    pub serves_chat_history: bool,
    pub hook_ledger: crate::nodes::hooks::ledger::Ledger,
    pub agents: Arc<crate::nodes::agents::NodeAgents>,
    /// Command launches read this. Its installation is verified once at startup, so a node
    /// without SRT still starts and refuses managed spawns.
    pub launch: Arc<crate::nodes::agents::launch::LaunchContext>,
}

impl NodeServices {
    pub fn prepare(
        bootstrap: &HubDatabaseBootstrap,
        path: &Path,
        home: &Path,
    ) -> Result<Option<(Arc<Self>, PidFileClaim)>> {
        Self::prepare_claimed(bootstrap, path, home, None)
    }

    /// [`Self::prepare`] holding `claim`, an adopted inherited claim, or claiming directly
    /// when it is `None`.
    pub fn prepare_claimed(
        bootstrap: &HubDatabaseBootstrap,
        path: &Path,
        home: &Path,
        claim: Option<PidFileClaim>,
    ) -> Result<Option<(Arc<Self>, PidFileClaim)>> {
        bootstrap.api_key.as_ref().with_context(|| {
            format!(
                "node bootstrap {} has no api_key; run `gobby node enroll` to enroll",
                path.display()
            )
        })?;
        let hub_daemon_url = bootstrap
            .hub_daemon_url
            .as_ref()
            .context("node bootstrap requires hub_daemon_url")?;
        let pem = if hub_daemon_url.starts_with("https://") {
            let cert = bootstrap.hub_cert.as_ref().with_context(|| {
                format!(
                    "node bootstrap {} has no hub_cert for an https hub; \
                     run `gobby node enroll` again",
                    path.display()
                )
            })?;
            Some(
                std::fs::read(cert)
                    .with_context(|| format!("cannot read pinned hub certificate {cert}"))?,
            )
        } else {
            None
        };
        let relay = HubRelay::new(hub_daemon_url, pem.as_deref())?.with_history_bootstrap(path);
        let Some(claim) = held_or_direct(home, claim)? else {
            return Ok(None);
        };
        let installation =
            match crate::nodes::agents::sandbox::runtime::verify_srt_installation(home) {
                Ok(installation) => installation,
                Err(error) => {
                    tracing::warn!(
                        target: "gobby.daemon",
                        "gdaemon node: SRT install unverified, managed spawns refused: {error}"
                    );
                    // An empty root is the unverified sentinel; spawn refuses it.
                    crate::nodes::agents::sandbox::runtime::SrtInstallation {
                        root: PathBuf::new(),
                        node: PathBuf::new(),
                        runner: PathBuf::new(),
                    }
                }
            };
        let launch = crate::nodes::agents::launch::LaunchContext {
            installation,
            front_door_url: gobby_core::daemon_url::daemon_url_at(path)?,
            home: std::env::var_os("HOME")
                .map(PathBuf::from)
                .context("HOME is not set")?,
            path_env: std::env::var("PATH").unwrap_or_default(),
            ambient: std::env::vars_os()
                .filter_map(|(key, value)| {
                    Some((key.into_string().ok()?, value.into_string().ok()?))
                })
                .collect(),
            cache_env: Default::default(),
            daemon_port: bootstrap.daemon_port,
            websocket_port: bootstrap.websocket_port,
            platform: match std::env::consts::OS {
                "macos" => "darwin".to_owned(),
                other => other.to_owned(),
            },
        };
        let node = Arc::new(Self {
            bootstrap_path: path.to_owned(),
            relay,
            serves_attachments: crate::front_door::files_owner::serves_attachments(
                &bootstrap.front_door.routes,
            ),
            serves_chat_history: matches!(
                bootstrap.front_door.routes.get("chat"),
                Some(gobby_core::bootstrap::RouteBackend::Native)
            ),
            hook_ledger: crate::nodes::hooks::ledger::Ledger::new(home.join("hooks/inbox")),
            agents: Arc::new(crate::nodes::agents::NodeAgents::open(home)?),
            launch: Arc::new(launch),
        });
        // Agent background work reaches the relay through this weak back-reference.
        node.agents
            .services
            .set(Arc::downgrade(&node))
            .map_err(|_| anyhow::anyhow!("node agents already have services"))?;
        Ok(Some((node, claim)))
    }
}

/// The HTTP layer sees a projection, while the supervisor owns the PID claim.
pub struct RuntimeState {
    pub mode: RunMode,
    pub lease: Option<Arc<NamedLock<ActiveDaemonLease>>>,
    pub lease_state: Option<watch::Receiver<LeaseState>>,
    pub backend: watch::Receiver<BackendStatus>,
    /// The supervisor's current wait reason (a lease-lock holder or the backend's exit).
    pub backend_wait: watch::Receiver<Option<String>>,
    /// The supervisor's write token slot, which native WebSocket binds present.
    pub write_token: TokenSlot,
    /// The terminal write route's services, published while the native runtime runs.
    pub terminal_route: TerminalRouteSlot,
}

/// Holds the terminal route when this runtime owns a native terminal backend.
pub type TerminalRouteSlot = Arc<RwLock<Option<Arc<Route>>>>;

impl RuntimeState {
    pub fn prepare(
        bootstrap: &HubDatabaseBootstrap,
        home: &Path,
        secret: &str,
        pool: Option<Arc<Pool>>,
    ) -> Result<Option<(Arc<Self>, BackendSupervisor)>> {
        Self::prepare_with_runner(bootstrap, home, secret, pool, RUNNER_DEFAULT)
    }

    /// [`Self::prepare`] with a backend supervisor that serves `runner`.
    pub fn prepare_with_runner(
        bootstrap: &HubDatabaseBootstrap,
        home: &Path,
        secret: &str,
        pool: Option<Arc<Pool>>,
        runner: RunnerMode,
    ) -> Result<Option<(Arc<Self>, BackendSupervisor)>> {
        Self::prepare_claimed(bootstrap, home, secret, pool, runner, false, None)
    }

    /// [`Self::prepare_with_runner`] holding `claim`, an adopted inherited claim, or claiming
    /// directly when it is `None`.
    pub fn prepare_claimed(
        bootstrap: &HubDatabaseBootstrap,
        home: &Path,
        secret: &str,
        pool: Option<Arc<Pool>>,
        runner: RunnerMode,
        native_external_mcp: bool,
        claim: Option<PidFileClaim>,
    ) -> Result<Option<(Arc<Self>, BackendSupervisor)>> {
        if bootstrap.mode == RunMode::Node {
            anyhow::bail!(
                "a node takes no native runtime; NodeServices::prepare claims its PID file"
            );
        }
        let Some(claim) = held_or_direct(home, claim)? else {
            return Ok(None);
        };
        let pool = pool.context("native runtime ownership requires bootstrap database_url")?;
        let machine = gobby_core::machine::read_machine_id_from_home(home)?;
        let token = gobby_core::grant::deployment_token(home);
        // The serve pool writes only inside a lifetime admitted on the lease: until then, and
        // between lifetimes, its guarded transactions are refused before any checkout.
        pool.revoke_fence();
        let lease = ActiveDaemonLease::new(pool, &machine, &token, bootstrap.mode)?
            .with_heartbeat_timeout(bootstrap.lease_heartbeat_timeout);
        let lease_state = Some(lease.subscribe());
        let lease = Some(Arc::new(NamedLock::new(lease)));
        #[cfg(unix)]
        let config = {
            let mut config = BackendConfig::from_environment(home)?;
            config.front_door_secret = Some(secret.to_owned());
            // The route serve.rs latched from this bootstrap; the backend refuses a
            // bootstrap that names another route as restart-required.
            let route = match crate::front_door::routes::terminal_host_route(
                &bootstrap.front_door.routes,
            ) {
                RouteBackend::Proxy => "proxy",
                RouteBackend::Native => "native",
                RouteBackend::Compare => "compare",
            };
            config
                .environment
                .insert("GOBBY_TERMINAL_ROUTE".into(), route.into());
            config.environment.insert(
                "GOBBY_NATIVE_EXTERNAL_MCP".into(),
                if native_external_mcp { "1" } else { "0" }.into(),
            );
            if native_external_mcp {
                config
                    .environment
                    .insert("GOBBY_MCP_INVENTORY_ORDER".into(), "1".into());
            }
            config
        };
        #[cfg(windows)]
        let config = BackendConfig::native(home);
        #[cfg(windows)]
        let _ = (secret, native_external_mcp);
        let write_token = config.write_token.clone();
        let mut supervisor = BackendSupervisor::with_runner(lease.clone(), claim, config, runner);
        // The Rust runner fences its predecessors on the held lease; Python's worker runs its
        // own gate. A hub or standalone runtime always has a lease here.
        if runner == RunnerMode::Rust && lease.is_some() {
            // The fence key and hub prefix derive from Python's deployment token, byte for byte.
            supervisor = supervisor.with_gate(Arc::new(PgStartGate {
                token: gobby_core::deployment::deployment_token(home),
            }));
        }
        let state = Arc::new(Self {
            mode: bootstrap.mode,
            lease,
            lease_state,
            backend: supervisor.subscribe(),
            backend_wait: supervisor.subscribe_wait(),
            write_token,
            terminal_route: Default::default(),
        });
        Ok(Some((state, supervisor)))
    }

    /// Runs lease lifetimes until shutdown or an exit that ends the process. The last one's
    /// families deactivate before `native_ws` shuts down, and its other services stop after.
    #[allow(clippy::too_many_arguments, reason = "the owner's whole start")]
    pub async fn run(
        &self,
        mut supervisor: BackendSupervisor,
        mut shutdown: watch::Receiver<bool>,
        bootstrap: HubDatabaseBootstrap,
        terminals: gobby_terminals::family::RouteLatch,
        home: std::path::PathBuf,
        (families, native_routes): (
            crate::family_start::ProcessFamilies,
            crate::nodes::NativeRoutes,
        ),
        native_ws: Option<NativeWs>,
    ) -> Result<()> {
        // The lifetime the next acquisition ends. A guard dropped any other way is abandoned
        // and keeps every other acquisition refused for the rest of the process.
        let mut previous: Option<LeaseLifetime> = None;
        if let Some(lease) = &self.lease {
            let mut guard = lease.lock_as("install lease recovery").await;
            supervisor.configure_epoch_retirement(&mut guard);
        }
        // Armed per admitted lifetime; prepare revoked it, since a lease runtime holds it.
        let serve_pool = self.lease.as_ref().and(families.ctx.serve_pool());
        if let Some(runtime) = families
            .ctx
            .extension::<gobby_chat::ws_heartbeat::ChatRuntime>()
        {
            supervisor.bind_chat(runtime, serve_pool.clone());
        }
        if let Some(runtime) = families
            .ctx
            .extension::<crate::pipeline_host::PipelineRuntime>()
        {
            supervisor.bind_pipeline(Arc::clone(&runtime.control));
        }
        #[cfg(unix)]
        let spawn_binding = families
            .ctx
            .extension::<crate::agent_spawn::production::Binding>();
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            let lifetime = match &self.lease {
                None => None,
                Some(lease) => {
                    let begun = lease
                        .lock_as("startup lease acquisition")
                        .await
                        .begin_lifetime(previous.take())
                        .await;
                    match begun {
                        Ok(Some(lifetime)) => Some(lifetime),
                        other => {
                            if let Err(error) = other {
                                tracing::warn!(
                                    target: "gobby.daemon",
                                    "gdaemon lease acquisition: {error:#}"
                                );
                            }
                            tokio::select! {
                                changed = shutdown.changed() => {
                                    if changed.is_err() {
                                        return Ok(());
                                    }
                                }
                                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                            }
                            continue;
                        }
                    }
                }
            };
            // The lease's services start inside the lifetime, under the fence it admitted with.
            let workerless_progress = families
                .ctx
                .extension::<StartForm>()
                .filter(|form| **form == StartForm::NoWorker)
                .and_then(|_| families.ctx.extension::<StartupProgress>());
            let mut services = None;
            let owners = supervisor.owner_snapshot();
            let outcome = supervisor
                .run_admitting(shutdown.clone(), async |fence| {
                    if let (Some(pool), Some(fence)) = (&serve_pool, &fence) {
                        pool.rebind_fence(fence.clone());
                    }
                    #[cfg(unix)]
                    let spawn_fence = fence.clone();
                    let started = crate::state_services::ActiveServices::start(
                        &bootstrap,
                        &terminals,
                        &home,
                        self.write_token.clone(),
                        (&families, owners.as_deref()),
                        &native_routes,
                        fence,
                    )
                    .await
                    .inspect_err(|_| {
                        if let Some(progress) = &workerless_progress {
                            report_workerless_admission(progress, false);
                        }
                    })?;
                    *self
                        .terminal_route
                        .write()
                        .unwrap_or_else(PoisonError::into_inner) = started.route();
                    #[cfg(unix)]
                    if let (Some(binding), Some(pool), Some(fence)) =
                        (&spawn_binding, &serve_pool, spawn_fence)
                    {
                        binding
                            .start(
                                &families.ctx,
                                pool,
                                &native_routes,
                                &bootstrap,
                                &home,
                                fence,
                            )
                            .await;
                    }
                    services = Some(started);
                    if let Some(progress) = &workerless_progress {
                        report_workerless_admission(progress, true);
                    }
                    Ok(())
                })
                .await;
            #[cfg(unix)]
            if let Some(binding) = &spawn_binding {
                binding.stop().await;
            }
            if !matches!(outcome, Ok(SupervisorExit::RestartTerminals))
                && let Some(lifetime) = &lifetime
            {
                lifetime.lose();
            }
            let drain = outcome
                .as_ref()
                .is_ok_and(|outcome| outcome.drains_terminals());
            *self
                .terminal_route
                .write()
                .unwrap_or_else(PoisonError::into_inner) = None;
            // Only a lifetime that ends the process ends the sockets; any other keeps them open.
            let ending = *shutdown.borrow()
                || matches!(
                    outcome,
                    Err(_) | Ok(SupervisorExit::Stopped | SupervisorExit::StopTerminals)
                );
            let native_ws = native_ws.as_ref().filter(|_| ending);
            let stop = supervisor.stop_control();
            let uncommitted_end =
                (ending && stop.socket_cut().is_none()).then(|| Instant::now() + TEARDOWN);
            // The ends still need the services and the fence.
            if ending {
                stop.settle_ends(uncommitted_end.map(|end| end - T4_SERVICES))
                    .await;
            }
            let started = services.is_some();
            let stopped = crate::state_services::end_services(
                services,
                &supervisor,
                crate::comms_activation::lifetime::LeaseEnd::of(&outcome),
                drain,
                native_ws,
                uncommitted_end,
            )
            .await;
            if started && stopped.is_ok() {
                supervisor.teardown_phase("services_stopped");
            }
            // The listing needs the pool the revoke closes.
            #[cfg(unix)]
            {
                use crate::nodes::agents::sandbox::{MONITORS, MONITORS_END};
                let end = supervisor.teardown_end(MONITORS_END).or(uncommitted_end);
                let runs_listed = async {
                    let Some(pool) = &serve_pool else {
                        return false;
                    };
                    pool.read_snapshot(async |tx| {
                        tx.query(
                            "SELECT id FROM agent_runs WHERE status IN ('pending', 'running')",
                            &[],
                        )
                        .await
                    })
                    .await
                    .is_ok()
                };
                MONITORS
                    .end_at_stop(outcome.as_ref().ok().copied(), end, &home, runs_listed)
                    .await;
            }
            // Until the old epoch rotates, a write still bound to it would pass its check, so
            // the revoke precedes a failed stop's error too.
            if let Some(pool) = &serve_pool {
                pool.revoke_fence();
            }
            stopped?;
            match outcome? {
                SupervisorExit::Stopped | SupervisorExit::StopTerminals => return Ok(()),
                SupervisorExit::Refused => {
                    // Refusal is sticky and keeps the machine claim, but releases
                    // database ownership. Only a full process restart retries.
                    wait_for_shutdown(&mut shutdown).await;
                    return Ok(());
                }
                SupervisorExit::Standby
                | SupervisorExit::LeaseLost
                | SupervisorExit::RestartTerminals => previous = lifetime,
            }
        }
    }

    /// Holds a supervisor whose start was refused before any lease. Its caller published
    /// the sticky refusal before any listener served; this keeps the machine claim, starts
    /// no services, and returns at shutdown. Only a full process restart retries.
    pub async fn hold_refused(
        supervisor: BackendSupervisor,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        wait_for_shutdown(&mut shutdown).await;
        drop(supervisor);
        Ok(())
    }

    pub fn standby(&self) -> bool {
        if matches!(*self.backend.borrow(), BackendStatus::Refused { .. }) {
            return false;
        }
        match &self.lease_state {
            Some(state) => *state.borrow() != LeaseState::Active,
            None => false,
        }
    }
}

/// Returns once `shutdown` is true or its sender is gone.
async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            break;
        }
    }
}

fn report_workerless_admission(progress: &StartupProgress, admitted: bool) {
    if admitted {
        progress.finish();
    } else {
        progress.record_step("daemon", "runtime_services", "failed");
    }
}

#[cfg(test)]
mod tests {
    use super::{StartupProgress, report_workerless_admission};
    use serde_json::{Value, json};

    #[test]
    fn workerless_admission_failure_is_visible_without_marking_ready() {
        let progress = StartupProgress::new();
        report_workerless_admission(&progress, false);
        let row: Value = serde_json::from_slice(&progress.body()).expect("startup progress row");
        assert_eq!(row["done"], false);
        assert_eq!(
            row["errors"],
            json!([{"subsystem": "runtime_services", "error": "failed; see the daemon log"}])
        );
    }
}

//! Terminal authority and retention exist only while the native runtime is active.

#[cfg(all(test, unix))]
mod after_admission_tests;
mod teardown;
pub(crate) mod terminal_effects;
mod terminal_ws;

use crate::comms_activation::CommsActivation;
use crate::comms_activation::lifetime::{CommsLease, LeaseEnd};
use crate::family_start::{FAMILY_STOP_BUDGET, ProcessFamilies};
use crate::front_door::FrontDoorState;
use crate::lifecycle::backend::BackendSupervisor;
use crate::lifecycle::ownership::OwnerSnapshot;
use crate::lifecycle::stop::budget::T4_SERVICES;
use crate::native_pools::{ActiveLeasePool, ActiveLeasePoolBinding};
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
use gobby_terminals::family::{RouteLatch, SupervisorMode, TerminalFamily};
use gobby_terminals::host::HostOptions;
use gobby_terminals::write_api::{Route, TokenSlot};
use gobby_terminals::ws::{HostAttach, TerminalHandle};
use std::{future::Future, path::Path, sync::Arc, time::Duration};
use teardown::TeardownWait;
use terminal_ws::{bind_terminal_ws, serves_terminal_ws};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

#[cfg(unix)]
mod composer;
#[cfg(unix)]
mod host_health;
#[cfg(unix)]
mod host_owner;

pub(crate) struct ActiveServices {
    retention_stop: watch::Sender<bool>,
    retention: Option<JoinHandle<()>>,
    liveness: Option<crate::session_liveness::Lease>,
    bm25_repair: Option<JoinHandle<()>>,
    config_publication: Option<crate::active_config::PublishingTask>,
    /// The native communications owner's work under this lease, when this daemon owns it.
    comms: Option<CommsLease>,
    terminals: Option<TerminalFamily>,
    #[cfg(unix)]
    composer: Option<composer::ComposerOwner>,
    #[cfg(unix)]
    host_owner: Option<host_owner::HostOwner>,
    terminal_ws: Option<Arc<TerminalHandle>>,
    active_pool_binding: Option<ActiveLeasePoolBinding>,
    /// The families this lease activated, deactivated at stop.
    activated: Vec<ActivationEntry<FrontDoorState>>,
}

impl ActiveServices {
    /// The write route, present while these services own the terminals.
    pub(crate) fn route(&self) -> Option<Arc<Route>> {
        self.terminals.as_ref().and_then(TerminalFamily::route)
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
            config_publication: None,
            comms: None,
            terminals: None,
            #[cfg(unix)]
            composer: None,
            #[cfg(unix)]
            host_owner: None,
            terminal_ws: None,
            active_pool_binding: None,
            activated: Vec::new(),
        };
        let terminal_ws = serves_terminal_ws(families, mode);
        let mut host = None;
        #[cfg(unix)]
        let mut owned_options = None;
        let mut active_pool = None;
        let mut terminal_turn_authority = None;
        if let Some(url) = &bootstrap.database_url {
            let machine = gobby_core::machine::read_machine_id_from_home(home)?;
            let pools = crate::native_pools::build_set(
                url,
                mode == SupervisorMode::Owner,
                fence.as_ref(),
                crate::native_pools::control_pool_caps(families.ctx.budget()),
                families.ctx.serve_pool().as_ref(),
            )?;
            let active = pools.active;
            if fence.is_some()
                && let Some(workerless) =
                    families.ctx.extension::<crate::active_config::Workerless>()
            {
                services.config_publication = Some(
                    workerless
                        .start(Arc::clone(&active), home, &families.ctx)
                        .await?,
                );
            }
            if let (Some(writes), Some(authority)) =
                (pools.terminal_writes, pools.terminal_authority)
                && let Some(started) = start_terminal_host(
                    terminals,
                    &active,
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
                    owned_options = Some(started.options);
                }
            }
            if terminal_ws {
                host = HostOptions::from_pool(&active, home, machine.clone())
                    .await?
                    .map(HostAttach::new);
            }
            #[cfg(unix)]
            if let Some(supervisor) = services
                .terminals
                .as_ref()
                .and_then(TerminalFamily::supervisor)
                && let Some(options) = &owned_options
            {
                let streams = services
                    .composer
                    .as_mut()
                    .and_then(|owner| owner.streams.take());
                services.host_owner = Some(host_owner::HostOwner::start(
                    &families.ctx,
                    &active,
                    supervisor,
                    options,
                    fence.clone().zip(streams),
                )?);
            }
            let machine_id = uuid::Uuid::parse_str(&machine)?;
            if terminal_ws && fence.is_some() {
                terminal_turn_authority = Some((Arc::clone(&active), machine_id));
            }
            active_pool = Some(Arc::clone(&active));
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
            services.terminal_ws =
                bind_terminal_ws(families, host, services.route(), terminal_turn_authority);
        }
        services.bm25_repair = crate::serve::bm25_startup::start(
            &families.ctx,
            bootstrap.database_url.as_deref(),
            fence.as_ref(),
        );
        services.comms = families
            .ctx
            .extension::<CommsActivation>()
            .zip(fence.clone())
            .map(|(activation, fence)| CommsLease::start(activation, fence));
        run_after_admission(&families.ctx, fence).await;
        if let (Some(slot), Some(pool)) = (families.ctx.extension::<ActiveLeasePool>(), active_pool)
        {
            services.active_pool_binding = Some(slot.bind(pool));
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
        drop(self.active_pool_binding.take());
        #[cfg(unix)]
        drop(self.host_owner.take());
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
        let config_publication = match self.config_publication.take() {
            Some(task) => family_wait
                .run(task.stop())
                .await
                .map_or_else(|| left("the active configuration publisher"), Ok),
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
        config_publication?;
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

/// Ends a lifetime's services, None when it started none. The communications owner ends first,
/// as `lease` says, by the same cut as the sockets. `native_ws` is given when the process
/// ends with the lifetime: its sockets shut down once the families have deactivated. Under a
/// committed stop that step is cut [`T4_SERVICES`] before the stop's end, so the terminal host
/// and retention keep their whole allocation after it.
/// For an uncommitted exit, all stages share the deadline set when the process began ending.
/// A later commit can shorten the relevant deadline during any wait.
pub(crate) async fn end_services(
    mut services: Option<ActiveServices>,
    supervisor: &BackendSupervisor,
    lease: LeaseEnd,
    drain: bool,
    native_ws: Option<&NativeWs>,
    uncommitted_end: Option<Instant>,
) -> Result<()> {
    let stop = supervisor.stop_control();
    // The sockets still carry its last events, and its time is not the services' T4.
    if let Some(comms) = services.as_mut().and_then(|services| services.comms.take()) {
        let wait = TeardownWait::ending(&stop, stop.socket_cut(), uncommitted_end, T4_SERVICES);
        if wait.run(comms.end(lease, wait.end())).await.is_none() {
            left("the communications owner")?;
        }
    }
    if let Some(native_ws) = native_ws {
        native_ws.begin_shutdown();
    }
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
    family: TerminalFamily,
    #[cfg(unix)]
    composer: composer::ComposerOwner,
    #[cfg(unix)]
    options: HostOptions,
}

async fn start_terminal_host(
    terminals: &RouteLatch,
    active: &Pool,
    home: &Path,
    (machine, native_routes): (&str, &NativeRoutes),
    (writes, authority): (Arc<Pool>, Arc<Pool>),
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
    let family = TerminalFamily::new(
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
        writes,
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
        #[cfg(unix)]
        options,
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
pub(crate) mod tests;

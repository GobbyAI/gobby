//! Lease work under the Rust runner: the periodic driver started once per lease, the exchange
//! driver created at each generation's `Ready` arm and the current-client watch it publishes,
//! the Retire channel the supervise loop acts on, and the drain and lease-loss ends of both
//! drivers.
//!
//! This lives apart from `backend.rs` to keep that file under the 1,000-line ceiling.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Result;
use gobby_core::bootstrap::{RouteBackend, RunMode, read_hub_database_bootstrap_file};
use gobby_core::family::lifecycle::ActivationEntry;
use tokio::sync::{mpsc, watch};

use super::{BackendSupervisor, SupervisorExit};
use crate::lifecycle::worker_channel::WorkerAttachment;
use crate::lifecycle::worker_exchange::{ExchangeClient, ExchangeDriver, Retire, retire_applies};
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::periodic::natives::{NATIVE_STEPS, NativeEntry};
use crate::periodic::{
    self, AdmissionDeps, Attachment, DriverHandle, Registry, agent_monitor, steps,
};
use crate::serve::ServingRegistration;

/// The daemon's bootstrap file under its home.
const BOOTSTRAP_FILE: &str = "bootstrap.yaml";

type BuildRegistry = Arc<dyn Fn() -> Arc<Registry> + Send + Sync>;

/// How each lease gets its registry and admission inputs.
enum LeaseSource {
    /// The loop-list table with the native steps bound over the daemon's database URL, and the
    /// hub flag, both read from the bootstrap file under the supervisor's home.
    Daemon,
    /// A caller's builder and admission inputs.
    Given {
        build: BuildRegistry,
        deps: AdmissionDeps,
    },
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The supervisor's lease work. Its methods take `&self`, so its state sits behind interior
/// mutability; no lock is held across an await.
pub(super) struct LeaseWork {
    source: LeaseSource,
    /// The current generation's exchange client.
    exchange: watch::Sender<Option<ExchangeClient>>,
    /// Every exchange's Retire goes here, as does any other holder's, for the supervise loop.
    retire: mpsc::UnboundedSender<Retire>,
    /// The supervise loop's end of `retire`.
    pub(super) retires: tokio::sync::Mutex<mpsc::UnboundedReceiver<Retire>>,
    /// This lease's periodic driver, in Rust mode between the lease work's start and end.
    driver: Mutex<Option<DriverHandle>>,
    /// The attached generation's exchange driver.
    attached: Mutex<Option<ExchangeDriver>>,
    /// The families this process runs Native; only their family-gated natives bind.
    native_families: BTreeSet<&'static str>,
    embedding_serving: Option<ServingRegistration>,
}

impl LeaseWork {
    pub(super) fn new() -> Self {
        let (retire, retires) = mpsc::unbounded_channel();
        Self {
            source: LeaseSource::Daemon,
            exchange: watch::channel(None).0,
            retire,
            retires: tokio::sync::Mutex::new(retires),
            driver: Mutex::new(None),
            attached: Mutex::new(None),
            native_families: BTreeSet::new(),
            embedding_serving: None,
        }
    }
}

/// The daemon's lease: the loop-list table with each native step built over the database URL
/// in `home`'s bootstrap file, and whether the bootstrap mode is a hub (anything but a node).
/// A missing bootstrap is the default mode, a hub, with the native steps unbound. A bootstrap
/// that does not read or parse fails closed: no native step is bound and the lease is not a
/// hub, so no hub-only group is admitted.
fn daemon_lease(
    home: &Path,
    native_families: &BTreeSet<&'static str>,
) -> (Arc<Registry>, AdmissionDeps) {
    daemon_lease_with_embedding(home, native_families, None)
}

fn daemon_lease_with_embedding(
    home: &Path,
    native_families: &BTreeSet<&'static str>,
    embedding: Option<&ServingRegistration>,
) -> (Arc<Registry>, AdmissionDeps) {
    let mut groups = steps::groups();
    if embedding.is_some() {
        groups.push(ServingRegistration::group());
    }
    let registry = Arc::new(Registry::new(groups));
    let bootstrap = match read_hub_database_bootstrap_file(&home.join(BOOTSTRAP_FILE)) {
        Ok(bootstrap) => bootstrap,
        Err(error) => {
            tracing::warn!(
                target: "gobby.lifecycle",
                "periodic natives unbound and no hub-only group admitted: the bootstrap file \
                 did not read: {error:#}"
            );
            return (registry, AdmissionDeps { hub: false });
        }
    };
    let deps = AdmissionDeps {
        hub: bootstrap
            .as_ref()
            .is_none_or(|bootstrap| bootstrap.mode != RunMode::Node),
    };
    let Some(database_url) = bootstrap.and_then(|bootstrap| bootstrap.database_url) else {
        tracing::warn!(
            target: "gobby.lifecycle",
            "periodic natives unbound: the bootstrap file names no database_url"
        );
        return (registry, deps);
    };
    bind_natives(
        &registry,
        NATIVE_STEPS,
        &database_url,
        native_families,
        deps.hub,
    );
    if deps.hub
        && let Some(embedding) = embedding
        && let Err(error) = embedding.bind(&registry)
    {
        tracing::warn!(target: "gobby.lifecycle", ?error, "embedding serving native unbound");
    }
    (registry, deps)
}

/// Binds each entry's step over `database_url`. An entry gated on a family binds only when
/// that family is in `native_families`, the families this process runs Native; under Proxy or
/// Compare it stays unbound, so admission leaves its step in the Python segment. A hub-only
/// entry binds only when `hub` is set; on a node it stays with the worker the same way.
fn bind_natives(
    registry: &Registry,
    entries: &[NativeEntry],
    database_url: &str,
    native_families: &BTreeSet<&'static str>,
    hub: bool,
) {
    for entry in entries {
        if entry.hub_only && !hub {
            tracing::info!(
                target: "gobby.lifecycle",
                "periodic native {} unbound: it is hub-only and this lease is a node",
                entry.step
            );
            continue;
        }
        if let Some(family) = entry.family
            && !native_families.contains(family)
        {
            tracing::info!(
                target: "gobby.lifecycle",
                "periodic native {} unbound: family {family} does not run Native, so the \
                 worker keeps the step",
                entry.step
            );
            continue;
        }
        let bound = (entry.construct)(database_url)
            .map_err(anyhow::Error::from)
            .and_then(|step| {
                registry
                    .bind_native(entry.step, step)
                    .map_err(|refused| anyhow::anyhow!("{refused:?}"))
            });
        if let Err(error) = bound {
            tracing::warn!(
                target: "gobby.lifecycle",
                "periodic native {} unbound: {error:#}",
                entry.step
            );
        }
    }
}

/// The families `activation` resolves to Native, whose family-gated periodic natives bind.
fn native_families<S>(activation: &[ActivationEntry<S>]) -> BTreeSet<&'static str> {
    activation
        .iter()
        .filter(|entry| entry.backend == RouteBackend::Native)
        .map(|entry| entry.family.name())
        .collect()
}

impl BackendSupervisor {
    pub(crate) fn with_embedding_serving(mut self, embedding: ServingRegistration) -> Self {
        self.lease_work.embedding_serving = Some(embedding);
        self
    }

    /// Binds each lease's family-gated periodic natives for the families `activation`
    /// resolves to Native. Without it, or for a family under Proxy or Compare, such a step
    /// stays unbound and the worker keeps running it.
    pub fn with_native_families<S>(mut self, activation: &[ActivationEntry<S>]) -> Self {
        self.lease_work.native_families = native_families(activation);
        self
    }

    /// Builds each lease's periodic registry with `build`, in place of the loop-list table
    /// and the native steps bound over the daemon's database URL, and admits each generation
    /// with `deps`.
    pub fn with_periodic(
        mut self,
        build: impl Fn() -> Arc<Registry> + Send + Sync + 'static,
        deps: AdmissionDeps,
    ) -> Self {
        self.lease_work.source = LeaseSource::Given {
            build: Arc::new(build),
            deps,
        };
        self
    }

    /// Starts this lease's work. In Rust mode it builds the lease's registry, binds its native
    /// steps and starts the periodic driver; in Python mode it does nothing. Called once per
    /// lifetime, under the lease guard right after the entry heartbeat, or directly when there
    /// is no lease.
    ///
    /// It takes `&self`, not `&mut self`: at its call site the lease guard still borrows the
    /// supervisor's lease, so a mutable borrow of the whole supervisor cannot be taken there.
    /// The lease work keeps its state behind interior mutability instead.
    pub fn start_lease_work(&self) -> Result<()> {
        if self.mode != RunnerMode::Rust {
            return Ok(());
        }
        let (registry, deps) = match &self.lease_work.source {
            LeaseSource::Daemon => match &self.lease_work.embedding_serving {
                Some(embedding) => daemon_lease_with_embedding(
                    &self.config.home,
                    &self.lease_work.native_families,
                    Some(embedding),
                ),
                None => daemon_lease(&self.config.home, &self.lease_work.native_families),
            },
            LeaseSource::Given { build, deps } => (build(), *deps),
        };
        if let Some(recovery) = &self.recovery {
            agent_monitor::bind(&registry, recovery)?;
            recovery.monitor_readiness.set_registry(&registry);
        }
        let started = periodic::start(self.mode, registry, deps);
        // A driver a previous lifetime did not end stops as its command channel closes.
        drop(std::mem::replace(
            &mut *lock(&self.lease_work.driver),
            started,
        ));
        Ok(())
    }

    /// The `Ready` arm: moves the generation's link and session into a new exchange driver,
    /// publishes its client, and attaches the generation to the periodic driver with this
    /// spawn's succeeded recovery slots and the runs they held. A child that serves no worker attaches nothing.
    pub(super) fn attach_generation(&self, worker: Option<WorkerAttachment>) {
        let Some(WorkerAttachment { link, session, .. }) = worker else {
            return;
        };
        let generation = session.generation();
        let (exchange, client) =
            ExchangeDriver::spawn(link, session, self.lease_work.retire.clone());
        // A replaced generation's driver retires as it drops.
        drop(lock(&self.lease_work.attached).replace(exchange));
        self.lease_work.exchange.send_replace(Some(client.clone()));
        if let Some(driver) = lock(&self.lease_work.driver).as_ref() {
            let recovery = self.recovery_driver();
            let (succeeded, held) = recovery
                .map(|recovery| (recovery.succeeded(), recovery.held()))
                .unwrap_or_default();
            let attachment = Attachment {
                generation,
                port: Arc::new(client),
                succeeded,
                held,
            };
            if let Some((admission, round)) =
                recovery.and_then(|recovery| recovery.admission_for_round())
            {
                driver.attach_after_open(attachment, admission, round);
            } else {
                driver.attach(attachment);
            }
        }
    }

    /// Whether `retire` names the attached generation. Any other Retire is stale.
    pub(super) fn retire_is_current(&self, retire: Retire) -> bool {
        let attached = lock(&self.lease_work.attached)
            .as_ref()
            .map(ExchangeDriver::generation);
        retire_applies(retire, attached)
    }

    /// Sends a stopping worker no further frame: the attached exchange takes no new request
    /// and answers every unbegun one `Closed`, so the periodic groups and any admission still
    /// waiting end without writing. The link stays open, so the worker finishes its own stop.
    pub(super) fn stop_generation_frames(&self) {
        if let Some(exchange) = lock(&self.lease_work.attached).as_ref() {
            exchange.stop_admission();
        }
    }

    /// Ends the attached generation once its worker is gone or being replaced: the watch reads
    /// `None`, the periodic driver detaches it, and its exchange driver retires as it drops.
    pub(super) fn end_generation(&self) {
        let Some(exchange) = lock(&self.lease_work.attached).take() else {
            return;
        };
        self.lease_work.exchange.send_replace(None);
        if let Some(driver) = lock(&self.lease_work.driver).as_ref() {
            driver.detach(exchange.generation());
        }
        drop(exchange);
    }

    /// Ends this lease's work while the lease is still held (`exit` is None for an error). On
    /// a lost lease it retires the link and aborts both drivers, joined within 5 s; on any
    /// other end it drains and joins them within 35 s. The current-client watch reads `None`
    /// afterwards.
    ///
    /// It takes `&self`, not `&mut self`: it runs as `pulse.through(exit,
    /// self.end_lease_work(exit))`, so the lease keeps its heartbeat through the end, and the
    /// heartbeat pulse holds a shared borrow of the supervisor for that whole call.
    pub async fn end_lease_work(&self, exit: Option<SupervisorExit>) {
        let exchange = lock(&self.lease_work.attached).take();
        let driver = lock(&self.lease_work.driver).take();
        self.lease_work.exchange.send_replace(None);
        // The two ends run together, so the whole end keeps the one bound.
        if exit == Some(SupervisorExit::LeaseLost) {
            tokio::join!(
                async {
                    if let Some(exchange) = exchange {
                        exchange.lease_lost().await;
                    }
                },
                async {
                    if let Some(driver) = driver {
                        driver.lease_lost().await;
                    }
                },
            );
        } else {
            tokio::join!(
                async {
                    if let Some(exchange) = exchange {
                        exchange.drain().await;
                    }
                },
                async {
                    if let Some(driver) = driver {
                        driver.drain().await;
                    }
                },
            );
        }
    }

    /// The current generation's exchange client: `Some` from that generation's `Ready` arm,
    /// `None` after its Retire, after a lost lease and after the lease work ends.
    pub fn exchange_watch(&self) -> watch::Receiver<Option<ExchangeClient>> {
        self.lease_work.exchange.subscribe()
    }

    /// A sender into the supervise loop's Retire arm. A `Retire` sent here for the attached
    /// generation replaces its worker exactly as one its exchange sent; one naming any other
    /// generation is ignored.
    pub fn retire_sender(&self) -> mpsc::UnboundedSender<Retire> {
        self.lease_work.retire.clone()
    }
}

#[cfg(all(test, unix))]
#[path = "periodic_tests.rs"]
mod tests;

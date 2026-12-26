//! Lease work under the Rust runner: the periodic driver started once per lease, the exchange
//! driver created at each generation's `Ready` arm and the current-client watch it publishes,
//! the Retire channel the supervise loop acts on, and the drain and lease-loss ends of both
//! drivers.
//!
//! This lives apart from `backend.rs` to keep that file under the 1,000-line ceiling.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use anyhow::{Context, Result};
use gobby_core::bootstrap::{RouteBackend, RunMode, read_hub_database_bootstrap_file};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::recovery_step::RecoverySlot;
use gobby_core::write_fence::WriteFence;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant, timeout_at};
use uuid::Uuid;

use super::{BackendSupervisor, SupervisorExit};
use crate::cron_runtime::{CronBinding, CronLease, CronRuntime};
use crate::lifecycle::ownership::{OwnerKey, OwnerSelection};
use crate::lifecycle::stop::budget::{StopBudget, T1_JOBS, T2_LEASE, T3_GUARD, T4_SERVICES};
#[cfg(unix)]
use crate::lifecycle::worker_channel::WorkerAttachment;
#[cfg(unix)]
use crate::lifecycle::worker_exchange::retire_applies;
use crate::lifecycle::worker_exchange::{ExchangeClient, ExchangeDriver, Retire};
use crate::lifecycle::worker_handshake::RunnerMode;
#[cfg(unix)]
use crate::lifecycle::worker_ops::StopFlag;
use crate::lifecycle::worker_ops::{WorkerOpClient, WorkerOps};
#[cfg(unix)]
use crate::periodic::Attachment;
use crate::periodic::driver::{DRAIN_BOUND, LEASE_LOSS_BOUND, NATIVE_STOP_BOUND};
use crate::periodic::natives::{self, CohortPolicy, NativeContext, NativeEntry};
use crate::periodic::registry::CohortRefusal;
use crate::periodic::{
    self, AdmissionDeps, DriverHandle, GroupSpec, NativeStep, Registry, SegmentSpec, agent_monitor,
};
use crate::serve::ServingRegistration;

/// The daemon's bootstrap file under its home.
const BOOTSTRAP_FILE: &str = "bootstrap.yaml";

/// J13d's margin: the cut comes this long after a native step's stop bound, and this long
/// before the reap's latest end.
const CUT_MARGIN: Duration = Duration::from_millis(250);

/// T1's end for a stop's periodic cut whose cancellation deadline is `deadline`, read at `now`
/// (J18): 250 ms past the deadline, or past `now` when the cut came later, and no later than the
/// stop's teardown less T2, T3 and T4, so a late cut leaves the later phases their time. A join
/// the cap ends takes T1's fallback: the warn line, and the aborted tasks are left behind.
fn t1_join_end(budget: &StopBudget, deadline: Instant, now: Instant) -> Instant {
    (deadline.max(now) + T1_JOBS).min(budget.teardown - (T2_LEASE + T3_GUARD + T4_SERVICES))
}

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
    /// The current generation's lifecycle op client, published beside `exchange`.
    ops: watch::Sender<Option<WorkerOpClient>>,
    /// Every exchange's Retire goes here, as does any other holder's, for the supervise loop.
    retire: mpsc::UnboundedSender<Retire>,
    /// The supervise loop's end of `retire`.
    pub(super) retires: tokio::sync::Mutex<mpsc::UnboundedReceiver<Retire>>,
    /// This lease's periodic driver, in Rust mode between the lease work's start and end.
    driver: Mutex<Option<DriverHandle>>,
    /// A stop's periodic cut: the driver's drain task, and T1's end for its join
    /// ([`t1_join_end`]).
    cut: Mutex<Option<(JoinHandle<()>, Instant)>>,
    /// The last cut's T1 join end, kept after the join takes `cut`, so a test asserts the
    /// deadline the cut chose.
    #[cfg(test)]
    cut_join_end: Mutex<Option<Instant>>,
    /// The attached generation's exchange driver.
    attached: Mutex<Option<ExchangeDriver>>,
    cron_source: Option<(Uuid, Arc<CronBinding>)>,
    /// Retain the previous owner so lease reacquisition inherits its drain fence.
    cron_lease: Mutex<Option<Arc<CronLease>>>,
    /// The families this process runs Native; only their family-gated natives bind.
    native_families: BTreeSet<&'static str>,
    /// The process's family context, which every native constructor receives.
    family: Option<FamilyContext>,
    embedding_serving: Option<ServingRegistration>,
}

impl LeaseWork {
    pub(super) fn new() -> Self {
        let (retire, retires) = mpsc::unbounded_channel();
        Self {
            source: LeaseSource::Daemon,
            exchange: watch::channel(None).0,
            ops: watch::channel(None).0,
            retire,
            retires: tokio::sync::Mutex::new(retires),
            driver: Mutex::new(None),
            cut: Mutex::new(None),
            #[cfg(test)]
            cut_join_end: Mutex::new(None),
            attached: Mutex::new(None),
            cron_source: None,
            cron_lease: Mutex::new(None),
            native_families: BTreeSet::new(),
            family: None,
            embedding_serving: None,
        }
    }
}

/// The daemon's lease: the loop-list table with each of `entries` built over the database URL
/// in `home`'s bootstrap file, over `home` and over the lease lifetime's write fence, and
/// whether the bootstrap mode is a hub (anything but a node). A missing bootstrap is the default mode, a hub, with the native steps unbound. A
/// bootstrap that does not read or parse fails closed: no native step is bound and the lease is
/// not a hub, so no hub-only group is admitted.
fn daemon_lease(
    home: &Path,
    entries: &[NativeEntry],
    native_families: &BTreeSet<&'static str>,
    fence: Option<&WriteFence>,
    family: Option<&FamilyContext>,
    native_cron: bool,
    embedding: Option<&ServingRegistration>,
) -> (Arc<Registry>, AdmissionDeps) {
    let groups = |native_cron| {
        let mut groups = CronRuntime::group_specs(native_cron);
        if embedding.is_some() && fence.is_some() {
            groups.push(ServingRegistration::group());
        }
        groups
    };
    let bootstrap = match read_hub_database_bootstrap_file(&home.join(BOOTSTRAP_FILE)) {
        Ok(bootstrap) => bootstrap,
        Err(error) => {
            tracing::warn!(
                target: "gobby.lifecycle",
                "periodic natives unbound and no hub-only group admitted: the bootstrap file \
                 did not read: {error:#}"
            );
            return (
                Arc::new(Registry::new(groups(false))),
                AdmissionDeps { hub: false },
            );
        }
    };
    let deps = AdmissionDeps {
        hub: bootstrap
            .as_ref()
            .is_none_or(|bootstrap| bootstrap.mode != RunMode::Node),
    };
    let registry = Registry::new(groups(native_cron && deps.hub));
    let registry = Arc::new(match family {
        Some(family) => {
            let config = family.subscribe_config();
            registry.with_attempt_capture(move || crate::periodic::registry::AttemptContext {
                epoch: config.borrow().clone(),
                utc_anchor: SystemTime::now(),
            })
        }
        None => registry,
    });
    let Some(database_url) = bootstrap.and_then(|bootstrap| bootstrap.database_url) else {
        tracing::warn!(
            target: "gobby.lifecycle",
            "periodic natives unbound: the bootstrap file names no database_url"
        );
        return (registry, deps);
    };
    bind_natives(
        &registry,
        entries,
        &NativeContext {
            database_url: &database_url,
            home,
            fence,
            family,
            native_families: Some(native_families),
            clock: Some(SystemTime::now),
        },
        native_families,
        deps.hub,
    );
    if deps.hub
        && let Some(embedding) = embedding
        && let Some(fence) = fence
        && let Err(error) = embedding.bind(&registry, fence)
    {
        tracing::warn!(target: "gobby.lifecycle", ?error, "embedding serving native unbound");
    }
    (registry, deps)
}

/// Binds each entry's step, built from `context`. An entry gated on a family binds only when
/// that family is in `native_families`, the families this process runs Native; under Proxy or
/// Compare it stays unbound, so admission leaves its step in the Python segment. A hub-only
/// entry binds only when `hub` is set; on a node it stays with the worker the same way.
/// A staged cohort binds whole or not at all: its members are planned from the declared
/// table before anything binds, and it binds after every independent entry, in one registry
/// lock, only when its registration is valid and every wanted member is eligible and
/// constructed.
fn bind_natives(
    registry: &Registry,
    entries: &[NativeEntry],
    context: &NativeContext<'_>,
    native_families: &BTreeSet<&'static str>,
    hub: bool,
) {
    // Nothing binds before this pass, so the table is still the declared inventory.
    let inventory = registry.groups();
    let mut cohorts = plan_cohorts(entries, &inventory);
    let contested = contested_settings(entries);
    for entry in entries {
        let key = (entry.group, entry.step);
        if let Some(policy) = entry.cohort {
            let step = construct(entry, context, native_families, hub);
            let group = cohort_group(entry, policy);
            if let Some(cohort) = cohorts
                .iter_mut()
                .find(|cohort| cohort.policy == policy && cohort.group == group)
            {
                cohort.invalid |= contested.contains(&key);
                cohort.staged.push((entry, step));
            }
            continue;
        }
        // A generation-native entry's own `spec` row counts for that entry alone, and only
        // when the table lacks its group. The row joins the table when the entry binds.
        let own_row: Vec<GroupSpec> = entry
            .spec
            .filter(|_| !inventory.iter().any(|row| row.group == entry.group))
            .map(|spec| spec())
            .into_iter()
            .collect();
        if !row_steps(&inventory, entry.group).contains(&entry.step)
            && !row_steps(&own_row, entry.group).contains(&entry.step)
        {
            tracing::warn!(
                target: "gobby.lifecycle",
                "periodic native {} unbound: its row does not declare the step",
                entry.step
            );
            registry.refuse_step(entry.step);
            continue;
        }
        if let Some(cohort) = cohorts
            .iter_mut()
            .find(|cohort| cohort.claims(entry.group, entry.step))
        {
            tracing::warn!(
                target: "gobby.lifecycle",
                "periodic native {} unbound: a staged cohort claims its step",
                entry.step
            );
            cohort.invalid = true;
            continue;
        }
        if contested.contains(&key) {
            tracing::warn!(
                target: "gobby.lifecycle",
                "periodic native {} unbound: another registration in its row declares the same \
                 setting",
                entry.step
            );
            registry.refuse_step(entry.step);
            continue;
        }
        let Some(step) = construct(entry, context, native_families, hub) else {
            continue;
        };
        let bound = match own_row.into_iter().next() {
            Some(row) => registry.bind_generation(row, entry.step, step),
            None => registry.bind_native(entry.step, step),
        };
        if bound.is_err() {
            tracing::warn!(
                target: "gobby.lifecycle",
                "periodic native {} unbound: the registry refused the binding",
                entry.step
            );
            continue;
        }
        publish_settings(registry, entry);
    }
    for cohort in cohorts {
        publish_cohort(registry, cohort);
    }
}

/// The entry's constructed step, or None when the lease's hub role, the family's backend, the
/// step's cut or the constructor leaves the step with the worker. Each refusal has a fixed
/// diagnostic except an inactive cut on an entry with no family gate.
fn construct(
    entry: &NativeEntry,
    context: &NativeContext<'_>,
    native_families: &BTreeSet<&'static str>,
    hub: bool,
) -> Option<Arc<dyn NativeStep>> {
    if entry.hub_only && !hub {
        tracing::info!(
            target: "gobby.lifecycle",
            "periodic native {} unbound: it is hub-only and this lease is a node",
            entry.step
        );
        return None;
    }
    // A family-gated entry binds only with a declared cut its owner reports active; an entry
    // with no family gate binds unless it declares a cut that is inactive.
    let cut_active = match &entry.cut {
        Some(cut) => (cut.active)(cut.id, context),
        None => entry.family.is_none(),
    };
    if let Some(family) = entry.family
        && (!native_families.contains(family) || !cut_active)
    {
        tracing::info!(
            target: "gobby.lifecycle",
            "periodic native {} unbound: family {family} does not run Native or the step's \
             cut is inactive, so the worker keeps the step",
            entry.step
        );
        return None;
    }
    if !cut_active {
        return None;
    }
    // A constructor's error may carry the database URL or another credential, so the
    // diagnostics name only the step and which stage refused it.
    let Ok(step) = (entry.construct)(context) else {
        tracing::warn!(
            target: "gobby.lifecycle",
            "periodic native {} unbound: its constructor failed",
            entry.step
        );
        return None;
    };
    Some(step)
}

/// The captured cadence and ready receipt a bound entry's group takes.
fn publish_settings(registry: &Registry, entry: &NativeEntry) {
    if let Some(resolve) = entry.cadence {
        registry.set_captured_cadence(entry.group, resolve);
    }
    if let Some(ready) = entry.ready {
        registry.set_step_ready(entry.group, entry.step, ready);
    }
}

/// One staged cohort: the member keys its registration wants, and the entries that named it.
struct Cohort<'a> {
    policy: CohortPolicy,
    /// The row the cohort stages, and the key of its fixed refusal.
    group: &'static str,
    /// The (group, step) keys the cohort binds: its explicit list, or every step of its row.
    wanted: Vec<(&'a str, &'a str)>,
    /// Each entry that named the cohort, with its step when it was eligible and constructed.
    staged: Vec<(&'a NativeEntry, Option<Arc<dyn NativeStep>>)>,
    /// Set when the registration itself is wrong, including a member whose ready receipt or
    /// cadence another registration in its row also declares.
    invalid: bool,
}

impl Cohort<'_> {
    fn claims(&self, group: &str, step: &str) -> bool {
        self.wanted.contains(&(group, step))
    }

    /// Whether the registration is wrong: planned invalid, or a member key outside or repeated
    /// in the wanted set.
    fn is_invalid(&self) -> bool {
        let keys: Vec<(&str, &str)> = self
            .staged
            .iter()
            .map(|(entry, _)| (entry.group, entry.step))
            .collect();
        let repeated = keys
            .iter()
            .enumerate()
            .any(|(index, key)| keys[..index].contains(key));
        self.invalid || repeated || keys.iter().any(|(group, step)| !self.claims(group, step))
    }
}

/// The row a cohort entry stages: its explicit list's row, or the entry's own row.
fn cohort_group(entry: &NativeEntry, policy: CohortPolicy) -> &'static str {
    match policy {
        CohortPolicy::Members(members) => members.first().map_or(entry.group, |(group, _)| *group),
        CohortPolicy::AtomicRow => entry.group,
    }
}

/// Every step, Python or native, that the declared inventory places in row `group`.
fn row_steps<'a>(inventory: &'a [GroupSpec], group: &str) -> Vec<&'a str> {
    inventory
        .iter()
        .filter(|spec| spec.group == group)
        .flat_map(|spec| spec.segments.iter())
        .flat_map(|segment| match segment {
            SegmentSpec::Python { steps } => steps.iter().map(String::as_str).collect(),
            SegmentSpec::Native { step, .. } => vec![step.as_str()],
        })
        .collect()
}

/// The (group, step) keys of every registration that declares a ready receipt, or a captured
/// cadence, in a row where another registration declares the same setting. A row has one slot
/// of each, so every such declarer is refused and none wins, whatever the entries' order.
fn contested_settings(entries: &[NativeEntry]) -> Vec<(&'static str, &'static str)> {
    let declarers: [fn(&NativeEntry) -> bool; 2] = [
        |entry| entry.ready.is_some(),
        |entry| entry.cadence.is_some(),
    ];
    let mut contested = Vec::new();
    for declares in declarers {
        for entry in entries.iter().filter(|entry| declares(entry)) {
            let row_declarers = entries
                .iter()
                .filter(|other| declares(other) && other.group == entry.group)
                .count();
            if row_declarers > 1 {
                contested.push((entry.group, entry.step));
            }
        }
    }
    contested
}

/// Plans every cohort the entries register, from the declared inventory, before anything
/// binds. A list naming a key its row lacks, a repeated key or a second row, a row the table
/// lacks, or a key two cohorts claim, makes the registration invalid.
fn plan_cohorts<'a>(entries: &'a [NativeEntry], inventory: &'a [GroupSpec]) -> Vec<Cohort<'a>> {
    let mut cohorts: Vec<Cohort<'a>> = Vec::new();
    for entry in entries {
        let Some(policy) = entry.cohort else {
            continue;
        };
        let group = cohort_group(entry, policy);
        if cohorts
            .iter()
            .any(|cohort| cohort.policy == policy && cohort.group == group)
        {
            continue;
        }
        let row_steps = row_steps(inventory, group);
        let (wanted, invalid) = match policy {
            CohortPolicy::Members(members) => {
                let wanted: Vec<(&str, &str)> = members.to_vec();
                let invalid = wanted.iter().enumerate().any(|(index, key)| {
                    key.0 != group || !row_steps.contains(&key.1) || wanted[..index].contains(key)
                });
                (wanted, invalid)
            }
            CohortPolicy::AtomicRow => {
                (row_steps.iter().map(|step| (group, *step)).collect(), false)
            }
        };
        let invalid = invalid || wanted.is_empty();
        cohorts.push(Cohort {
            policy,
            group,
            wanted,
            staged: Vec::new(),
            invalid,
        });
    }
    let overlaps: Vec<bool> = cohorts
        .iter()
        .enumerate()
        .map(|(index, cohort)| {
            cohorts.iter().enumerate().any(|(other_index, other)| {
                other_index != index && cohort.wanted.iter().any(|key| other.wanted.contains(key))
            })
        })
        .collect();
    for (cohort, overlap) in cohorts.iter_mut().zip(overlaps) {
        cohort.invalid |= overlap;
    }
    cohorts
}

/// Binds a valid cohort whose wanted members are all eligible and constructed, all in one
/// registry lock; otherwise the whole cohort stays with the worker under one fixed refusal.
fn publish_cohort(registry: &Registry, cohort: Cohort<'_>) {
    let reason = if cohort.is_invalid() {
        Some(CohortRefusal::Invalid)
    } else if cohort.wanted.iter().any(|(group, step)| {
        !cohort
            .staged
            .iter()
            .any(|(entry, built)| built.is_some() && entry.group == *group && entry.step == *step)
    }) {
        Some(CohortRefusal::Incomplete)
    } else {
        None
    };
    if let Some(reason) = reason {
        tracing::warn!(
            target: "gobby.lifecycle",
            "periodic native cohort {} unbound: {}",
            cohort.group,
            reason.as_str()
        );
        registry.refuse_cohort(cohort.group, reason);
        return;
    }
    let members = cohort
        .staged
        .iter()
        .filter_map(|(entry, step)| step.as_ref().map(|step| (entry.step, Arc::clone(step))))
        .collect();
    if !registry.bind_cohort(cohort.group, members) {
        tracing::warn!(
            target: "gobby.lifecycle",
            "periodic native cohort {} unbound: the registry refused the binding",
            cohort.group
        );
        return;
    }
    for (entry, _) in &cohort.staged {
        publish_settings(registry, entry);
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

    /// Supply the native cron services for an explicit activation. The lease must
    /// still be acquired before they become the owner of the two cron groups.
    pub fn with_native_cron(
        mut self,
        machine_id: Uuid,
        backend: RouteBackend,
        binding: CronBinding,
    ) -> Self {
        self.lease_work.cron_source =
            (backend == RouteBackend::Native).then(|| (machine_id, Arc::new(binding)));
        self
    }

    pub(crate) fn with_worker_owners<S>(
        self,
        ctx: &FamilyContext,
        activation: &[ActivationEntry<S>],
    ) -> Result<Self, super::OwnerTableError> {
        self.with_owner_table(crate::lifecycle::ownership::OWNER_TABLE, activation, ctx)
    }

    /// Binds each lease's family-gated periodic natives for the families `activation`
    /// resolves to Native. Without it, or for a family under Proxy or Compare, such a step
    /// stays unbound and the worker keeps running it.
    pub fn with_native_families<S>(
        mut self,
        ctx: &FamilyContext,
        activation: &[ActivationEntry<S>],
    ) -> Self {
        self.lease_work.native_families = native_families(activation);
        self.lease_work.family = Some(ctx.clone());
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

    /// [`daemon_lease`] over this supervisor's state and every registered native step.
    fn production_lease(&self, native_cron: bool) -> (Arc<Registry>, AdmissionDeps) {
        let entries: Vec<NativeEntry> = natives::registered().copied().collect();
        daemon_lease(
            &self.config.home,
            &entries,
            &self.lease_work.native_families,
            self.fence.as_ref(),
            self.lease_work.family.as_ref(),
            native_cron,
            self.lease_work.embedding_serving.as_ref(),
        )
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
        let source = self.lease_work.cron_source.as_ref().filter(|_| {
            self.fence.is_some()
                && self.recovery.is_some()
                && matches!(&self.lease_work.source, LeaseSource::Daemon)
                && !self.owners.as_ref().is_some_and(|owners| {
                    matches!(
                        owners.selection(OwnerKey::Recovery(RecoverySlot::CronScheduler)),
                        OwnerSelection::Python
                    )
                })
        });
        let (registry, deps) = match &self.lease_work.source {
            LeaseSource::Daemon => self.production_lease(source.is_some()),
            LeaseSource::Given { build, deps } => (build(), *deps),
        };
        if let Some(owners) = &self.owners {
            registry.install_owners(Arc::clone(owners));
        }
        if let Some(recovery) = &self.recovery {
            agent_monitor::bind(&registry, recovery)?;
            recovery.monitor_readiness.set_registry(&registry);
            if let Some((machine_id, binding)) = source.filter(|_| deps.hub) {
                let mut previous = lock(&self.lease_work.cron_lease);
                let owner_id = Uuid::new_v4();
                let runtime = match previous.as_ref() {
                    Some(predecessor) => predecessor.successor(owner_id)?,
                    None => CronRuntime::prepare(
                        self.mode,
                        deps,
                        true,
                        RouteBackend::Native,
                        *machine_id,
                        owner_id,
                    )
                    .context("native cron requires the active Rust hub lease")?,
                };
                let worker_proof = self
                    .owners
                    .as_ref()
                    .is_some_and(|owners| owners.cron_requires_worker_proof());
                let fence = self.fence.as_ref().context("missing native cron lease")?;
                let cron = CronLease::new(Arc::clone(binding), runtime, worker_proof, fence)?;
                cron.bind(&registry)?;
                recovery.set_cron_lease(Some(Arc::clone(&cron)));
                *previous = Some(cron);
            }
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
    /// spawn's succeeded recovery slots and the runs they held. A child that serves no worker
    /// attaches nothing.
    #[cfg(unix)]
    pub(super) fn attach_generation(&self, worker: WorkerAttachment, flag: StopFlag) {
        let WorkerAttachment {
            link, mut session, ..
        } = worker;
        let generation = session.generation();
        let owner_proof = session.take_owner_proof();
        // The driver and op client inherit the fence registered before the handshake.
        let (exchange, client) = ExchangeDriver::spawn_fenced(
            link,
            session,
            self.lease_work.retire.clone(),
            flag.clone(),
        );
        if let Some(cron) = lock(&self.lease_work.cron_lease).as_ref()
            && let Some(owners) = self
                .owners
                .as_ref()
                .filter(|owners| owners.cron_requires_worker_proof())
        {
            let slot = RecoverySlot::CronScheduler;
            let reconciled = self
                .recovery_driver()
                .is_some_and(|driver| driver.succeeded().contains(&slot));
            let slot_proven = !owners.native_owns(OwnerKey::Recovery(slot))
                || owner_proof
                    .as_ref()
                    .is_some_and(|proof| proof.proves(generation, OwnerKey::Recovery(slot)));
            let proven = reconciled
                && slot_proven
                && owners.cron_handlers_proven(generation, owner_proof.as_ref());
            cron.set_worker_proof(proven.then(|| client.clone()));
        }
        // A replaced generation's driver retires as it drops.
        drop(lock(&self.lease_work.attached).replace(exchange));
        self.lease_work.exchange.send_replace(Some(client.clone()));
        self.lease_work.ops.send_replace(Some(WorkerOpClient::new(
            client.clone(),
            generation,
            flag,
            self.lease_work.retire.clone(),
        )));
        let recovery = self.recovery_driver();
        if let Some(driver) = lock(&self.lease_work.driver).as_ref() {
            let (succeeded, held) = recovery
                .map(|recovery| (recovery.succeeded(), recovery.held()))
                .unwrap_or_default();
            let attachment = Attachment {
                generation,
                port: Arc::new(client),
                succeeded,
                owner_proof,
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
        // Open only after requests can reach this generation's operation client.
        if let Some(recovery) = recovery {
            recovery.worker_serving();
        }
    }

    /// Whether `retire` names the attached generation. Any other Retire is stale.
    #[cfg(unix)]
    pub(super) fn retire_is_current(&self, retire: Retire) -> bool {
        let attached = lock(&self.lease_work.attached)
            .as_ref()
            .map(ExchangeDriver::generation);
        retire_applies(retire, attached)
    }

    /// Sends a stopping worker no further frame: the attached exchange takes no new request
    /// and answers every unbegun one `Closed`, so the periodic groups and any admission still
    /// waiting end without writing. The link stays open, so the worker finishes its own stop.
    #[cfg(unix)]
    pub(super) fn stop_generation_frames(&self) {
        if let Some(exchange) = lock(&self.lease_work.attached).as_ref() {
            exchange.stop_admission();
        }
    }

    /// Ends the attached generation once its worker is gone or being replaced: the watch reads
    /// `None`, the periodic driver detaches it, and its exchange driver retires as it drops.
    #[cfg(unix)]
    pub(super) fn end_generation(&self) {
        let Some(exchange) = self.take_for_stop() else {
            return;
        };
        self.end_taken_generation(exchange.generation());
        drop(exchange);
    }

    /// A stop's W0: takes the attached generation's exchange driver for the stop to drain,
    /// and leaves both client watches published, so a call during the stop meets the fence.
    /// A Retire for the taken generation is stale from here on, and so is a lifecycle claim
    /// admitted under it.
    #[cfg(unix)]
    pub(super) fn take_for_stop(&self) -> Option<ExchangeDriver> {
        self.stop.retire_admission();
        if let Some(cron) = lock(&self.lease_work.cron_lease).as_ref() {
            cron.set_worker_proof(None);
        }
        lock(&self.lease_work.attached).take()
    }

    /// Ends a generation taken by [`Self::take_for_stop`] once its worker is reaped: both
    /// watches read `None` and the periodic driver detaches it.
    #[cfg(unix)]
    pub(super) fn end_taken_generation(&self, generation: u64) {
        self.lease_work.exchange.send_replace(None);
        self.lease_work.ops.send_replace(None);
        if let Some(driver) = lock(&self.lease_work.driver).as_ref() {
            driver.detach(generation);
        }
    }

    /// A Stop's W0 (J7, J13d): fences the lease's periodic work and starts its drain, cut at
    /// `min(t0 + NATIVE_STOP_BOUND + 250 ms, reap_end(sigterm_cap) - 250 ms)`. The lifetime's
    /// end awaits it until [`t1_join_end`]: T1 counted from the cut, or from this call when it came
    /// later, capped so T2 to T4 keep their time. A restart keeps the work, which serves the
    /// next generation. Once cut, a further call does nothing.
    pub(super) fn begin_periodic_cut(&self, budget: &StopBudget) {
        let Some(driver) = lock(&self.lease_work.driver).take() else {
            return;
        };
        let deadline = (budget.t0 + NATIVE_STOP_BOUND + CUT_MARGIN)
            .min(budget.reap_end(budget.sigterm_cap) - CUT_MARGIN);
        let cron = self.stop_admitting_cron();
        let drain = driver.drain_by(deadline);
        let handle = tokio::spawn(async move {
            tokio::join!(drain, async {
                if let Some(cron) = cron {
                    cron.stop(deadline.saturating_duration_since(Instant::now()))
                        .await;
                }
            });
        });
        let join_end = t1_join_end(budget, deadline, Instant::now());
        #[cfg(test)]
        {
            *lock(&self.lease_work.cut_join_end) = Some(join_end);
        }
        *lock(&self.lease_work.cut) = Some((handle, join_end));
    }

    /// The last periodic cut's T1 join end, if a cut ran.
    #[cfg(test)]
    pub(super) fn cut_join_end(&self) -> Option<Instant> {
        *lock(&self.lease_work.cut_join_end)
    }

    /// The lifetime's exit while a committed stop's generation is unfinished (a Restart that
    /// ended the lifetime, a stop phase's error, an exit before the stop was received): cuts
    /// the periodic work under that stop's budget, read from `exit_intent`, before any
    /// lease work's end is awaited. A restart's `finish_generation` clears it, and a lost
    /// lease aborts the work in `end_lease_work` instead.
    pub(super) fn cut_on_exit(&self, exit: Option<SupervisorExit>) {
        let committed = *self.stop.exit_intent().borrow();
        if let Some(budget) = committed
            && exit != Some(SupervisorExit::LeaseLost)
        {
            self.begin_periodic_cut(&budget);
        }
    }

    fn stop_admitting_cron(&self) -> Option<Arc<CronLease>> {
        if let Some(recovery) = &self.recovery {
            recovery.set_cron_lease(None);
        }
        lock(&self.lease_work.cron_lease).clone()
    }

    /// Ends this lease's work while the lease is still held (`exit` is None for an error). On
    /// a lost lease it retires the link and aborts both drivers, joined within 5 s; on any
    /// other end it drains and joins them within 35 s. The current-client watch reads `None`
    /// afterwards. After a stop's cut it returns that cut's T1 end, which the heartbeat settle
    /// shares, so a late cut's settle leaves T2 to T4 their time too (J18).
    ///
    /// It takes `&self`, not `&mut self`: it runs as `pulse.through(exit,
    /// self.end_lease_work(exit))`, so the lease keeps its heartbeat through the end, and the
    /// heartbeat pulse holds a shared borrow of the supervisor for that whole call.
    pub async fn end_lease_work(&self, exit: Option<SupervisorExit>) -> Option<Instant> {
        let exchange = lock(&self.lease_work.attached).take();
        let driver = lock(&self.lease_work.driver).take();
        let cut = lock(&self.lease_work.cut).take();
        self.lease_work.exchange.send_replace(None);
        self.lease_work.ops.send_replace(None);
        // A stop already cut the periodic work: wait for it until T1, then go on. A task whose
        // abort blocks its thread is left behind.
        if let Some((handle, join_end)) = cut {
            tokio::join!(
                async {
                    if let Some(exchange) = exchange {
                        exchange.drain().await;
                    }
                },
                async {
                    if timeout_at(join_end, handle).await.is_err() {
                        tracing::warn!(
                            target: "gobby.lifecycle",
                            "periodic tasks did not finish aborting inside T1; exiting without them"
                        );
                    }
                },
            );
            return Some(join_end);
        }
        let cron = self.stop_admitting_cron();
        let lease_lost = exit == Some(SupervisorExit::LeaseLost);
        let drain_cron = async {
            if let Some(cron) = cron {
                let bound = if lease_lost {
                    LEASE_LOSS_BOUND
                } else {
                    DRAIN_BOUND
                };
                cron.stop(bound).await;
            }
        };
        // The ends run together, so the whole end keeps the one bound.
        if lease_lost {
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
                drain_cron,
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
                drain_cron,
            );
        }
        None
    }

    /// The current generation's exchange client: `Some` from that generation's `Ready` arm,
    /// `None` after its Retire, after a lost lease and after the lease work ends.
    pub fn exchange_watch(&self) -> watch::Receiver<Option<ExchangeClient>> {
        self.lease_work.exchange.subscribe()
    }

    /// The handle lifecycle callers invoke worker ops through: the current generation's op
    /// client, with that generation's own stop flag, or none while no generation is attached.
    pub fn worker_ops(&self) -> WorkerOps {
        WorkerOps::new(self.lease_work.ops.subscribe())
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

#[cfg(all(test, unix))]
mod native_generation;

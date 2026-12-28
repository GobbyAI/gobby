//! The code-index periodic steps the daemon registers: the hourly maintenance pass with its
//! orphan sweep, the projection sync worker, and the edit trigger's tick. Dormant: each binds
//! only while the code-index family runs its Native backend and the owner's cut is active, and
//! neither is active on code defaults.
//!
//! Python ran the first two as daemon tasks (runner_startup_code_index.py:125-160); the
//! maintenance pass also holds the `code-index-maintenance` worker row. Its edit trigger
//! scheduled itself on the daemon's event loop.
//!
//! Each attempt reads the published configuration afresh, then runs its pass on the job's own
//! thread. What must outlive a pass stays in the step: its slot, its breakers, the sync
//! worker and the grant issuer with its per-project locks. The edit trigger reads nothing
//! while no edit is due, and its batches run on threads of their own.
//!
//! Named differences:
//! - Each step has its own gateway breaker. Python's maintenance worker and daemon also ran
//!   in separate processes, each with its own.
//! - Python's sync loop polled `startup_ready` before its first pass. The driver starts a
//!   generation's groups only after that worker's start list, which ends with
//!   `startup_ready`, and its recovery order (docs/contracts/worker-protocol.md).

use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use gobby_ai::llm::generation::{TextGenerationRequest, TextGenerationService};
use gobby_code::node::hub::IndexLease;
use gobby_code::node::hub::job_maintenance::{
    ProjectionTargets, clear_project_projections, clear_project_projections_fenced,
    graph_namespaces,
};
use gobby_code::node::hub::job_summaries::summarize_project;
use gobby_code::node::hub::job_sync::SyncHub;
use gobby_code::node::hub::label_project;
use gobby_core::child::ProviderEnvironment;
use gobby_core::config::{
    FalkorConfig, INDEXING_EXTRA_EXCLUDES_KEY, INDEXING_RESPECT_GITIGNORE_KEY, IndexingConfig,
    resolve_indexing_config_from_source,
};
use gobby_core::family::FamilyContext;
use gobby_core::grant::deployment_token;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::periodic::{NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};
use gobby_core::postgres_pool::{FenceCapture, Pool, PoolError, TransactionError};
use gobby_core::tool_results::config::MapConfigSource;
use gobby_runtime::config::{ActiveState, active_state};
use gobby_runtime::maintenance_grant::MaintenanceGrantIssuer;
use serde_json::{Map, Value};
use tokio::runtime::Handle;
use tokio::task::JoinSet;

use super::breaker::{BreakerLimits, SyncCircuitBreaker};
use super::child::redact;
use super::maintenance::{
    GcodeCliReindexer, HubMaintenanceStore, MAINTENANCE, MaintenanceJob, MaintenanceLaunch,
    MaintenanceSettings, ProjectionClear, Reindexer,
};
use super::maintenance_launch::ManagedMaintenanceLaunch;
use super::maintenance_log::MaintenanceLog;
use super::maintenance_sweep::{
    GcodeCliSweepCommands, HubSweepStore, MaintenanceSweep, NamespaceLister, ProjectionStores,
    SweepCommands,
};
use super::run::run_blocking_with;
use super::sync::{
    Projector, SharedBreaker, SyncSettings, SyncWorker, ThreadSleeper, vector_breaker,
};
use super::sync_hub::{GcodeCliProjector, HubSyncStore, expand_root, store_error};
use super::trigger::{EditTrigger, RETRY_BASE};
use super::{JobCtx, JobOutcome, JobSlot, JobSpec};
use crate::family::{active_flag, falkor_config, qdrant_config};

/// The family whose Native backend gates both steps (`CodeIndexFamily::name`).
pub const FAMILY: &str = "code_index";
/// The cut the loop list gives both steps.
pub const CUT: &str = "CP-WAVE3-CUT";
/// The existing worker row and step the maintenance pass overlays.
pub const MAINTENANCE_GROUP: &str = "code-index-maintenance";
pub const MAINTENANCE_STEP: &str = "code-index-maintenance";
/// The group the sync worker declares, and its one step.
pub const SYNC_GROUP: &str = "code-index-sync-worker";
pub const SYNC_STEP: &str = "code-index-sync-worker";
/// The group the edit trigger declares, and its one step.
pub const TRIGGER_GROUP: &str = "code-index-edit-trigger";
pub const TRIGGER_STEP: &str = "code-index-edit-trigger";

/// The sync pass and the setting its per-file timeout comes from.
const SYNC: JobSpec = JobSpec {
    name: "code-index-sync-worker",
    timeout_key: "code_index.sync_worker_projection_timeout_seconds",
};

/// Python times each child of a pass, never the pass.
const NO_PASS_TIMEOUT: Duration = Duration::MAX;

/// The `maintenance_log_file` default (src/gobby/config/code_index.py).
const DEFAULT_LOG_FILE: &str = "~/.gobby/logs/code-index-maintenance.log";

/// Accepts only [`CUT`]. It adds no second switch: the code-index family's Native backend
/// activates the cut.
pub fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CUT
}

/// The in-process projection clear for one project id against `targets`. The error keeps
/// its full chain; the maintenance store redacts it before anything logs or records it.
pub fn projection_clear(database_url: String, targets: ProjectionTargets) -> ProjectionClear {
    Arc::new(move |project_id: &str| {
        clear_project_projections(&database_url, &targets, project_id)
            .map_err(|error| format!("{error:#}"))
    })
}

/// Builds the maintenance pass, its grant-issuing launch and its orphan sweep from the
/// lease's context.
pub fn maintenance_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    static SLOT: OnceLock<JobSlot> = OnceLock::new();
    let hub = Hub::new(context, "code-index maintenance")?;
    let machine = hub
        .machine_id
        .parse()
        .map_err(|_| io::Error::other("code-index maintenance requires a UUID machine id"))?;
    let home = hub.family.home().to_owned();
    let issuer = MaintenanceGrantIssuer::new(
        Arc::clone(&hub.pool),
        home.clone(),
        hub.database_url.clone(),
        machine,
        deployment_token(&home),
    );
    hub.lease.check().map_err(io::Error::other)?;
    Ok(Arc::new(Maintenance(Arc::new(MaintenanceState {
        hub,
        issuer: Arc::new(issuer),
        slot: SLOT.get_or_init(JobSlot::default).clone(),
        gateway: gateway_breaker(),
    }))))
}

/// Builds the edit trigger's tick from the lease's context. The hook adapter shares the
/// trigger it notifies through the family context, so a lease without it builds no step.
pub fn trigger_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let hub = Hub::new(context, "code-index edit trigger")?;
    let trigger = hub.family.extension::<EditTrigger>().ok_or_else(|| {
        io::Error::other("code-index edit trigger requires the shared edit trigger")
    })?;
    Ok(Arc::new(EditTick(Arc::new(EditState { hub, trigger }))))
}

struct EditTick(Arc<EditState>);

struct EditState {
    hub: Hub,
    trigger: Arc<EditTrigger>,
}

mod edit;

struct EditSettings {
    enabled: bool,
    indexing: IndexingConfig,
    falkor: Option<FalkorConfig>,
}

impl EditState {
    async fn settings(&self) -> Result<EditSettings, Unread> {
        let active = self.hub.published().await?;
        let values = &active.document.active_values;
        let mut source = MapConfigSource::new(
            [INDEXING_RESPECT_GITIGNORE_KEY, INDEXING_EXTRA_EXCLUDES_KEY]
                .into_iter()
                .filter_map(|key| Some((key.to_owned(), values.get(key)?.to_string())))
                .collect(),
        );
        Ok(EditSettings {
            enabled: active_flag(values, "code_index.enabled")?,
            indexing: resolve_indexing_config_from_source(&mut source)
                .map_err(|_| Unread::from("code index file settings could not be read"))?,
            falkor: falkor_config(&self.hub.family, Arc::clone(&self.hub.pool), &active)
                .await
                .map_err(|_| Unread::from("code index graph store could not be resolved"))?,
        })
    }
}

/// Builds the projection sync worker from the lease's context.
pub fn sync_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    static SLOT: OnceLock<JobSlot> = OnceLock::new();
    let hub = Hub::new(context, "code-index sync")?;
    let gateway = gateway_breaker();
    let worker = SyncWorker::new(
        Arc::new(HubSyncStore::new(hub.sync_hub(), std::env::home_dir())),
        GcodeCliProjector::installed(ProviderEnvironment::new())
            .map(|projector| Arc::new(projector) as Arc<dyn Projector>),
        Arc::new(ThreadSleeper),
        Arc::clone(&gateway),
        Arc::new(Mutex::new(vector_breaker(BreakerLimits::default()))),
    );
    Ok(Arc::new(ProjectionSync(Arc::new(SyncState {
        hub,
        worker,
        slot: SLOT.get_or_init(JobSlot::default).clone(),
        gateway,
    }))))
}

/// The daemon's hub as both steps reach it. It holds the hub's connection string, so it has
/// no `Debug`.
struct Hub {
    lease: IndexLease,
    capture: FenceCapture,
    family: FamilyContext,
    pool: Arc<Pool>,
    database_url: String,
    machine_id: String,
}

/// Why an attempt has no configuration to run under. The text names no value.
#[derive(Debug)]
enum Unread {
    HubUnavailable,
    Refused(String),
}

impl From<&'static str> for Unread {
    fn from(text: &'static str) -> Self {
        Self::Refused(text.to_owned())
    }
}

impl Unread {
    fn text(self) -> String {
        match self {
            Self::HubUnavailable => "code index hub temporarily unavailable".to_owned(),
            Self::Refused(text) => text,
        }
    }
}

impl Hub {
    fn new(context: &NativeContext<'_>, step: &str) -> io::Result<Self> {
        let requires = |what: &str| io::Error::other(format!("{step} requires {what}"));
        let family = context
            .family
            .ok_or_else(|| requires("a family context"))?
            .clone();
        let pool = family
            .serve_pool()
            .ok_or_else(|| requires("the shared serve pool"))?;
        let fence = context
            .fence
            .ok_or_else(|| requires("a daemon lease fence"))?;
        let capture = pool
            .capture_fence_for(fence)
            .ok_or_else(|| requires("the current daemon lease"))?;
        let bound = capture.clone();
        let lease = IndexLease::new(fence.clone(), move || {
            bound.is_current() && !super::run::worker_stop().is_cancelled()
        });
        let machine_id = read_machine_id_from_home(context.home)
            .map_err(|_| requires("the installed machine id"))?;
        Ok(Self {
            lease,
            capture,
            family,
            pool,
            database_url: context.database_url.to_owned(),
            machine_id,
        })
    }

    fn sync_hub(&self) -> SyncHub {
        SyncHub::new(self.database_url.clone(), self.machine_id.clone())
            .with_lease(self.lease.clone())
    }

    /// A running child cannot use the daemon's lease. Check the original
    /// binding and the database epoch before launch and while the pass runs.
    async fn admitted(&self) -> bool {
        if !self.capture.is_current() {
            return false;
        }
        let check = self
            .pool
            .fenced_transaction(None, async |_| Ok::<_, TransactionError>(()));
        self.capture.clone().scope(check).await.is_ok() && self.capture.is_current()
    }

    async fn run_pass(
        &self,
        spec: &JobSpec,
        slot: &JobSlot,
        mut stop: NativeStop,
        work: impl FnOnce(&JobCtx) -> Result<NativeOutcome, super::JobError> + Send + 'static,
    ) -> NativeOutcome {
        if slot.is_busy() {
            return finished(spec, JobOutcome::AlreadyRunning);
        }
        let admitted = tokio::select! {
            biased;
            () = stop.stopped() => return finished(spec, JobOutcome::Stopped),
            admitted = self.admitted() => admitted,
        };
        if !admitted {
            return failed("lost lease".into());
        }
        let (cancel, receiver) = tokio::sync::watch::channel(false);
        let launch_hub = self.sync_hub();
        let ctx =
            JobCtx::new(NO_PASS_TIMEOUT).with_child_admission(move || launch_hub.admit().is_ok());
        let pass = run_blocking_with(spec, slot, NO_PASS_TIMEOUT, ctx, NativeStop(receiver), work);
        tokio::pin!(pass);
        let lost = tokio::select! {
            biased;
            () = stop.stopped() => false,
            result = &mut pass => {
                return if self.admitted().await {
                    finished(spec, result)
                } else {
                    failed("lost lease".into())
                };
            }
            () = self.await_lease_loss() => true,
        };
        cancel.send_replace(true);
        let result = pass.await;
        if lost {
            failed("lost lease".into())
        } else {
            finished(spec, result)
        }
    }

    async fn await_lease_loss(&self) {
        loop {
            tokio::time::sleep(RETRY_BASE).await;
            if !self.admitted().await {
                return;
            }
        }
    }

    /// The configuration this attempt runs under.
    async fn published(&self) -> Result<ActiveState, Unread> {
        active_state(&self.pool, &deployment_token(self.family.home()))
            .await
            .map_err(|error| {
                if error.is::<PoolError>() {
                    Unread::HubUnavailable
                } else {
                    "code index configuration could not be read".into()
                }
            })?
            .ok_or_else(|| "code index configuration is not published".into())
    }
}

/// The breaker over daemon-served configuration, named as Python names it (context.py:84-91).
/// Each attempt applies the configured limits.
fn gateway_breaker() -> SharedBreaker {
    Arc::new(Mutex::new(SyncCircuitBreaker::new(
        "Gcode daemon-config",
        "daemon config endpoint",
        "daemon-owned gcode work",
        BreakerLimits::default(),
    )))
}

fn apply_limits(breaker: &SharedBreaker, limits: BreakerLimits) {
    breaker
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .apply_limits(limits);
}

/// A published `code_index` number, `default` when none is published. It must be positive, as
/// Python's field bounds require: a zero interval would spin.
fn positive(values: &Map<String, Value>, key: &str, default: f64) -> Result<f64, Unread> {
    match values.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_f64()
            .filter(|number| *number > 0.0)
            .ok_or_else(|| invalid(key)),
    }
}

fn invalid(key: &str) -> Unread {
    Unread::Refused(format!("published code index setting {key} is invalid"))
}

fn seconds(values: &Map<String, Value>, key: &str, default: f64) -> Result<Duration, Unread> {
    Duration::try_from_secs_f64(positive(values, key, default)?).map_err(|_| invalid(key))
}

fn count(values: &Map<String, Value>, key: &str, default: u32) -> Result<u32, Unread> {
    match values.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .filter(|number| *number > 0)
            .ok_or_else(|| invalid(key)),
    }
}

fn breaker_limits(values: &Map<String, Value>) -> Result<BreakerLimits, Unread> {
    Ok(BreakerLimits {
        failure_threshold: count(
            values,
            "code_index.sync_worker_breaker_failure_threshold",
            5,
        )?,
        base_backoff: seconds(
            values,
            "code_index.sync_worker_breaker_backoff_seconds",
            30.0,
        )?,
        max_backoff: seconds(
            values,
            "code_index.sync_worker_breaker_max_backoff_seconds",
            900.0,
        )?,
    })
}

fn projection_stores(values: &Map<String, Value>) -> Result<ProjectionStores, Unread> {
    Ok(ProjectionStores {
        graph: active_flag(values, "code_index.graph_enabled")?,
        embedding: active_flag(values, "code_index.embedding_enabled")?,
    })
}

fn failed(error: String) -> NativeOutcome {
    NativeOutcome {
        ok: false,
        error: Some(error),
        next_delay: None,
        count: None,
    }
}

/// An attempt that did no work, with the delay before the next one.
fn skipped(next_delay: Option<Duration>) -> NativeOutcome {
    NativeOutcome {
        ok: true,
        error: None,
        next_delay,
        count: None,
    }
}

/// The pass's own outcome, or the runner's account of a run that never returned one.
fn finished(spec: &JobSpec, outcome: JobOutcome<NativeOutcome>) -> NativeOutcome {
    match outcome {
        JobOutcome::Completed(outcome) => outcome,
        other => other.native(spec, None),
    }
}

struct Maintenance(Arc<MaintenanceState>);

struct MaintenanceState {
    hub: Hub,
    issuer: Arc<MaintenanceGrantIssuer>,
    slot: JobSlot,
    gateway: SharedBreaker,
}

impl NativeStep for Maintenance {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            if *stop.0.borrow() {
                return skipped(None);
            }
            let (settings, job) = match state.prepare(stop.clone()).await {
                Ok((settings, Some(job))) => (settings, job),
                Ok((settings, None)) => return skipped(Some(settings.interval)),
                Err(unread) => return failed(unread.text()),
            };
            state
                .hub
                .run_pass(&MAINTENANCE, &state.slot, stop, move |ctx| {
                    Ok(job.step(ctx, &settings))
                })
                .await
        })
    }
}

impl MaintenanceState {
    /// This attempt's settings and its pass, `None` while code indexing is disabled.
    async fn prepare(
        &self,
        stop: NativeStop,
    ) -> Result<(MaintenanceSettings, Option<MaintenanceJob>), Unread> {
        let active = self.hub.published().await?;
        let values = &active.document.active_values;
        let settings = MaintenanceSettings {
            interval: seconds(values, "code_index.maintenance_interval_seconds", 3600.0)?,
            index_timeout: seconds(
                values,
                "code_index.maintenance_index_timeout_seconds",
                900.0,
            )?,
        };
        if !active_flag(values, "code_index.enabled")? {
            return Ok((settings, None));
        }
        let stores = projection_stores(values)?;
        let log_file = match values.get("code_index.maintenance_log_file") {
            None => DEFAULT_LOG_FILE,
            Some(value) => value
                .as_str()
                .ok_or_else(|| invalid("code_index.maintenance_log_file"))?,
        };
        apply_limits(&self.gateway, breaker_limits(values)?);
        let hub = &self.hub;
        let falkor = falkor_config(&hub.family, Arc::clone(&hub.pool), &active)
            .await
            .map_err(|_| Unread::from("code index graph store could not be resolved"))?;
        let qdrant = qdrant_config(&hub.family, &active)
            .await
            .map_err(|_| Unread::from("code index vector store could not be resolved"))?;

        // Python lists the graph itself only with a Falkor password (`is_falkordb_enabled`).
        let lister = falkor
            .clone()
            .filter(|falkor| {
                falkor
                    .password
                    .as_deref()
                    .is_some_and(|text| !text.is_empty())
            })
            .map(|falkor| -> NamespaceLister {
                Arc::new(move || {
                    graph_namespaces(&falkor).map_err(|error| redact(&format!("{error:#}")))
                })
            });
        let home = std::env::home_dir();
        let log = MaintenanceLog::new(expand_root(log_file, home.as_deref()));
        let sweep = MaintenanceSweep::new(
            Arc::new(HubSweepStore::new(hub.sync_hub())),
            GcodeCliSweepCommands::installed()
                .map(|commands| Arc::new(commands) as Arc<dyn SweepCommands>),
            Arc::new(move || stores),
            lister,
        )
        .with_log(Arc::new(log));
        let targets = ProjectionTargets {
            machine_id: hub.machine_id.clone(),
            falkor,
            qdrant,
        };
        let url = hub.database_url.clone();
        let lease = hub.lease.clone();
        let clear = Arc::new(move |project_id: &str| {
            clear_project_projections_fenced(&url, &targets, project_id, &lease)
                .map_err(|error| format!("{error:#}"))
        });
        let launch: Arc<dyn MaintenanceLaunch> = Arc::new(ManagedMaintenanceLaunch::new(
            Handle::current(),
            Arc::clone(&self.issuer),
        ));
        let job = MaintenanceJob::new(
            Arc::new(HubMaintenanceStore::new(hub.sync_hub(), home, clear)),
            Some(launch),
            GcodeCliReindexer::installed()
                .map(|reindexer| Arc::new(reindexer) as Arc<dyn Reindexer>),
            Arc::clone(&self.gateway),
        )
        .with_sweep(sweep);
        let job = match Enrichment::new(hub, values, stop)? {
            Some(enrichment) => job.with_enrichment(move |ctx, project_id, root| {
                enrichment.run(ctx, project_id, root);
            }),
            None => job,
        };
        Ok((settings, Some(job)))
    }
}

struct ProjectionSync(Arc<SyncState>);

struct SyncState {
    hub: Hub,
    worker: SyncWorker,
    slot: JobSlot,
    gateway: SharedBreaker,
}

impl NativeStep for ProjectionSync {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            if *stop.0.borrow() {
                return skipped(None);
            }
            let settings = match state.settings().await {
                Ok((settings, true)) => settings,
                Ok((settings, false)) => return skipped(Some(settings.interval)),
                Err(Unread::HubUnavailable) => {
                    state.worker.warn_pool_unavailable();
                    return skipped(None);
                }
                Err(unread) => return failed(unread.text()),
            };
            let work = Arc::clone(&state);
            state
                .hub
                .run_pass(&SYNC, &state.slot, stop, move |ctx| {
                    Ok(work.worker.step(ctx, &settings, true))
                })
                .await
        })
    }
}

impl SyncState {
    /// This attempt's settings, and whether code indexing is enabled.
    async fn settings(&self) -> Result<(SyncSettings, bool), Unread> {
        let active = self.hub.published().await?;
        let values = &active.document.active_values;
        let stores = projection_stores(values)?;
        let breaker = breaker_limits(values)?;
        let settings = SyncSettings {
            interval: seconds(values, "code_index.sync_worker_interval_seconds", 5.0)?,
            batch_size: count(values, "code_index.sync_worker_batch_size", 50)? as usize,
            concurrency: count(values, "code_index.sync_worker_concurrency", 4)? as usize,
            projection_timeout: seconds(values, SYNC.timeout_key, 300.0)?,
            embedding_enabled: stores.embedding,
            graph_enabled: stores.graph,
            breaker,
        };
        apply_limits(&self.gateway, breaker);
        Ok((settings, active_flag(values, "code_index.enabled")?))
    }
}

struct GenerationSettings {
    batch_size: i64,
    max_concurrency: usize,
    request: TextGenerationRequest,
}

impl GenerationSettings {
    fn read(
        values: &Map<String, Value>,
        caller: &'static str,
        batch_default: u32,
        token_default: u32,
    ) -> Result<Option<Self>, Unread> {
        if !active_flag(values, &format!("{caller}.enabled"))? {
            return Ok(None);
        }
        let batch_key = format!("{caller}.batch_size");
        let batch_size = count(values, &batch_key, batch_default)?;
        if caller == "code_index.community_label" && batch_size > 20 {
            return Err(invalid(&batch_key));
        }
        let profile_key = format!("{caller}.profile");
        let profile = match values.get(&profile_key) {
            Some(value) => value.as_str().ok_or_else(|| invalid(&profile_key))?,
            None => "low",
        };
        let candidates_key = format!("{caller}.candidates");
        let candidates = match values.get(&candidates_key) {
            Some(value) => value
                .as_array()
                .cloned()
                .ok_or_else(|| invalid(&candidates_key))?,
            None => Vec::new(),
        };
        Ok(Some(Self {
            batch_size: i64::from(batch_size),
            max_concurrency: count(values, &format!("{caller}.max_concurrency"), 2)? as usize,
            request: TextGenerationRequest {
                profile: Some(profile.to_owned()),
                candidates,
                max_tokens: Some(u64::from(count(
                    values,
                    &format!("{caller}.max_tokens"),
                    token_default,
                )?)),
                caller: Some(caller.to_owned()),
                ..TextGenerationRequest::default()
            },
        }))
    }
}

struct Enrichment {
    service: Arc<TextGenerationService>,
    summaries: Option<GenerationSettings>,
    labels: Option<GenerationSettings>,
    hub: SyncHub,
    runtime: Handle,
    stop: NativeStop,
}

impl Enrichment {
    fn new(
        hub: &Hub,
        values: &Map<String, Value>,
        stop: NativeStop,
    ) -> Result<Option<Self>, Unread> {
        let summaries = GenerationSettings::read(values, "code_index.symbol_summary", 20, 100)?;
        let labels = GenerationSettings::read(values, "code_index.community_label", 10, 120)?;
        if summaries.is_none() && labels.is_none() {
            return Ok(None);
        }
        let Some(service) = hub.family.extension::<TextGenerationService>() else {
            tracing::warn!("Code index enrichment skipped: text generation is unavailable");
            return Ok(None);
        };
        Ok(Some(Self {
            service,
            summaries,
            labels,
            hub: hub.sync_hub(),
            runtime: Handle::current(),
            stop,
        }))
    }

    fn run(&self, ctx: &JobCtx, project_id: &str, root: &Path) {
        let active = || {
            ctx.checkpoint().is_ok() && !*self.stop.0.borrow() && self.stop.0.has_changed().is_ok()
        };
        if let Some(settings) = &self.summaries
            && active()
        {
            let outcome = summarize_project(
                &self.hub,
                project_id,
                root,
                settings.batch_size,
                active,
                |prompts| {
                    self.generate(ctx, settings, prompts, |service, request| async move {
                        service
                            .generate_result(request)
                            .await
                            .ok()
                            .map(|result| result.text)
                    })
                },
            );
            match outcome {
                Ok(report) => log::info!("Symbol summary batch for {project_id}: {report:?}"),
                Err(error) => tracing::warn!(
                    "Symbol summary batch for {project_id}: {}",
                    store_error(error).log_label()
                ),
            }
        }
        if let Some(settings) = &self.labels
            && active()
        {
            let profile = settings.request.profile.as_deref().unwrap_or("low");
            let outcome = label_project(
                &self.hub,
                project_id,
                settings.batch_size,
                profile,
                active,
                |prompts| {
                    self.generate(ctx, settings, prompts, |service, request| async move {
                        service.generate_json(request).await.ok()
                    })
                },
            );
            match outcome {
                Ok(report) => log::info!("Community label batch for {project_id}: {report:?}"),
                Err(error) => tracing::warn!(
                    "Community label batch for {project_id}: {}",
                    store_error(error).log_label()
                ),
            }
        }
    }

    fn generate<T: Send + 'static, F: Future<Output = Option<T>> + Send + 'static>(
        &self,
        ctx: &JobCtx,
        settings: &GenerationSettings,
        prompts: Vec<String>,
        generate: impl Fn(Arc<TextGenerationService>, TextGenerationRequest) -> F,
    ) -> Option<Vec<Option<T>>> {
        self.runtime.block_on(generate_batch(
            ctx.clone(),
            self.stop.clone(),
            prompts,
            settings.max_concurrency,
            |prompt| {
                let request = TextGenerationRequest {
                    prompt,
                    ..settings.request.clone()
                };
                generate(Arc::clone(&self.service), request)
            },
        ))
    }
}

async fn generate_batch<T: Send + 'static, F: Future<Output = Option<T>> + Send + 'static>(
    ctx: JobCtx,
    mut stop: NativeStop,
    prompts: Vec<String>,
    max_concurrency: usize,
    generate: impl Fn(String) -> F,
) -> Option<Vec<Option<T>>> {
    let mut results: Vec<_> = (0..prompts.len()).map(|_| None).collect();
    let mut pending = prompts.into_iter().enumerate();
    let mut running = JoinSet::new();
    let deadline = tokio::time::sleep(ctx.remaining());
    tokio::pin!(deadline);
    loop {
        if ctx.checkpoint().is_err() || *stop.0.borrow() {
            running.shutdown().await;
            return None;
        }
        while running.len() < max_concurrency {
            let Some((index, prompt)) = pending.next() else {
                break;
            };
            let future = generate(prompt);
            running.spawn(async move { (index, future.await) });
        }
        tokio::select! {
            biased;
            _ = stop.stopped() => break,
            _ = &mut deadline => break,
            next = running.join_next() => match next {
                Some(Ok((index, result))) => results[index] = result,
                Some(Err(_)) => tracing::warn!("Code index enrichment generation task failed"),
                None => return Some(results),
            },
        }
    }
    running.shutdown().await;
    None
}

#[cfg(test)]
mod lease_tests;

#[cfg(test)]
mod enrichment_tests {
    use super::*;
    use serde_json::json;
    use tokio::sync::watch;

    #[test]
    fn enrichment_reads_independent_flags_and_routes_active_generation_settings() {
        let values = Map::from_iter([
            ("code_index.symbol_summary.enabled".to_owned(), json!(false)),
            ("code_index.community_label.batch_size".to_owned(), json!(3)),
            (
                "code_index.community_label.max_concurrency".to_owned(),
                json!(4),
            ),
            (
                "code_index.community_label.max_tokens".to_owned(),
                json!(70),
            ),
            (
                "code_index.community_label.profile".to_owned(),
                json!("medium"),
            ),
            (
                "code_index.community_label.candidates".to_owned(),
                json!([{"candidate":"fixture/model","reasoning_effort":"low"}]),
            ),
        ]);
        assert!(
            GenerationSettings::read(&values, "code_index.symbol_summary", 20, 100)
                .unwrap()
                .is_none()
        );
        let label = GenerationSettings::read(&values, "code_index.community_label", 10, 120)
            .unwrap()
            .unwrap();
        assert_eq!(label.batch_size, 3);
        assert_eq!(label.max_concurrency, 4);
        assert_eq!(label.request.max_tokens, Some(70));
        assert_eq!(label.request.profile.as_deref(), Some("medium"));
        assert_eq!(
            label.request.caller.as_deref(),
            Some("code_index.community_label")
        );
        assert_eq!(
            label.request.candidates,
            [json!({"candidate":"fixture/model","reasoning_effort":"low"})]
        );
    }

    #[tokio::test]
    async fn enrichment_batches_bound_concurrency_and_keep_request_order() {
        let (_sender, receiver) = watch::channel(false);
        let mut fleet = JoinSet::new();
        let (events, mut started) = tokio::sync::mpsc::unbounded_channel();
        fleet.spawn(generate_batch(
            JobCtx::new(Duration::from_secs(5)),
            NativeStop(receiver),
            vec!["a".into(), "b".into(), "c".into()],
            2,
            move |prompt| {
                let (done, wait) = tokio::sync::oneshot::channel();
                events.send((prompt, done)).unwrap();
                async move { wait.await.unwrap() }
            },
        ));
        let (first, done_a) = started.recv().await.unwrap();
        let (second, done_b) = started.recv().await.unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("a", "b"));
        assert!(started.try_recv().is_err());
        done_b.send(Some("second")).unwrap();
        let (third, done_c) = started.recv().await.unwrap();
        assert_eq!(third, "c");
        done_c.send(None).unwrap();
        done_a.send(Some("first")).unwrap();
        assert_eq!(
            fleet.join_next().await.unwrap().unwrap(),
            Some(vec![Some("first"), Some("second"), None])
        );
    }

    #[tokio::test]
    async fn enrichment_deadline_aborts_generation_without_a_daemon_stop() {
        let (_sender, receiver) = watch::channel(false);
        let batch = generate_batch(
            JobCtx::new(Duration::from_millis(25)),
            NativeStop(receiver),
            vec!["a".into()],
            1,
            |_| std::future::pending::<Option<String>>(),
        );
        let result = tokio::time::timeout(Duration::from_secs(2), batch)
            .await
            .unwrap();
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn enrichment_drain_aborts_requests_and_discards_the_batch() {
        let (sender, receiver) = watch::channel(false);
        let (events, mut started) = tokio::sync::mpsc::unbounded_channel();
        let batch = tokio::spawn(generate_batch(
            JobCtx::new(Duration::from_secs(5)),
            NativeStop(receiver),
            vec!["a".into()],
            1,
            move |_| {
                let events = events.clone();
                async move {
                    let (done, wait) = tokio::sync::oneshot::channel::<Option<String>>();
                    events.send(done).unwrap();
                    wait.await.unwrap()
                }
            },
        ));
        let done = started.recv().await.unwrap();
        sender.send(true).unwrap();
        assert_eq!(batch.await.unwrap(), None);
        assert!(done.is_closed());
    }
}

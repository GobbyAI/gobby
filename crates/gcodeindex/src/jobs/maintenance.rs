//! The hourly code-index maintenance reindex: the per-project pass of
//! src/gobby/code_index/maintenance.py:103-251 with eligibility.py:60-86. Each pass walks the
//! machine's indexed projects; a live overlay is left to its own trigger, a stale selector is
//! reconciled, and an active project is reindexed by the installed `gcode index
//! --skip-if-locked` as a child under the per-project launch, gated by the gateway breaker.
//! The periodic driver owns the cadence: `step` runs one pass and asks for the interval as its
//! next delay, and [`MaintenanceSettings::first_delay`] keeps a boot from starting a reindex
//! at once. [`super::native`] registers it, dormant until the family's cut is active.
//!
//! With a [`MaintenanceSweep`] attached ([`MaintenanceJob::with_sweep`]), the pass also
//! sweeps orphaned projects first and again after reconciling an unregistered selector,
//! lists the graph's project namespaces once, and adopts the ones the hub does not know
//! (see [`super::maintenance_sweep`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_code::node::hub::job_maintenance::{self, ReconcileOutcome};
use gobby_code::node::hub::job_sync::{self, SyncHub};
use gobby_core::child::{
    Capture, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
};
use gobby_core::installed_set::{native_bin_dir, native_bin_name};
use gobby_core::periodic::NativeOutcome;
use gobby_core::project::code_index_id_for_root;
use serde_json::Value;

use super::breaker::SyncCircuitBreaker;
use super::child::{STDERR_CAP, STDOUT_CAP, classify, final_error_block, redact, run_child};
use super::maintenance_launch::LaunchLease;
use super::maintenance_sweep::{MaintenanceSweep, SweepPass, SweepReport};
use super::sync::{FailureKind, IndexedProject, ProjectionFailure, SharedBreaker, StoreError};
use super::sync_hub::{expand_root, store_error};
use super::{JobCtx, JobSpec};

/// The job and the setting its per-project index timeout comes from.
pub const MAINTENANCE: JobSpec = JobSpec {
    name: "code-index-maintenance",
    timeout_key: "code_index.maintenance_index_timeout_seconds",
};

/// What this machine may do with one indexed project (eligibility.py:15-22).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eligibility {
    /// A registered project whose checkout is here: reindex it.
    Active(PathBuf),
    /// A path-derived worktree or clone identity: its own trigger keeps it fresh.
    Overlay(PathBuf),
    /// No live registry row.
    Unregistered,
    /// A registered project whose root is unset or not a directory.
    MissingRoot,
    /// A root whose `.gobby/project.json` names another project.
    IdentityMismatch,
}

impl Eligibility {
    /// Python's kind name, which a reconcile records as its reason.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Active(_) => "active",
            Self::Overlay(_) => "overlay",
            Self::Unregistered => "unregistered",
            Self::MissingRoot => "missing_root",
            Self::IdentityMismatch => "identity_mismatch",
        }
    }
}

/// `resolve_indexed_project` (eligibility.py:60-86) over an already expanded root.
pub fn resolve_indexed_project(
    project_id: &str,
    root: Option<&Path>,
    exists: bool,
    deleted: bool,
) -> Eligibility {
    if !exists || deleted {
        if !deleted
            && let Some(root) = root.filter(|root| root.is_dir())
            && code_index_id_for_root(root) == project_id
        {
            return Eligibility::Overlay(root.to_path_buf());
        }
        return Eligibility::Unregistered;
    }
    match root {
        Some(root) if root.is_dir() => {
            if project_json_id(root).as_deref() == Some(project_id) {
                Eligibility::Active(root.to_path_buf())
            } else {
                Eligibility::IdentityMismatch
            }
        }
        _ => Eligibility::MissingRoot,
    }
}

/// `_project_json_id` (eligibility.py:88-105): a non-empty string `id`, else none.
fn project_json_id(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(".gobby").join("project.json")).ok()?;
    match serde_json::from_str::<Value>(&text).ok()?.get("id")? {
        Value::String(id) if !id.is_empty() => Some(id.clone()),
        _ => None,
    }
}

/// The settings each pass reads afresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaintenanceSettings {
    /// `code_index.maintenance_interval_seconds`.
    pub interval: Duration,
    /// `code_index.maintenance_index_timeout_seconds`.
    pub index_timeout: Duration,
}

impl MaintenanceSettings {
    /// The delay before the first pass: a whole interval, as Python waits before every pass.
    pub fn first_delay(&self) -> Duration {
        self.interval
    }
}

/// The hub rows the pass reads and reconciles.
pub trait MaintenanceStore: Send + Sync {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError>;
    /// `(exists, deleted)` for the project's registry row.
    fn registry_state(&self, project_id: &str) -> Result<(bool, bool), StoreError>;
    fn reconcile_stale_selector(
        &self,
        project_id: &str,
        reason: &str,
    ) -> Result<ReconcileOutcome, StoreError>;
    fn purge_missing_project(&self, project_id: &str) -> Result<(), StoreError>;
}

/// Opens a project's managed launch: the lease whose environment its `gcode` child runs under.
/// The grant-issuing implementation is [`super::maintenance_launch::ManagedMaintenanceLaunch`].
/// The environment carries grant material: it goes to the child only and is never logged. The
/// caller releases the lease once the child has exited.
pub trait MaintenanceLaunch: Send + Sync {
    fn open(&self, project_id: &str, timeout: Duration) -> Result<LaunchLease, String>;
}

/// How one reindex ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reindex {
    Indexed,
    /// Exit 3: another run holds the index lock.
    Busy,
    Failed(ProjectionFailure),
}

/// Reindexes one project root.
pub trait Reindexer: Send + Sync {
    fn reindex(&self, root: &Path, env: &ProviderEnvironment, timeout: Duration) -> Reindex;
}

/// Runs the installed `gcode index --project <root> --skip-if-locked`
/// (gcode_gateway.py:429-444).
pub struct GcodeCliReindexer {
    binary: PathBuf,
}

impl GcodeCliReindexer {
    pub fn new(binary: PathBuf) -> Self {
        Self { binary }
    }

    /// The installed `gcode`, `None` without a home.
    pub fn installed() -> Option<Self> {
        Some(Self::new(native_bin_dir()?.join(native_bin_name("gcode"))))
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }
}

impl Reindexer for GcodeCliReindexer {
    /// A config-unavailable failure is read from stderr before exit 3, as
    /// gcode_gateway.py:752-765 raises it before the caller reads the exit status.
    fn reindex(&self, root: &Path, env: &ProviderEnvironment, timeout: Duration) -> Reindex {
        let failed = |kind, detail: String| Reindex::Failed(ProjectionFailure::new(kind, detail));
        let Ok(cwd) = std::env::current_dir() else {
            return failed(
                FailureKind::Unavailable,
                "the daemon has no working directory".into(),
            );
        };
        let child = ChildSpec::new(self.binary.as_os_str(), cwd)
            .args([
                "index".into(),
                "--project".into(),
                root.as_os_str().to_owned(),
                "--skip-if-locked".into(),
            ])
            .env(
                std::env::vars_os().collect(),
                EnvPolicy::Inherit {
                    remove: &[],
                    overlay: env.clone(),
                },
            );
        let spec = RunSpec {
            child,
            stdin: None,
            stdout: Capture::Head(STDOUT_CAP),
            stderr: Capture::Tail(STDERR_CAP),
            leader_exit: LeaderExit::AwaitEof,
        };
        let (code, capture) = match run_child(&self.binary, spec, timeout) {
            RunOutcome::Exited { code, capture, .. } => (code, capture),
            RunOutcome::Signaled {
                signal, capture, ..
            } => (-signal, capture),
            RunOutcome::TimedOut { capture, .. } => {
                let stderr = String::from_utf8_lossy(&capture.stderr);
                let block = final_error_block(stderr.trim());
                let mut detail = format!("gcode index timed out after {timeout:?}");
                if !block.is_empty() {
                    detail = format!("{detail}; stderr tail: {block}");
                }
                return failed(FailureKind::Timeout, redact(&detail));
            }
            RunOutcome::SpawnFailed(error) => {
                return failed(
                    FailureKind::Unavailable,
                    redact(&format!("gcode could not run: {error}")),
                );
            }
            RunOutcome::Cancelled { .. } | RunOutcome::StageUnmet { .. } => {
                return failed(
                    FailureKind::Command,
                    "gcode index was stopped before it finished".into(),
                );
            }
        };
        if code == 0 {
            return Reindex::Indexed;
        }
        let failure = classify(
            code,
            &String::from_utf8_lossy(&capture.stdout),
            &String::from_utf8_lossy(&capture.stderr),
        );
        if code == 3 && failure.kind != FailureKind::ConfigUnavailable {
            Reindex::Busy
        } else {
            Reindex::Failed(failure)
        }
    }
}

/// A projection clear for one project id, failing with its error text;
/// [`super::native`] supplies the in-process clear.
pub type ProjectionClear = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// The machine's maintenance rows on the hub.
pub struct HubMaintenanceStore {
    hub: SyncHub,
    home: Option<PathBuf>,
    clear: ProjectionClear,
}

impl HubMaintenanceStore {
    /// `home` expands a `~` root, as the sync store's does.
    pub fn new(hub: SyncHub, home: Option<PathBuf>, clear: ProjectionClear) -> Self {
        Self { hub, home, clear }
    }
}

impl MaintenanceStore for HubMaintenanceStore {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        let projects = self
            .hub
            .read(job_sync::list_projects)
            .map_err(store_error)?;
        Ok(projects
            .into_iter()
            .map(|project| IndexedProject {
                id: project.id,
                root: project
                    .root_path
                    .map(|root| expand_root(&root, self.home.as_deref())),
            })
            .collect())
    }

    fn registry_state(&self, project_id: &str) -> Result<(bool, bool), StoreError> {
        self.hub
            .read(|conn, _machine| job_maintenance::registry_state(conn, project_id))
            .map_err(store_error)
    }

    /// The clear's error text is redacted before the reconcile logs it.
    fn reconcile_stale_selector(
        &self,
        project_id: &str,
        reason: &str,
    ) -> Result<ReconcileOutcome, StoreError> {
        let (exists, _) = self.registry_state(project_id)?;
        let error = if exists {
            self.hub.admit().map_err(store_error)?;
            (self.clear)(project_id).err().map(|error| redact(&error))
        } else {
            None
        };
        self.hub
            .with(|conn, machine| {
                job_maintenance::finish_reconcile(conn, machine, project_id, reason, error)
            })
            .map_err(store_error)
    }

    fn purge_missing_project(&self, project_id: &str) -> Result<(), StoreError> {
        self.hub
            .with(|conn, machine| job_sync::purge_project(conn, machine, project_id))
            .map(drop)
            .map_err(store_error)
    }
}

/// What one pass did, by project id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassReport {
    pub overlays: Vec<String>,
    /// `(project, reason, outcome)` for each stale selector.
    pub reconciled: Vec<(String, &'static str, ReconcileOutcome)>,
    pub reindexed: Vec<String>,
    pub busy: Vec<String>,
    /// Active projects the breaker, or a missing launch or reindexer, kept from a reindex.
    pub not_attempted: Vec<String>,
    pub failed: Vec<String>,
    pub purged: Vec<String>,
    /// The orphan sweep and graph adoption; empty without a sweep attached.
    pub sweep: SweepReport,
}

/// Why a pass stopped.
#[derive(Debug)]
pub enum MaintenanceError {
    Store(StoreError),
    Interrupted(super::Interrupted),
}

impl From<StoreError> for MaintenanceError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// The long-lived maintenance job. The breaker is the gateway breaker the daemon shares.
pub struct MaintenanceJob {
    store: Arc<dyn MaintenanceStore>,
    launch: Option<Arc<dyn MaintenanceLaunch>>,
    reindexer: Option<Arc<dyn Reindexer>>,
    breaker: SharedBreaker,
    sweep: Option<MaintenanceSweep>,
    enrich: Option<Box<EnrichProject>>,
}

type EnrichProject = dyn Fn(&JobCtx, &str, &Path) + Send + Sync;

impl MaintenanceJob {
    pub fn new(
        store: Arc<dyn MaintenanceStore>,
        launch: Option<Arc<dyn MaintenanceLaunch>>,
        reindexer: Option<Arc<dyn Reindexer>>,
        breaker: SharedBreaker,
    ) -> Self {
        Self {
            store,
            launch,
            reindexer,
            breaker,
            sweep: None,
            enrich: None,
        }
    }

    /// Supplies the enrichment stage that follows reindexing for an active project.
    pub fn with_enrichment(
        mut self,
        enrich: impl Fn(&JobCtx, &str, &Path) + Send + Sync + 'static,
    ) -> Self {
        self.enrich = Some(Box::new(enrich));
        self
    }

    /// Attach the orphan sweep and graph adoption to every pass.
    pub fn with_sweep(mut self, sweep: MaintenanceSweep) -> Self {
        self.sweep = Some(sweep);
        self
    }

    /// One pass over the machine's indexed projects (maintenance.py:103-245).
    pub fn pass(
        &self,
        ctx: &JobCtx,
        settings: &MaintenanceSettings,
    ) -> Result<PassReport, MaintenanceError> {
        let launch = self.launch.as_deref();
        let mut report = PassReport::default();
        let mut sweep_pass = match &self.sweep {
            Some(sweep) => {
                Some(sweep.begin(ctx, launch, settings.index_timeout, &mut report.sweep)?)
            }
            None => None,
        };
        let projects = self.store.list_projects()?;
        if self.reindexer.is_none() {
            log::warn!("gcode unavailable; skipping maintenance index. Run `gobby install`.");
        } else if self.launch.is_none() {
            log::error!("Maintenance reindex skipped: launch factory is not configured");
        }
        let mut active_local_ids = Vec::new();
        for project in projects {
            ctx.checkpoint().map_err(MaintenanceError::Interrupted)?;
            let (exists, deleted) = self.store.registry_state(&project.id)?;
            match resolve_indexed_project(&project.id, project.root.as_deref(), exists, deleted) {
                Eligibility::Overlay(_) => report.overlays.push(project.id),
                Eligibility::Active(root) => {
                    let purged_before = report.purged.len();
                    self.reindex_active(
                        project.id.clone(),
                        &root,
                        settings,
                        sweep_pass.as_mut(),
                        &mut report,
                    )?;
                    if let Some(enrich) = &self.enrich
                        && report.purged.len() == purged_before
                    {
                        ctx.checkpoint().map_err(MaintenanceError::Interrupted)?;
                        enrich(ctx, &project.id, &root);
                        ctx.checkpoint().map_err(MaintenanceError::Interrupted)?;
                    }
                    active_local_ids.push(project.id);
                }
                stale => {
                    let reason = stale.kind();
                    let outcome = self.store.reconcile_stale_selector(&project.id, reason)?;
                    if outcome == ReconcileOutcome::Reconciled {
                        log::info!(
                            "Reconciled stale code-index selector {} ({reason})",
                            project.id
                        );
                    }
                    report.reconciled.push((project.id, reason, outcome));
                    if let (Some(sweep), Some(pass)) = (&self.sweep, &sweep_pass)
                        && outcome == ReconcileOutcome::Reconciled
                        && matches!(stale, Eligibility::Unregistered)
                    {
                        sweep.after_unregistered_reconcile(ctx, pass, launch, &mut report.sweep)?;
                    }
                }
            }
        }
        if let (Some(sweep), Some(pass)) = (&self.sweep, sweep_pass) {
            sweep.finish(
                ctx,
                pass,
                launch,
                &self.breaker,
                &active_local_ids,
                &mut report.sweep,
            )?;
        }
        Ok(report)
    }

    /// maintenance.py:170-215. The launch's environment goes only to the child. A reindex
    /// that ran, busy or failed, lists the graph under the same launch when this pass has
    /// yet to; a refused launch, unreachable daemon config or a `gcode` that could not run
    /// does not (maintenance.py:180-188, gcode_gateway.py:752-765).
    fn reindex_active(
        &self,
        project_id: String,
        root: &Path,
        settings: &MaintenanceSettings,
        sweep_pass: Option<&mut SweepPass>,
        report: &mut PassReport,
    ) -> Result<(), StoreError> {
        let (Some(launch), Some(reindexer)) = (&self.launch, &self.reindexer) else {
            report.not_attempted.push(project_id);
            return Ok(());
        };
        if !self.breaker().should_attempt() {
            report.not_attempted.push(project_id);
            return Ok(());
        }
        let outcome = match launch.open(&project_id, settings.index_timeout) {
            Ok(lease) => {
                let env = lease.env();
                let outcome = reindexer.reindex(root, env, settings.index_timeout);
                let ran = !matches!(
                    &outcome,
                    Reindex::Failed(failure) if matches!(
                        failure.kind,
                        FailureKind::ConfigUnavailable | FailureKind::Unavailable
                    )
                );
                if let (Some(sweep), Some(pass)) = (&self.sweep, sweep_pass)
                    && ran
                    && pass.listing_pending
                {
                    sweep.list_through_root(pass, root, env);
                }
                if let Err(error) = lease.release() {
                    log::warn!("Maintenance reindex for {project_id}: {error}");
                }
                outcome
            }
            Err(_) => {
                self.breaker().record_inconclusive();
                log::error!(
                    "Maintenance reindex failed for {project_id}: its launch could not be opened"
                );
                report.failed.push(project_id);
                return Ok(());
            }
        };
        let failure = match outcome {
            Reindex::Failed(failure) if failure.kind == FailureKind::ConfigUnavailable => {
                self.breaker().record_failure();
                log::warn!(
                    "Maintenance reindex for {project_id}: daemon config unavailable: {}",
                    failure.detail
                );
                report.failed.push(project_id);
                return Ok(());
            }
            Reindex::Failed(failure) if failure.kind == FailureKind::Unavailable => {
                self.breaker().record_inconclusive();
                log::error!(
                    "Maintenance reindex failed for {project_id}: {}",
                    failure.detail
                );
                report.failed.push(project_id);
                return Ok(());
            }
            Reindex::Indexed => {
                self.breaker().record_success();
                report.reindexed.push(project_id);
                return Ok(());
            }
            Reindex::Busy => {
                self.breaker().record_success();
                log::debug!("Maintenance reindex skipped for {project_id} (index lock busy)");
                report.busy.push(project_id);
                return Ok(());
            }
            Reindex::Failed(failure) => failure,
        };
        self.breaker().record_success();
        match failure.kind {
            FailureKind::ProjectNotFound => {
                self.store.purge_missing_project(&project_id)?;
                report.purged.push(project_id);
            }
            FailureKind::Timeout => {
                log::error!(
                    "Maintenance reindex timed out for {project_id}: {}",
                    failure.detail
                );
                report.failed.push(project_id);
            }
            _ => {
                log::error!(
                    "Maintenance reindex failed for {project_id}: {}",
                    failure.detail
                );
                report.failed.push(project_id);
            }
        }
        Ok(())
    }

    fn breaker(&self) -> MutexGuard<'_, SyncCircuitBreaker> {
        self.breaker.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One driver step: a pass, with the interval as the next delay. A failed pass is
    /// logged and reported, as Python's loop logs it and waits for the next interval.
    pub fn step(&self, ctx: &JobCtx, settings: &MaintenanceSettings) -> NativeOutcome {
        let outcome = |ok, error, count| NativeOutcome {
            ok,
            error,
            next_delay: Some(settings.interval),
            count,
        };
        match self.pass(ctx, settings) {
            Ok(report) => outcome(true, None, Some(report.reindexed.len() as u64)),
            Err(MaintenanceError::Store(error)) => {
                log::error!("Code index maintenance error: {error}");
                outcome(
                    false,
                    Some(format!("Code index maintenance error: {error}")),
                    None,
                )
            }
            Err(MaintenanceError::Interrupted(interrupted)) => outcome(
                false,
                Some(format!(
                    "Code index maintenance pass interrupted: {interrupted:?}"
                )),
                None,
            ),
        }
    }
}

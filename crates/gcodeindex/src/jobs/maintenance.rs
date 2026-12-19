//! The hourly code-index maintenance reindex: the per-project pass of
//! src/gobby/code_index/maintenance.py:103-251 with eligibility.py:60-86. Each pass walks the
//! machine's indexed projects; a live overlay is left to its own trigger, a stale selector is
//! reconciled, and an active project is reindexed by the installed `gcode index
//! --skip-if-locked` as a child under the per-project launch, gated by the gateway breaker.
//! The periodic driver owns the cadence: `step` runs one pass and asks for the interval as its
//! next delay, and [`MaintenanceSettings::first_delay`] keeps a boot from starting a reindex
//! at once. Dormant: no periodic step registers it until the family is activated.
//!
//! Not in this pass yet (pair 4b): the pending projection cleanup retries, the orphaned
//! project sweep, which Python also ran after reconciling an unregistered selector, and the
//! graph-project listing and adoption.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_code::node::hub::job_maintenance::ReconcileOutcome;
use gobby_code::node::hub::job_sync::SyncHub;
use gobby_core::child::ProviderEnvironment;
use gobby_core::periodic::NativeOutcome;

use super::sync::{IndexedProject, ProjectionFailure, SharedBreaker, StoreError};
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
        todo!("4958: Eligibility::kind")
    }
}

/// `resolve_indexed_project` (eligibility.py:60-86) over an already expanded root.
pub fn resolve_indexed_project(
    _project_id: &str,
    _root: Option<&Path>,
    _exists: bool,
    _deleted: bool,
) -> Eligibility {
    todo!("4958: resolve_indexed_project")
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
        todo!("4958: first_delay")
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

/// Opens a project's managed launch: the environment its `gcode` child runs under. The
/// grant-issuing implementation is wired with the job's registration.
pub trait MaintenanceLaunch: Send + Sync {
    fn open(&self, project_id: &str, timeout: Duration) -> Result<ProviderEnvironment, String>;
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

/// Runs the installed `gcode index --project <root> --skip-if-locked`.
pub struct GcodeCliReindexer {
    binary: PathBuf,
}

impl GcodeCliReindexer {
    pub fn new(binary: PathBuf) -> Self {
        Self { binary }
    }

    /// The installed `gcode`, `None` without a home.
    pub fn installed() -> Option<Self> {
        todo!("4958: installed")
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }
}

impl Reindexer for GcodeCliReindexer {
    fn reindex(&self, _root: &Path, _env: &ProviderEnvironment, _timeout: Duration) -> Reindex {
        todo!("4958: GcodeCliReindexer::reindex")
    }
}

/// A projection clear for one project id, failing with its error text; the in-process clear
/// is wired with the job's registration.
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
        let _ = (&self.hub, &self.home, &self.clear);
        todo!("4958: HubMaintenanceStore::list_projects")
    }

    fn registry_state(&self, _project_id: &str) -> Result<(bool, bool), StoreError> {
        todo!("4958: HubMaintenanceStore::registry_state")
    }

    fn reconcile_stale_selector(
        &self,
        _project_id: &str,
        _reason: &str,
    ) -> Result<ReconcileOutcome, StoreError> {
        todo!("4958: HubMaintenanceStore::reconcile_stale_selector")
    }

    fn purge_missing_project(&self, _project_id: &str) -> Result<(), StoreError> {
        todo!("4958: HubMaintenanceStore::purge_missing_project")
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
}

/// Why a pass stopped.
#[derive(Debug)]
pub enum MaintenanceError {
    Store(StoreError),
    Interrupted(super::Interrupted),
}

/// The long-lived maintenance job. The breaker is the gateway breaker the daemon shares.
pub struct MaintenanceJob {
    store: Arc<dyn MaintenanceStore>,
    launch: Option<Arc<dyn MaintenanceLaunch>>,
    reindexer: Option<Arc<dyn Reindexer>>,
    breaker: SharedBreaker,
}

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
        }
    }

    /// One pass over the machine's indexed projects (maintenance.py:103-245).
    pub fn pass(
        &self,
        _ctx: &JobCtx,
        _settings: &MaintenanceSettings,
    ) -> Result<PassReport, MaintenanceError> {
        let _ = (&self.store, &self.launch, &self.reindexer, &self.breaker);
        todo!("4958: MaintenanceJob::pass")
    }

    /// One driver step: a pass, with the interval as the next delay. A failed pass is
    /// logged and reported, as Python's loop logs it and waits for the next interval.
    pub fn step(&self, _ctx: &JobCtx, _settings: &MaintenanceSettings) -> NativeOutcome {
        todo!("4958: MaintenanceJob::step")
    }
}

//! The orphaned-project sweep and the graph-project adoption of the hourly maintenance pass:
//! `_sweep_orphaned_index_projects`, `_list_graph_projects*` and
//! `_adopt_unknown_graph_projects` (src/gobby/code_index/maintenance.py:130-133, :180-190,
//! :240-337, :376, :380-482) over the hub rows of `_storage/projects.py:99-260`.
//!
//! Scope is the whole hub, as in Python: an orphan is an indexed project that no machine
//! selects and no registry row owns. That predicate is the bound. `gcode ... --orphan-only`
//! checks it again under the exclusive project lock before it clears anything, and the purge
//! checks it again in its own transaction, so a project that comes back alive is skipped.
//!
//! Each clear and each graph listing runs the installed `gcode` as a child under the
//! project's own managed launch ([`MaintenanceLaunch`]): the orphan check accepts only a
//! maintenance grant for that exact project. Every argument value is passed as
//! `--flag=<value>`. The launch's environment goes to the child only and is never logged.
//! Without a launch or a `gcode`, the sweep does nothing at all.
//!
//! Not ported: Python's pending projection cleanup retries (maintenance.py:485-569), a
//! deliberate difference of the code-index family plan (.gobby/plans/code-index-family.md
//! :4203-4207, :4256-4258; P9's migration 470 drops the table), and the maintenance log file
//! (`log_gcode_maintenance_exception`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use gobby_code::node::hub::job_maintenance::PurgeCounts;
use gobby_code::node::hub::job_sync::SyncHub;
use gobby_core::child::ProviderEnvironment;
use gobby_core::installed_set::{native_bin_dir, native_bin_name};

use super::maintenance::MaintenanceLaunch;
use super::sync::{ProjectionFailure, SharedBreaker, StoreError};

/// How long a sweep or listing launch may take to open (maintenance.py `timeout_seconds=60`).
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(60);
/// A `gcode graph clear` or `graph projects` child (gcode_gateway.py:178 default).
pub const GRAPH_TIMEOUT: Duration = Duration::from_secs(30);
/// A `gcode vector clear` child (gcode_gateway.py:179 rebuild timeout).
pub const VECTOR_TIMEOUT: Duration = Duration::from_secs(120);

/// Which projection stores are enabled (`code_index.graph_enabled`,
/// `code_index.embedding_enabled`), read afresh each pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectionStores {
    pub graph: bool,
    pub embedding: bool,
}

/// Reads the enabled stores at the start of each pass.
pub type StoresReader = Arc<dyn Fn() -> ProjectionStores + Send + Sync>;

/// The daemon's own graph namespace read, used when no launch was admitted for a listing
/// (`_list_graph_namespaces_in_daemon`, maintenance.py:299-310).
pub type NamespaceLister = Arc<dyn Fn() -> Result<Vec<String>, String> + Send + Sync>;

/// The hub rows the sweep reads and deletes. Every read is hub-wide.
pub trait SweepStore: Send + Sync {
    /// `list_orphaned_index_projects`.
    fn orphans(&self) -> Result<Vec<String>, StoreError>;
    /// `purge_index_project`: `None` when the project came back alive.
    fn purge_orphan(&self, project_id: &str) -> Result<Option<PurgeCounts>, StoreError>;
    /// `graph_listing_maintenance_targets`.
    fn graph_listing_targets(&self, active_local_ids: &[String])
    -> Result<Vec<String>, StoreError>;
    /// `adopt_unknown_graph_projects`: the ids adopted.
    fn adopt_graph_projects(&self, project_ids: &[String]) -> Result<Vec<String>, StoreError>;
}

/// How one orphan-only clear ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClearOutcome {
    Cleared,
    /// `code_project_no_longer_orphaned`: the project came back alive and nothing was cleared.
    NoLongerOrphaned,
    Failed(ProjectionFailure),
}

/// Where a graph listing reads the graph through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListTarget<'a> {
    /// An active project's checkout: `--project=<root>`.
    Root(&'a Path),
    /// A maintenance target with no checkout: `--project-id=<id>`.
    ProjectId(&'a str),
}

/// The `gcode` children the sweep runs, each under the given launch environment.
pub trait SweepCommands: Send + Sync {
    /// `gcode graph clear --project-id=<id> --orphan-only --format json`.
    fn graph_clear_orphan(&self, project_id: &str, env: &ProviderEnvironment) -> ClearOutcome;
    /// `gcode vector clear --project-id=<id> --drop-collection --orphan-only --format json`.
    fn vector_clear_orphan(&self, project_id: &str, env: &ProviderEnvironment) -> ClearOutcome;
    /// `gcode graph projects (--project=<root> | --project-id=<id>) --format json`: the
    /// payload's `project_ids` string list.
    fn graph_projects(
        &self,
        target: ListTarget<'_>,
        env: &ProviderEnvironment,
    ) -> Result<Vec<String>, ProjectionFailure>;
}

/// Runs the installed `gcode` for [`SweepCommands`].
pub struct GcodeCliSweepCommands {
    binary: PathBuf,
}

impl GcodeCliSweepCommands {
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

impl SweepCommands for GcodeCliSweepCommands {
    fn graph_clear_orphan(&self, project_id: &str, env: &ProviderEnvironment) -> ClearOutcome {
        let _ = (project_id, env);
        todo!("4968")
    }

    fn vector_clear_orphan(&self, project_id: &str, env: &ProviderEnvironment) -> ClearOutcome {
        let _ = (project_id, env);
        todo!("4968")
    }

    fn graph_projects(
        &self,
        target: ListTarget<'_>,
        env: &ProviderEnvironment,
    ) -> Result<Vec<String>, ProjectionFailure> {
        let _ = (target, env);
        todo!("4968")
    }
}

/// The sweep's hub rows.
pub struct HubSweepStore {
    hub: SyncHub,
}

impl HubSweepStore {
    pub fn new(hub: SyncHub) -> Self {
        Self { hub }
    }
}

impl SweepStore for HubSweepStore {
    fn orphans(&self) -> Result<Vec<String>, StoreError> {
        let _ = &self.hub;
        todo!("4968")
    }

    fn purge_orphan(&self, project_id: &str) -> Result<Option<PurgeCounts>, StoreError> {
        let _ = project_id;
        todo!("4968")
    }

    fn graph_listing_targets(
        &self,
        active_local_ids: &[String],
    ) -> Result<Vec<String>, StoreError> {
        let _ = active_local_ids;
        todo!("4968")
    }

    fn adopt_graph_projects(&self, project_ids: &[String]) -> Result<Vec<String>, StoreError> {
        let _ = project_ids;
        todo!("4968")
    }
}

/// What the sweep and the adoption did in one pass, by project id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub purged: Vec<String>,
    /// Orphans whose clear or purge found them alive again: skipped.
    pub revived: Vec<String>,
    /// Orphans cleared while a projection store is disabled: kept for a later pass.
    pub kept: Vec<String>,
    /// Orphans whose launch, clear or purge failed: kept for a later pass.
    pub failed: Vec<String>,
    pub adopted: Vec<String>,
}

/// The sweep a [`super::maintenance::MaintenanceJob`] runs when one is attached.
pub struct MaintenanceSweep {
    store: Arc<dyn SweepStore>,
    commands: Option<Arc<dyn SweepCommands>>,
    stores: StoresReader,
    lister: Option<NamespaceLister>,
}

impl MaintenanceSweep {
    /// `commands` is `None` when `gcode` is not installed; `lister` is the daemon's own
    /// namespace read, `None` when the daemon has none.
    pub fn new(
        store: Arc<dyn SweepStore>,
        commands: Option<Arc<dyn SweepCommands>>,
        stores: StoresReader,
        lister: Option<NamespaceLister>,
    ) -> Self {
        Self {
            store,
            commands,
            stores,
            lister,
        }
    }

    /// Start of a pass (maintenance.py:116, :130-133): read the enabled stores and sweep the
    /// orphans. The graph is listed this pass only when the graph store is enabled and the
    /// sweep has a launch and a `gcode`.
    pub(super) fn begin(
        &self,
        launch: Option<&dyn MaintenanceLaunch>,
        report: &mut SweepReport,
    ) -> Result<SweepPass, StoreError> {
        let _ = (&self.store, &self.commands, &self.stores, launch, report);
        todo!("4968")
    }

    /// After a stale selector with no registry row was reconciled (maintenance.py:370-376):
    /// its last selector may be gone, so sweep again.
    pub(super) fn after_unregistered_reconcile(
        &self,
        pass: &SweepPass,
        launch: Option<&dyn MaintenanceLaunch>,
        report: &mut SweepReport,
    ) -> Result<(), StoreError> {
        let _ = (&pass.stores, &pass.listed, launch, report);
        todo!("4968")
    }

    /// `_list_graph_projects` (maintenance.py:186-188, :313-326): once per pass, through an
    /// active project's checkout and under the launch its reindex ran under. Any failure
    /// lists none and still uses up this pass's listing.
    pub(super) fn list_through_root(
        &self,
        pass: &mut SweepPass,
        root: &Path,
        env: &ProviderEnvironment,
    ) {
        let _ = (pass, root, env);
        todo!("4968")
    }

    /// End of a pass (maintenance.py:240-243): when no active project listed the graph,
    /// `_list_graph_projects_without_root` (:246-296) lists it, every active project here
    /// excluded from its targets; then `_adopt_unknown_graph_projects` (:329-337) adopts the
    /// listed ids and sweeps again when any was adopted.
    pub(super) fn finish(
        &self,
        pass: SweepPass,
        launch: Option<&dyn MaintenanceLaunch>,
        breaker: &SharedBreaker,
        active_local_ids: &[String],
        report: &mut SweepReport,
    ) -> Result<(), StoreError> {
        let _ = (
            &self.lister,
            pass,
            launch,
            breaker,
            active_local_ids,
            report,
        );
        todo!("4968")
    }
}

/// One pass's sweep state.
#[derive(Debug, Default)]
pub(super) struct SweepPass {
    stores: ProjectionStores,
    /// The graph is still to be listed this pass.
    pub(super) listing_pending: bool,
    listed: Vec<String>,
}

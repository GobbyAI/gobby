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
//! :4203-4207, :4256-4258; P9's migration 470 drops the table).
//!
//! A failed orphan launch, clear or purge is also recorded in the maintenance log file when
//! one is attached ([`MaintenanceSweep::with_log`], [`super::maintenance_log`]).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gobby_code::node::hub::job_maintenance;
pub use gobby_code::node::hub::job_maintenance::PurgeCounts;
use gobby_code::node::hub::job_sync::SyncHub;
use gobby_core::child::{
    Capture, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
    run_blocking,
};
use gobby_core::installed_set::{native_bin_dir, native_bin_name};
use serde_json::Value;

use super::JobCtx;
use super::child::{
    STDERR_CAP, STDOUT_CAP, classify, deadline, final_error_block, redact, typed_error,
};
use super::maintenance::{MaintenanceError, MaintenanceLaunch};
use super::maintenance_log::{LoggedFailure, MaintenanceEvent, MaintenanceLog};
use super::sync::{FailureKind, ProjectionFailure, SharedBreaker, StoreError};
use super::sync_hub::store_error;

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
    Deferred,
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
    fn graph_clear_orphan(
        &self,
        project_id: &str,
        env: &ProviderEnvironment,
        cutoff: SystemTime,
        cleanup_cutoff: SystemTime,
    ) -> ClearOutcome;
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

/// The longest child detail a sweep log line carries.
const LOG_DETAIL_CAP: usize = 512;

/// A failure's detail for a log line: the adapter already redacted it; this caps it.
fn shown(failure: &ProjectionFailure) -> &str {
    let detail = failure.detail.as_str();
    if detail.len() <= LOG_DETAIL_CAP {
        return detail;
    }
    let mut end = LOG_DETAIL_CAP;
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    &detail[..end]
}

/// Why a sweep child did not exit 0.
enum ChildError {
    /// `code_project_no_longer_orphaned`: the orphan check found the project alive.
    NoLongerOrphaned,
    Failed(ProjectionFailure),
}

impl GcodeCliSweepCommands {
    /// Runs `gcode <args> --format json` under `env`: its stdout on exit 0, else why not,
    /// redacted. The launch's environment goes to the child only.
    fn run(
        &self,
        verb: &str,
        args: Vec<OsString>,
        env: &ProviderEnvironment,
        timeout: Duration,
    ) -> Result<String, ChildError> {
        let failed =
            |kind, detail: String| Err(ChildError::Failed(ProjectionFailure::new(kind, detail)));
        let Ok(cwd) = std::env::current_dir() else {
            return failed(
                FailureKind::Unavailable,
                "the daemon has no working directory".into(),
            );
        };
        let mut argv = args;
        argv.extend(["--format".into(), "json".into()]);
        let child = ChildSpec::new(self.binary.as_os_str(), cwd).args(argv).env(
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
        let (code, capture) = match run_blocking(spec, deadline(timeout)) {
            RunOutcome::Exited { code, capture, .. } => (code, capture),
            RunOutcome::Signaled {
                signal, capture, ..
            } => (-signal, capture),
            RunOutcome::TimedOut { .. } => {
                return failed(
                    FailureKind::Timeout,
                    format!("gcode {verb} timed out after {timeout:?}"),
                );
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
                    format!("gcode {verb} was stopped before it finished"),
                );
            }
        };
        let stdout = String::from_utf8_lossy(&capture.stdout).into_owned();
        if code == 0 {
            return Ok(stdout);
        }
        let stderr = String::from_utf8_lossy(&capture.stderr);
        if typed_error(final_error_block(stderr.trim())).as_deref()
            == Some("code_project_no_longer_orphaned")
        {
            return Err(ChildError::NoLongerOrphaned);
        }
        Err(ChildError::Failed(classify(code, &stdout, &stderr)))
    }

    /// An orphan-only clear: exit 0 with no `"success": false` in its JSON is a clear.
    fn clear(
        &self,
        verb: &str,
        args: Vec<OsString>,
        env: &ProviderEnvironment,
        timeout: Duration,
    ) -> ClearOutcome {
        let stdout = match self.run(verb, args, env, timeout) {
            Ok(stdout) => stdout,
            Err(ChildError::NoLongerOrphaned) => return ClearOutcome::NoLongerOrphaned,
            Err(ChildError::Failed(failure)) => return ClearOutcome::Failed(failure),
        };
        match serde_json::from_str::<Value>(stdout.trim()) {
            Ok(Value::Object(payload))
                if verb == "graph clear"
                    && payload.get("success").and_then(Value::as_bool) == Some(false)
                    && payload.get("code").and_then(Value::as_str)
                        == Some("code_graph_cleanup_deferred") =>
            {
                ClearOutcome::Deferred
            }
            Ok(Value::Object(payload))
                if payload.get("success").and_then(Value::as_bool) != Some(false) =>
            {
                ClearOutcome::Cleared
            }
            Ok(Value::Object(payload)) => {
                let error = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no error given");
                ClearOutcome::Failed(ProjectionFailure::new(
                    FailureKind::Command,
                    redact(&format!("gcode {verb} reported failure: {error}")),
                ))
            }
            _ => ClearOutcome::Failed(ProjectionFailure::new(
                FailureKind::Command,
                format!("gcode {verb} printed no JSON object"),
            )),
        }
    }
}

impl SweepCommands for GcodeCliSweepCommands {
    fn graph_clear_orphan(
        &self,
        project_id: &str,
        env: &ProviderEnvironment,
        cutoff: SystemTime,
        cleanup_cutoff: SystemTime,
    ) -> ClearOutcome {
        let (Ok(epoch_cutoff), Ok(epoch_cleanup_cutoff)) = (
            cutoff.duration_since(UNIX_EPOCH),
            cleanup_cutoff.duration_since(UNIX_EPOCH),
        ) else {
            return ClearOutcome::Deferred;
        };
        if cutoff <= SystemTime::now()
            || epoch_cutoff.as_millis() >= epoch_cleanup_cutoff.as_millis()
        {
            return ClearOutcome::Deferred;
        }
        let mut env = env.clone();
        env.insert(
            "GOBBY_GCODE_ORPHAN_GRAPH_DEADLINE_MS".into(),
            epoch_cutoff.as_millis().to_string().into(),
        );
        env.insert(
            "GOBBY_GCODE_ORPHAN_GRAPH_CLEANUP_DEADLINE_MS".into(),
            epoch_cleanup_cutoff.as_millis().to_string().into(),
        );
        let args = vec![
            "graph".into(),
            "clear".into(),
            format!("--project-id={project_id}").into(),
            "--orphan-only".into(),
        ];
        self.clear("graph clear", args, &env, GRAPH_TIMEOUT)
    }

    fn vector_clear_orphan(&self, project_id: &str, env: &ProviderEnvironment) -> ClearOutcome {
        let args = vec![
            "vector".into(),
            "clear".into(),
            format!("--project-id={project_id}").into(),
            "--drop-collection".into(),
            "--orphan-only".into(),
        ];
        self.clear("vector clear", args, env, VECTOR_TIMEOUT)
    }

    fn graph_projects(
        &self,
        target: ListTarget<'_>,
        env: &ProviderEnvironment,
    ) -> Result<Vec<String>, ProjectionFailure> {
        let flag = match target {
            ListTarget::Root(root) => {
                let mut flag = OsString::from("--project=");
                flag.push(root.as_os_str());
                flag
            }
            ListTarget::ProjectId(id) => format!("--project-id={id}").into(),
        };
        let args = vec!["graph".into(), "projects".into(), flag];
        let stdout = match self.run("graph projects", args, env, GRAPH_TIMEOUT) {
            Ok(stdout) => stdout,
            Err(ChildError::Failed(failure)) => return Err(failure),
            Err(ChildError::NoLongerOrphaned) => {
                return Err(ProjectionFailure::new(
                    FailureKind::Command,
                    "gcode graph projects refused: code_project_no_longer_orphaned",
                ));
            }
        };
        let ids = match serde_json::from_str::<Value>(stdout.trim()) {
            Ok(Value::Object(mut payload)) => match payload.remove("project_ids") {
                Some(Value::Array(ids)) => ids
                    .into_iter()
                    .map(|id| match id {
                        Value::String(id) => Some(id),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>(),
                _ => None,
            },
            _ => None,
        };
        ids.ok_or_else(|| {
            ProjectionFailure::new(
                FailureKind::Command,
                "gcode graph projects printed no project id list",
            )
        })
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
        self.hub
            .with(|conn, _machine| job_maintenance::orphaned_projects(conn))
            .map_err(store_error)
    }

    fn purge_orphan(&self, project_id: &str) -> Result<Option<PurgeCounts>, StoreError> {
        self.hub
            .with(|conn, _machine| job_maintenance::purge_orphan(conn, project_id))
            .map_err(store_error)
    }

    fn graph_listing_targets(
        &self,
        active_local_ids: &[String],
    ) -> Result<Vec<String>, StoreError> {
        self.hub
            .with(|conn, _machine| job_maintenance::graph_listing_targets(conn, active_local_ids))
            .map_err(store_error)
    }

    fn adopt_graph_projects(&self, project_ids: &[String]) -> Result<Vec<String>, StoreError> {
        self.hub
            .with(|conn, _machine| job_maintenance::adopt_unknown_graph_projects(conn, project_ids))
            .map_err(store_error)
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
    /// Orphans whose cooperative graph budget ran out this pass.
    pub deferred: BTreeSet<String>,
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
    log: Option<Arc<MaintenanceLog>>,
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
            log: None,
        }
    }

    /// Records each failed orphan launch, clear and purge in `log` (maintenance.py:434-438,
    /// :455-460).
    pub fn with_log(mut self, log: Arc<MaintenanceLog>) -> Self {
        self.log = Some(log);
        self
    }

    /// Records one orphan failure in the attached log. A refused record never stops the sweep.
    fn record(&self, event: MaintenanceEvent, project_id: &str, kind: &str, message: &str) {
        if let Some(log) = &self.log
            && let Err(error) =
                log.record_failure(event, project_id, LoggedFailure { kind, message })
        {
            log::warn!("Orphaned code-index project {project_id}: {error}");
        }
    }

    /// Start of a pass (maintenance.py:116, :130-133): read the enabled stores and sweep the
    /// orphans. The graph is listed this pass only when the graph store is enabled and the
    /// sweep has a launch and a `gcode`.
    pub(super) fn begin(
        &self,
        ctx: &JobCtx,
        launch: Option<&dyn MaintenanceLaunch>,
        index_timeout: Duration,
        report: &mut SweepReport,
    ) -> Result<SweepPass, MaintenanceError> {
        let (Some(launch), Some(commands)) = (launch, self.commands.as_deref()) else {
            log::debug!("Orphaned code-index sweep skipped: gcode launch path unavailable");
            return Ok(SweepPass::default());
        };
        let stores = (self.stores)();
        self.sweep_orphans(ctx, stores, launch, commands, index_timeout, report)?;
        Ok(SweepPass {
            stores,
            listing_pending: stores.graph,
            listed: Vec::new(),
            index_timeout,
        })
    }

    /// `_sweep_orphaned_index_projects` (maintenance.py:380-482). Each enabled store is
    /// cleared under the orphan's own launch; the hub row goes only after both stores
    /// cleared. A refused launch, a failed clear or a failed purge keeps that orphan for a
    /// later pass and never stops the sweep. Only the orphan list's own error does, and a
    /// stopped job before its next orphan.
    fn sweep_orphans(
        &self,
        ctx: &JobCtx,
        stores: ProjectionStores,
        launch: &dyn MaintenanceLaunch,
        commands: &dyn SweepCommands,
        index_timeout: Duration,
        report: &mut SweepReport,
    ) -> Result<(), MaintenanceError> {
        if !stores.graph && !stores.embedding {
            log::debug!("Orphaned code-index sweep skipped: both projection stores are disabled");
            return Ok(());
        }
        let (mut purged, mut failed) = (0_usize, 0_usize);
        for project_id in self.store.orphans()? {
            ctx.checkpoint().map_err(MaintenanceError::Interrupted)?;
            if report.deferred.contains(&project_id) {
                continue;
            }
            let lease = match launch.open(&project_id, LAUNCH_TIMEOUT) {
                Ok(lease) => lease,
                Err(error) => {
                    log::warn!(
                        "Orphaned code-index project {project_id} projection cleanup failed: its \
                         launch could not be opened; retaining for retry"
                    );
                    self.record(
                        MaintenanceEvent::OrphanProjectionCleanup,
                        &project_id,
                        "LaunchRefused",
                        &error,
                    );
                    failed += 1;
                    report.failed.push(project_id);
                    continue;
                }
            };
            let mut outcome = ClearOutcome::Cleared;
            if stores.graph {
                let now = SystemTime::now();
                let available = index_timeout.min(GRAPH_TIMEOUT);
                let available = lease.expires_at().map_or(available, |expires| {
                    available.min(expires.duration_since(now).unwrap_or_default())
                });
                outcome = commands.graph_clear_orphan(
                    &project_id,
                    lease.env(),
                    now + available / 2,
                    now + available,
                );
            }
            if stores.embedding && outcome == ClearOutcome::Cleared {
                outcome = commands.vector_clear_orphan(&project_id, lease.env());
            }
            if let Err(error) = lease.release() {
                log::warn!("Orphaned code-index project {project_id}: {error}");
            }
            match outcome {
                ClearOutcome::Cleared => {}
                ClearOutcome::Deferred => {
                    log::debug!(
                        "Orphaned code-index project {project_id} graph clear deferred for retry"
                    );
                    report.deferred.insert(project_id);
                    continue;
                }
                ClearOutcome::NoLongerOrphaned => {
                    log::info!(
                        "Orphaned code-index project {project_id} came back alive; clear refused"
                    );
                    report.revived.push(project_id);
                    continue;
                }
                ClearOutcome::Failed(failure) => {
                    log::warn!(
                        "Orphaned code-index project {project_id} projection cleanup failed; \
                         retaining for retry: {}",
                        shown(&failure)
                    );
                    self.record(
                        MaintenanceEvent::OrphanProjectionCleanup,
                        &project_id,
                        "ProjectionFailure",
                        &failure.detail,
                    );
                    failed += 1;
                    report.failed.push(project_id);
                    continue;
                }
            }
            if !(stores.graph && stores.embedding) {
                log::debug!(
                    "Orphaned code-index project {project_id} kept: a projection store is disabled"
                );
                report.kept.push(project_id);
                continue;
            }
            match self.store.purge_orphan(&project_id) {
                Err(error) => {
                    log::warn!(
                        "Orphaned code-index project {project_id} purge failed; retaining for retry"
                    );
                    self.record(
                        MaintenanceEvent::OrphanPurge,
                        &project_id,
                        "StoreError",
                        &error.to_string(),
                    );
                    failed += 1;
                    report.failed.push(project_id);
                }
                Ok(None) => {
                    log::info!(
                        "Orphaned code-index project {project_id} came back alive; purge refused"
                    );
                    report.revived.push(project_id);
                }
                Ok(Some(counts)) => {
                    log::info!(
                        "Purged orphaned code-index project {project_id} (files={} symbols={} \
                         calls={} chunks={})",
                        counts.files,
                        counts.symbols,
                        counts.calls,
                        counts.content_chunks
                    );
                    purged += 1;
                    report.purged.push(project_id);
                }
            }
        }
        if purged > 0 {
            log::info!("Purged {purged} orphaned code-index project(s)");
        }
        if failed > 0 {
            log::warn!(
                "{failed} orphaned code-index project(s) failed cleanup or purge this pass; \
                 retaining them for retry"
            );
        }
        Ok(())
    }

    /// After a stale selector with no registry row was reconciled (maintenance.py:370-376):
    /// its last selector may be gone, so sweep again.
    pub(super) fn after_unregistered_reconcile(
        &self,
        ctx: &JobCtx,
        pass: &SweepPass,
        launch: Option<&dyn MaintenanceLaunch>,
        report: &mut SweepReport,
    ) -> Result<(), MaintenanceError> {
        match (launch, self.commands.as_deref()) {
            (Some(launch), Some(commands)) => self.sweep_orphans(
                ctx,
                pass.stores,
                launch,
                commands,
                pass.index_timeout,
                report,
            ),
            _ => Ok(()),
        }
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
        pass.listing_pending = false;
        let Some(commands) = self.commands.as_deref() else {
            return;
        };
        match commands.graph_projects(ListTarget::Root(root), env) {
            Ok(ids) => pass.listed = ids,
            Err(failure) => log::warn!(
                "Listing code-index graph projects failed; adopting none this pass: {}",
                shown(&failure)
            ),
        }
    }

    /// End of a pass (maintenance.py:240-243): when no active project listed the graph,
    /// `_list_graph_projects_without_root` (:246-296) lists it, every active project here
    /// excluded from its targets; then `_adopt_unknown_graph_projects` (:329-337) adopts the
    /// listed ids and sweeps again when any was adopted.
    pub(super) fn finish(
        &self,
        ctx: &JobCtx,
        pass: SweepPass,
        launch: Option<&dyn MaintenanceLaunch>,
        breaker: &SharedBreaker,
        active_local_ids: &[String],
        report: &mut SweepReport,
    ) -> Result<(), MaintenanceError> {
        let (Some(launch), Some(commands)) = (launch, self.commands.as_deref()) else {
            return Ok(());
        };
        let mut listed = pass.listed;
        if pass.listing_pending {
            listed = self.list_without_root(launch, commands, breaker, active_local_ids)?;
        }
        if listed.is_empty() {
            return Ok(());
        }
        let adopted = self.store.adopt_graph_projects(&listed)?;
        if adopted.is_empty() {
            return Ok(());
        }
        log::info!(
            "Adopted {} code-index graph project(s) unknown to the hub",
            adopted.len()
        );
        report.adopted.extend(adopted);
        self.sweep_orphans(
            ctx,
            pass.stores,
            launch,
            commands,
            pass.index_timeout,
            report,
        )
    }

    /// `_list_graph_projects_without_root` (maintenance.py:254-292): the first target whose
    /// launch is admitted lists the graph; an admitted listing that fails lists none, with
    /// no fallback this pass. With no target, or none admitted, the daemon lists.
    fn list_without_root(
        &self,
        launch: &dyn MaintenanceLaunch,
        commands: &dyn SweepCommands,
        breaker: &SharedBreaker,
        active_local_ids: &[String],
    ) -> Result<Vec<String>, StoreError> {
        let targets = self.store.graph_listing_targets(active_local_ids)?;
        if targets.is_empty() {
            return Ok(self.list_in_daemon());
        }
        let gate = || breaker.lock().unwrap_or_else(PoisonError::into_inner);
        for project_id in targets {
            if !gate().should_attempt() {
                break;
            }
            let Ok(lease) = launch.open(&project_id, LAUNCH_TIMEOUT) else {
                gate().record_inconclusive();
                log::warn!("Graph namespace listing launch failed for {project_id}");
                continue;
            };
            let listed = commands.graph_projects(ListTarget::ProjectId(&project_id), lease.env());
            if let Err(error) = lease.release() {
                log::warn!("Graph namespace listing for {project_id}: {error}");
            }
            return Ok(match listed {
                Ok(ids) => {
                    gate().record_success();
                    ids
                }
                Err(failure) => {
                    if failure.kind == FailureKind::ConfigUnavailable {
                        gate().record_failure();
                    } else {
                        gate().record_inconclusive();
                    }
                    log::warn!(
                        "Listing code-index graph projects failed; adopting none this pass: \
                             {}",
                        shown(&failure)
                    );
                    Vec::new()
                }
            });
        }
        Ok(self.list_in_daemon())
    }

    /// `_list_graph_namespaces_in_daemon` (maintenance.py:295-306). The lister's error text
    /// is not logged.
    fn list_in_daemon(&self) -> Vec<String> {
        let Some(lister) = &self.lister else {
            return Vec::new();
        };
        lister().unwrap_or_else(|_| {
            log::warn!("Listing code-index graph namespaces failed; adopting none this pass");
            Vec::new()
        })
    }
}

/// One pass's sweep state.
#[derive(Debug, Default)]
pub(super) struct SweepPass {
    index_timeout: Duration,
    stores: ProjectionStores,
    /// The graph is still to be listed this pass.
    pub(super) listing_pending: bool,
    listed: Vec<String>,
}

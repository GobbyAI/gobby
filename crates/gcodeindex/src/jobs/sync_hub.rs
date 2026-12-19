//! The production store and projector of the sync worker ([`super::sync`]).
//!
//! [`HubSyncStore`] adapts the machine's hub rows (`gobby_code::node::hub::job_sync`).
//! [`GcodeCliProjector`] runs the installed `gcode {vector|graph} sync-file` as a child, as
//! Python's gateway does (gcode_gateway.py:194-216, :356-376, :628-690). That keeps a busy
//! lock's process exit, the process-wide effective-config cache and an uncancellable call
//! out of the daemon. [`classify`] ports gcode_errors.py:223-293 with sync_worker.py:85-102
//! into a typed [`ProjectionFailure`].
//!
//! Named differences from Python:
//! - No `gcode --version` gate: the installed set is stamped coherent before the daemon starts.
//! - Classification reads the exit status first, then only the final error block of stderr:
//!   from the last line that starts with `Error: ` to the end, else the last non-empty line.
//!   Python matched the whole stderr, so a logged warning could tag an unrelated failure as
//!   config-unavailable.
//! - Every failure detail and store error passes [`redact`].

use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_code::node::hub::job_sync::SyncHub;
use gobby_core::child::ProviderEnvironment;

use super::sync::{
    IndexedFile, IndexedProject, PendingQuery, PinnedFile, ProjectionFailure, Projector,
    StoreError, SyncStore,
};

/// The machine's sync rows on the hub.
pub struct HubSyncStore {
    hub: SyncHub,
    home: Option<PathBuf>,
}

impl HubSyncStore {
    /// `home` expands a project root that starts with `~`.
    pub fn new(hub: SyncHub, home: Option<PathBuf>) -> Self {
        Self { hub, home }
    }
}

impl SyncStore for HubSyncStore {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        let _ = (&self.hub, &self.home);
        todo!("4942: list_projects")
    }

    fn pending_files(
        &self,
        _project_id: &str,
        _query: PendingQuery,
    ) -> Result<Vec<IndexedFile>, StoreError> {
        todo!("4942: pending_files")
    }

    fn pending_pins(
        &self,
        _project_id: &str,
        _query: PendingQuery,
    ) -> Result<Vec<PinnedFile>, StoreError> {
        todo!("4942: pending_pins")
    }

    fn get_file(
        &self,
        _project_id: &str,
        _file_path: &str,
    ) -> Result<Option<IndexedFile>, StoreError> {
        todo!("4942: get_file")
    }

    fn mark_vector_attempted(&self, _file_id: &str) -> Result<(), StoreError> {
        todo!("4942: mark_vector_attempted")
    }

    fn mark_graph_attempted(&self, _file_id: &str) -> Result<(), StoreError> {
        todo!("4942: mark_graph_attempted")
    }

    fn requeue_vector(&self, _file_id: &str) -> Result<(), StoreError> {
        todo!("4942: requeue_vector")
    }

    fn requeue_graph(&self, _file_id: &str) -> Result<(), StoreError> {
        todo!("4942: requeue_graph")
    }

    fn mark_graph_synced(&self, _file: &IndexedFile) -> Result<(), StoreError> {
        todo!("4942: mark_graph_synced")
    }

    fn purge_missing_project(&self, _project_id: &str, _root: &Path) -> Result<(), StoreError> {
        todo!("4942: purge_missing_project")
    }
}

/// Python's `Path(root).expanduser()` (sync_worker.py:395-398): a leading `~` component
/// becomes `home`; any other root, and a `~` with no home, is kept as written. No resolve.
pub fn expand_root(_root_path: &str, _home: Option<&Path>) -> PathBuf {
    todo!("4942: expand_root")
}

/// Runs the installed `gcode` per file under the projection timeout.
pub struct GcodeCliProjector {
    binary: PathBuf,
    overlay: ProviderEnvironment,
}

impl GcodeCliProjector {
    /// `overlay` is laid over the daemon's environment for each child, as Python's managed
    /// launch merges its grant environment; nothing secret goes on the command line.
    pub fn new(binary: PathBuf, overlay: ProviderEnvironment) -> Self {
        Self { binary, overlay }
    }

    /// The installed `gcode`: the managed binary directory gdaemon reads, `None` without a
    /// home.
    pub fn installed(_overlay: ProviderEnvironment) -> Option<Self> {
        todo!("4942: GcodeCliProjector::installed")
    }

    pub fn binary(&self) -> &Path {
        &self.binary
    }
}

impl Projector for GcodeCliProjector {
    fn sync_vector(
        &self,
        _root: &Path,
        _file_path: &str,
        _timeout: Duration,
    ) -> Result<(), ProjectionFailure> {
        let _ = &self.overlay;
        todo!("4942: sync_vector")
    }

    fn sync_graph(
        &self,
        _root: &Path,
        _file_path: &str,
        _timeout: Duration,
    ) -> Result<(), ProjectionFailure> {
        todo!("4942: sync_graph")
    }
}

/// The failure a non-zero `gcode` exit reports (gcode_errors.py:223-293), with
/// `transient_text` set as sync_worker.py:85-95 reads it.
pub fn classify(_exit_code: i32, _stdout: &str, _stderr: &str) -> ProjectionFailure {
    todo!("4942: classify")
}

/// A zero exit's verdict (sync_worker.py:756-766, gcode_gateway.py:590-597): output that is
/// not JSON, a skip and a clean result are `Ok`; a JSON value that is not an object and a
/// degraded, failed, busy or error result are `Command` failures.
pub fn check_success(_store: &str, _stdout: &str) -> Result<(), ProjectionFailure> {
    todo!("4942: check_success")
}

/// Text safe for logs and reports: URL userinfo and queries, and the values of
/// credential-named `key=value` pairs, are replaced with `***`.
pub fn redact(_text: &str) -> String {
    todo!("4942: redact")
}

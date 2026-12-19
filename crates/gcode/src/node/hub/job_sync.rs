//! Hub rows the code-index sync worker reads and stamps: the port of the
//! `CodeIndexStorage` calls in src/gobby/code_index/sync_worker.py (`_storage/files.py`
//! :97-108 and :202-359, `_storage/projects.py` :87-97 and :123-144). Reads and the purge are
//! scoped to one machine; the stamps address one content version by id, as Python does. The
//! worker's traits live in gobby-codeindex, which depends on this crate and adapts these rows.

use postgres::Client;

/// Python's `SYNC_FAILURE_COOLOFF_SECONDS`: a stamped attempt is pending again after this.
pub const SYNC_FAILURE_COOLOFF_SECONDS: i32 = 300;

/// A project indexed on the machine. `root_path` is the stored text, unexpanded; an empty
/// one is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncProject {
    pub id: String,
    pub root_path: Option<String>,
}

/// One content version of an indexed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFile {
    pub id: String,
    pub file_path: String,
    pub language: String,
    pub vectors_synced: bool,
    pub graph_synced: bool,
}

/// A moved overlay pin. Its file carries the content-version id, an empty language and
/// unsynced flags, as Python builds it (files.py:286-301).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPin {
    pub file: SyncFile,
    pub vectors: bool,
    pub graph: bool,
}

/// Which pending work one read returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending {
    pub limit: usize,
    pub vectors: bool,
    pub graph: bool,
}

/// Projects indexed on the machine, most recently indexed first (projects.py:87-97).
pub fn list_projects(_conn: &mut Client, _machine_id: &str) -> anyhow::Result<Vec<SyncProject>> {
    todo!("4942: list_projects")
}

/// Current versions due for vector or graph sync, oldest indexed first (files.py:202-241).
pub fn pending_files(
    _conn: &mut Client,
    _machine_id: &str,
    _project_id: &str,
    _pending: Pending,
) -> anyhow::Result<Vec<SyncFile>> {
    todo!("4942: pending_files")
}

/// Overlay pins whose source moved, that no overlay state shadows and whose projection is
/// due, by path (files.py:243-301).
pub fn pending_pins(
    _conn: &mut Client,
    _machine_id: &str,
    _project_id: &str,
    _pending: Pending,
) -> anyhow::Result<Vec<SyncPin>> {
    todo!("4942: pending_pins")
}

/// The machine's current version of one file (files.py:97-108).
pub fn get_file(
    _conn: &mut Client,
    _machine_id: &str,
    _project_id: &str,
    _file_path: &str,
) -> anyhow::Result<Option<SyncFile>> {
    todo!("4942: get_file")
}

/// Stamps a vector attempt and clears the synced flag; `false` when no row has the id
/// (files.py:303-313).
pub fn mark_vector_attempted(_conn: &mut Client, _file_id: &str) -> anyhow::Result<bool> {
    todo!("4942: mark_vector_attempted")
}

/// Stamps a graph attempt and clears the synced flag (files.py:327-337).
pub fn mark_graph_attempted(_conn: &mut Client, _file_id: &str) -> anyhow::Result<bool> {
    todo!("4942: mark_graph_attempted")
}

/// Clears the vector attempt stamp of a still-unsynced version (files.py:339-348).
pub fn requeue_vector(_conn: &mut Client, _file_id: &str) -> anyhow::Result<bool> {
    todo!("4942: requeue_vector")
}

/// Clears the graph attempt stamp of a still-unsynced version (files.py:350-359).
pub fn requeue_graph(_conn: &mut Client, _file_id: &str) -> anyhow::Result<bool> {
    todo!("4942: requeue_graph")
}

/// Marks a version graph-synced while its language is still `language` (files.py:315-325).
/// Python also compares the content hash; the id is `uuid5(project:path:hash)`
/// (`IndexedFile::make_id`) and the upsert never rewrites the hash under a kept id, so the id
/// carries that check.
pub fn mark_graph_synced(
    _conn: &mut Client,
    _file_id: &str,
    _language: &str,
) -> anyhow::Result<bool> {
    todo!("4942: mark_graph_synced")
}

/// Drops the machine's selector for one project whose root is gone, keeping shared content;
/// returns the rows removed (projects.py:123-144, cleanup.py:33-57).
pub fn purge_project(
    _conn: &mut Client,
    _machine_id: &str,
    _project_id: &str,
) -> anyhow::Result<u64> {
    todo!("4942: purge_project")
}

/// Why a [`SyncHub`] call failed: the hub could not be reached, or a statement failed.
#[derive(Debug)]
pub enum HubError {
    Connect(anyhow::Error),
    Statement(anyhow::Error),
}

/// One machine's sync rows over a lazily opened connection that the worker's threads share.
/// A failed statement drops the connection, so the next call reconnects.
pub struct SyncHub {
    database_url: String,
    machine_id: String,
    conn: std::sync::Mutex<Option<Client>>,
}

impl SyncHub {
    pub fn new(database_url: impl Into<String>, machine_id: impl Into<String>) -> Self {
        Self {
            database_url: database_url.into(),
            machine_id: machine_id.into(),
            conn: std::sync::Mutex::new(None),
        }
    }

    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }

    /// Runs `statement` on the shared connection, opening it first when there is none.
    pub fn with<T>(
        &self,
        _statement: impl FnOnce(&mut Client, &str) -> anyhow::Result<T>,
    ) -> Result<T, HubError> {
        let _ = &self.database_url;
        let _ = &self.conn;
        todo!("4942: SyncHub::with")
    }
}

#[cfg(all(test, gcode_postgres_tests))]
mod tests;

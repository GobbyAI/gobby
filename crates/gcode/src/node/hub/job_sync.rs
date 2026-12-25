//! Hub rows the code-index sync worker reads and stamps: the port of the
//! `CodeIndexStorage` calls in src/gobby/code_index/sync_worker.py (`_storage/files.py`
//! :97-108 and :202-359, `_storage/projects.py` :87-97 and :123-144). Reads and the purge are
//! scoped to one machine; the stamps address one content version by id, as Python does. The
//! worker's traits live in gobby-codeindex, which depends on this crate and adapts these rows.
//!
//! Named difference from Python: the cooloff cutoff and attempt stamps use the hub's `now()`
//! instead of the daemon's clock, so a skewed daemon clock cannot shift the cooloff.

use gobby_core::postgres::connect_readwrite_without_grant;
use postgres::{Client, GenericClient, Row, Transaction};

use crate::db::{self, IndexLease, id_param};
use crate::models::IndexedFile;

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

const FILE_COLUMNS: &str = "f.id::text, f.file_path, f.language, f.vectors_synced, f.graph_synced";

/// The machine's current versions: its file states joined to the content they select.
const CURRENT_FILES: &str = "FROM code_indexed_file_states fs
     JOIN code_indexed_files f
       ON f.project_id = fs.project_id
      AND f.file_path = fs.file_path
      AND f.content_hash = fs.content_hash
     WHERE fs.machine_id = $1 AND fs.project_id = $2";

fn sync_file(row: &Row) -> SyncFile {
    SyncFile {
        id: row.get(0),
        file_path: row.get(1),
        language: row.get(2),
        vectors_synced: row.get(3),
        graph_synced: row.get(4),
    }
}

fn row_limit(pending: Pending) -> i64 {
    i64::try_from(pending.limit).unwrap_or(i64::MAX)
}

/// Projects indexed on the machine, most recently indexed first (projects.py:87-97).
pub fn list_projects(conn: &mut Client, machine_id: &str) -> anyhow::Result<Vec<SyncProject>> {
    let machine = id_param(machine_id)?;
    let rows = conn.query(
        "SELECT project_id::text, root_path FROM code_indexed_project_states
         WHERE machine_id = $1
         ORDER BY last_indexed_at DESC",
        &[&machine],
    )?;
    Ok(rows
        .iter()
        .map(|row| SyncProject {
            id: row.get(0),
            root_path: row
                .get::<_, Option<String>>(1)
                .filter(|root| !root.is_empty()),
        })
        .collect())
}

/// Current versions due for vector or graph sync, oldest indexed first (files.py:202-241).
pub fn pending_files(
    conn: &mut Client,
    machine_id: &str,
    project_id: &str,
    pending: Pending,
) -> anyhow::Result<Vec<SyncFile>> {
    if !(pending.vectors || pending.graph) {
        return Ok(Vec::new());
    }
    let (machine, project) = (id_param(machine_id)?, id_param(project_id)?);
    let sql = format!(
        "SELECT {FILE_COLUMNS} {CURRENT_FILES}
           AND (($3 AND f.vectors_synced IS FALSE
                 AND (f.vector_sync_attempted_at IS NULL
                      OR f.vector_sync_attempted_at < now() - make_interval(secs => $4::int)))
             OR ($5 AND f.graph_synced IS FALSE
                 AND (f.graph_sync_attempted_at IS NULL
                      OR f.graph_sync_attempted_at < now() - make_interval(secs => $4::int))))
         ORDER BY f.indexed_at LIMIT $6"
    );
    let rows = conn.query(
        &sql,
        &[
            &machine,
            &project,
            &pending.vectors,
            &SYNC_FAILURE_COOLOFF_SECONDS,
            &pending.graph,
            &row_limit(pending),
        ],
    )?;
    Ok(rows.iter().map(sync_file).collect())
}

/// Overlay pins whose source moved, that no overlay state shadows and whose projection is
/// due, by path (files.py:243-301).
pub fn pending_pins(
    conn: &mut Client,
    machine_id: &str,
    project_id: &str,
    pending: Pending,
) -> anyhow::Result<Vec<SyncPin>> {
    if !(pending.vectors || pending.graph) {
        return Ok(Vec::new());
    }
    let (machine, project) = (id_param(machine_id)?, id_param(project_id)?);
    let rows = conn.query(
        "SELECT file_path, content_hash, vector_due, graph_due FROM (
             SELECT p.file_path, p.content_hash,
                    p.vector_projected IS FALSE
                      AND (p.vector_attempted_at IS NULL
                           OR p.vector_attempted_at < now() - make_interval(secs => $3::int))
                      AS vector_due,
                    p.graph_projected IS FALSE
                      AND (p.graph_attempted_at IS NULL
                           OR p.graph_attempted_at < now() - make_interval(secs => $3::int))
                      AS graph_due
             FROM code_overlay_pins p
             WHERE p.machine_id = $1 AND p.overlay_project_id = $2
               AND NOT EXISTS (
                   SELECT 1 FROM code_indexed_file_states src
                   WHERE src.machine_id = p.machine_id
                     AND src.project_id = p.source_project_id
                     AND src.file_path = p.file_path
                     AND src.content_hash = p.content_hash)
               AND NOT EXISTS (
                   SELECT 1 FROM code_indexed_file_states own
                   WHERE own.machine_id = p.machine_id
                     AND own.project_id = p.overlay_project_id
                     AND own.file_path = p.file_path)
         ) pins
         WHERE ($4 AND vector_due) OR ($5 AND graph_due)
         ORDER BY file_path LIMIT $6",
        &[
            &machine,
            &project,
            &SYNC_FAILURE_COOLOFF_SECONDS,
            &pending.vectors,
            &pending.graph,
            &row_limit(pending),
        ],
    )?;
    Ok(rows
        .iter()
        .map(|row| {
            let file_path: String = row.get(0);
            let content_hash: String = row.get(1);
            SyncPin {
                file: SyncFile {
                    id: IndexedFile::make_id(project_id, &file_path, &content_hash),
                    file_path,
                    language: String::new(),
                    vectors_synced: false,
                    graph_synced: false,
                },
                vectors: pending.vectors && row.get::<_, bool>(2),
                graph: pending.graph && row.get::<_, bool>(3),
            }
        })
        .collect())
}

/// The machine's current version of one file (files.py:97-108).
pub fn get_file(
    conn: &mut Client,
    machine_id: &str,
    project_id: &str,
    file_path: &str,
) -> anyhow::Result<Option<SyncFile>> {
    let (machine, project) = (id_param(machine_id)?, id_param(project_id)?);
    let sql = format!("SELECT {FILE_COLUMNS} {CURRENT_FILES} AND fs.file_path = $3");
    let row = conn.query_opt(&sql, &[&machine, &project, &file_path])?;
    Ok(row.as_ref().map(sync_file))
}

/// Runs an `UPDATE` keyed by one version id; `true` when it touched a row.
fn update_version(conn: &mut impl GenericClient, sql: &str, file_id: &str) -> anyhow::Result<bool> {
    let id = id_param(file_id)?;
    Ok(conn.execute(sql, &[&id])? > 0)
}

/// Stamps a vector attempt and clears the synced flag; `false` when no row has the id
/// (files.py:303-313).
pub fn mark_vector_attempted(conn: &mut impl GenericClient, file_id: &str) -> anyhow::Result<bool> {
    update_version(
        conn,
        "UPDATE code_indexed_files
         SET vectors_synced = FALSE, vector_sync_attempted_at = now()
         WHERE id = $1",
        file_id,
    )
}

/// Stamps a graph attempt and clears the synced flag (files.py:327-337).
pub fn mark_graph_attempted(conn: &mut impl GenericClient, file_id: &str) -> anyhow::Result<bool> {
    update_version(
        conn,
        "UPDATE code_indexed_files
         SET graph_synced = FALSE, graph_sync_attempted_at = now()
         WHERE id = $1",
        file_id,
    )
}

/// Clears the vector attempt stamp of a still-unsynced version (files.py:339-348).
pub fn requeue_vector(conn: &mut impl GenericClient, file_id: &str) -> anyhow::Result<bool> {
    update_version(
        conn,
        "UPDATE code_indexed_files
         SET vectors_synced = FALSE, vector_sync_attempted_at = NULL
         WHERE id = $1 AND vectors_synced IS FALSE",
        file_id,
    )
}

/// Clears the graph attempt stamp of a still-unsynced version (files.py:350-359).
pub fn requeue_graph(conn: &mut impl GenericClient, file_id: &str) -> anyhow::Result<bool> {
    update_version(
        conn,
        "UPDATE code_indexed_files
         SET graph_synced = FALSE, graph_sync_attempted_at = NULL
         WHERE id = $1 AND graph_synced IS FALSE",
        file_id,
    )
}

/// Marks a version graph-synced while its language is still `language` (files.py:315-325).
/// Python also compares the content hash; the id is `uuid5(project:path:hash)`
/// (`IndexedFile::make_id`) and the upsert never rewrites the hash under a kept id, so the id
/// carries that check.
pub fn mark_graph_synced(
    conn: &mut impl GenericClient,
    file_id: &str,
    language: &str,
) -> anyhow::Result<bool> {
    let id = id_param(file_id)?;
    let updated = conn.execute(
        "UPDATE code_indexed_files
         SET graph_synced = TRUE, graph_sync_attempted_at = now()
         WHERE id = $1 AND language = $2",
        &[&id, &language],
    )?;
    Ok(updated > 0)
}

/// Drops the machine's selector for one project whose root is gone, keeping shared content;
/// returns the rows removed (projects.py:123-144, cleanup.py:33-57).
pub fn purge_project(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
) -> anyhow::Result<u64> {
    let (machine, project) = (id_param(machine_id)?, id_param(project_id)?);
    Ok(conn.execute(
        "DELETE FROM code_indexed_project_states WHERE machine_id = $1 AND project_id = $2",
        &[&machine, &project],
    )?)
}

/// Why a [`SyncHub`] call failed: the hub could not be reached, or a statement failed.
#[derive(Debug)]
pub enum HubError {
    Connect(anyhow::Error),
    Statement(anyhow::Error),
}

/// One machine's sync rows over a lazily opened connection that the worker's threads share.
/// A failed statement drops the connection, so the next call reconnects. It has no `Debug`
/// or `Display`, so the database URL, which carries credentials, never reaches a log.
pub struct SyncHub {
    lease: Option<IndexLease>,
    database_url: String,
    machine_id: String,
    conn: std::sync::Mutex<Option<Client>>,
}

impl SyncHub {
    pub fn new(database_url: impl Into<String>, machine_id: impl Into<String>) -> Self {
        Self {
            lease: None,
            database_url: database_url.into(),
            machine_id: machine_id.into(),
            conn: std::sync::Mutex::new(None),
        }
    }

    pub fn machine_id(&self) -> &str {
        &self.machine_id
    }

    pub fn with_lease(mut self, lease: IndexLease) -> Self {
        self.lease = Some(lease);
        self
    }

    /// A projection can start only after admission. Its I/O runs outside the
    /// transaction and any subsequent mark gets a fresh fence check.
    pub fn admit(&self) -> Result<(), HubError> {
        if let Some(lease) = &self.lease {
            self.read(|conn, _| lease.admit(conn))?;
        }
        Ok(())
    }

    pub fn with<T>(
        &self,
        statement: impl FnOnce(&mut Transaction<'_>, &str) -> anyhow::Result<T>,
    ) -> Result<T, HubError> {
        self.read(|conn, machine| {
            let mut tx = db::transaction(conn, self.lease.as_ref())?;
            let value = statement(&mut tx, machine)?;
            if let Some(lease) = &self.lease {
                lease.check()?;
            }
            tx.commit()?;
            Ok(value)
        })
    }

    /// Runs `statement` on the shared connection, opening it first when there is none.
    /// Any failed statement drops the connection, so the next call opens a fresh one.
    pub fn read<T>(
        &self,
        statement: impl FnOnce(&mut Client, &str) -> anyhow::Result<T>,
    ) -> Result<T, HubError> {
        let mut slot = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let conn = match slot.as_mut() {
            Some(conn) => conn,
            None => slot.insert(
                connect_readwrite_without_grant(&self.database_url).map_err(HubError::Connect)?,
            ),
        };
        let outcome = statement(conn, &self.machine_id);
        if outcome.is_err() {
            *slot = None;
        }
        outcome.map_err(HubError::Statement)
    }
}

impl Drop for SyncHub {
    /// Closes an open connection on a thread of its own. The synchronous client blocks on its
    /// own runtime as it drops, which panics on a thread already driving one, and the daemon
    /// drops an idle periodic step there.
    fn drop(&mut self) {
        let slot = self
            .conn
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(conn) = slot.take() {
            // A thread that cannot start drops its closure here, so the connection leaks then
            // instead of panicking.
            let conn = std::mem::ManuallyDrop::new(conn);
            let _ = std::thread::Builder::new()
                .name("code-index-hub-close".to_owned())
                .spawn(move || drop(std::mem::ManuallyDrop::into_inner(conn)));
        }
    }
}

#[cfg(all(test, gcode_postgres_tests))]
mod tests;

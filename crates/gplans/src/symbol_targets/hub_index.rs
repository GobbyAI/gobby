//! The symbol index reads over the hub: Python's `CodeIndexStorage` queries, each selecting
//! only the columns validation reads. The caller opens the connection, so no database address
//! reaches this module. The client is synchronous: an async caller must run validation on a
//! blocking thread.
//!
//! Named differences from Python:
//! - D1: a failed read reports a fixed text and at most its SQLSTATE, where Python reports the
//!   whole database exception, which can name the host, user, database or stored values.
//! - D2: a value holding NUL fails with the server's SQLSTATE 22021, where Python's driver
//!   refuses it before sending and gives no SQLSTATE.
//! - D3: a symbol stored under a path without a file name, which the index never records, has
//!   only its call consumers, where Python raises.

use std::{cell::RefCell, collections::BTreeSet, sync::Arc};

use gobby_core::postgres_pool::{Pool, TransactionError};
use postgres::{Client, Row, types::ToSql};
use tokio::runtime::Handle;
use uuid::Uuid;

use super::{IndexReadError, IndexedFile, IndexedProject, IndexedSymbol, SymbolIndexStorage};

/// One machine's view of the code index, over a connection the caller opened.
pub struct HubSymbolIndex {
    connection: Connection,
    machine_id: Uuid,
}

enum Connection {
    Direct(Box<RefCell<Client>>),
    Pooled { pool: Arc<Pool>, runtime: Handle },
}

impl HubSymbolIndex {
    pub fn new(client: Client, machine_id: Uuid) -> Self {
        Self {
            connection: Connection::Direct(Box::new(RefCell::new(client))),
            machine_id,
        }
    }

    /// Use the daemon's serve pool from a blocking validation worker.
    pub fn from_pool(pool: Arc<Pool>, runtime: Handle, machine_id: Uuid) -> Self {
        Self {
            connection: Connection::Pooled { pool, runtime },
            machine_id,
        }
    }

    fn rows(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, IndexReadError> {
        match &self.connection {
            Connection::Direct(client) => client
                .borrow_mut()
                .query(sql, params)
                .map_err(|error| read_error(&error)),
            Connection::Pooled { pool, runtime } => runtime
                .block_on(pool.read_snapshot(async |tx| tx.query(sql, params).await))
                .map_err(|error| match error {
                    TransactionError::Server(error) => read_error(&error),
                    _ => IndexReadError("the code index query failed".to_owned()),
                }),
        }
    }
}

fn read_error(error: &postgres::Error) -> IndexReadError {
    IndexReadError(match error.code() {
        Some(state) => format!("the code index query failed (SQLSTATE {})", state.code()),
        None => "the code index query failed".to_owned(),
    })
}

/// Reads one column; a column of an unexpected type is a failed read.
fn column<'a, T: postgres::types::FromSql<'a>>(
    row: &'a Row,
    index: usize,
) -> Result<T, IndexReadError> {
    row.try_get(index).map_err(|error| read_error(&error))
}

fn indexed_file(row: &Row) -> Result<IndexedFile, IndexReadError> {
    Ok(IndexedFile {
        content_hash: column(row, 0)?,
        symbol_count: i64::from(column::<i32>(row, 1)?),
    })
}

// Ids arrive as text and the server casts them, so it accepts and refuses what it does for Python.
impl SymbolIndexStorage for HubSymbolIndex {
    fn get_project_stats(
        &self,
        project_id: &str,
    ) -> Result<Option<IndexedProject>, IndexReadError> {
        let rows = self.rows(
            "SELECT root_path
               FROM code_indexed_project_states
              WHERE machine_id = $1 AND project_id = $2::text::uuid",
            &[&self.machine_id, &project_id],
        )?;
        rows.first()
            .map(|row| {
                Ok(IndexedProject {
                    root_path: column(row, 0)?,
                })
            })
            .transpose()
    }

    fn get_file(
        &self,
        project_id: &str,
        file_path: &str,
    ) -> Result<Option<IndexedFile>, IndexReadError> {
        let rows = self.rows(
            "SELECT f.content_hash, f.symbol_count
               FROM code_indexed_file_states fs
               JOIN code_indexed_files f
                 ON f.project_id = fs.project_id
                AND f.file_path = fs.file_path
                AND f.content_hash = fs.content_hash
              WHERE fs.machine_id = $1 AND fs.project_id = $2::text::uuid AND fs.file_path = $3",
            &[&self.machine_id, &project_id, &file_path],
        )?;
        rows.first().map(indexed_file).transpose()
    }

    /// Any local state, including a deletion marker, shadows the pin.
    fn get_pinned_file(
        &self,
        project_id: &str,
        file_path: &str,
    ) -> Result<Option<(String, IndexedFile)>, IndexReadError> {
        let rows = self.rows(
            "SELECT f.content_hash, f.symbol_count, f.project_id
               FROM code_overlay_pins p
               JOIN code_indexed_files f
                 ON f.project_id = p.source_project_id
                AND f.file_path = p.file_path
                AND f.content_hash = p.content_hash
              WHERE p.machine_id = $1 AND p.overlay_project_id = $2::text::uuid
                AND p.file_path = $3
                AND NOT EXISTS (
                    SELECT 1 FROM code_indexed_file_states own
                     WHERE own.machine_id = p.machine_id
                       AND own.project_id = p.overlay_project_id
                       AND own.file_path = p.file_path)",
            &[&self.machine_id, &project_id, &file_path],
        )?;
        rows.first()
            .map(|row| Ok((column::<Uuid>(row, 2)?.to_string(), indexed_file(row)?)))
            .transpose()
    }

    fn get_symbols_for_file(
        &self,
        project_id: &str,
        file_path: &str,
        content_hash: &str,
    ) -> Result<Vec<IndexedSymbol>, IndexReadError> {
        self.rows(
            "SELECT id, qualified_name
               FROM code_symbols
              WHERE project_id = $1::text::uuid AND file_path = $2 AND file_content_hash = $3
              ORDER BY line_start",
            &[&project_id, &file_path, &content_hash],
        )?
        .iter()
        .map(|row| {
            Ok(IndexedSymbol {
                id: Some(column::<Uuid>(row, 0)?.to_string()),
                qualified_name: column(row, 1)?,
            })
        })
        .collect()
    }

    /// Call consumers come from the call records. Import consumers import one of the symbol's
    /// module names and mention its bare name as a whole word in their indexed content, which
    /// also catches names inside strings. Importing the module alone is not a usage.
    fn get_symbol_usages(
        &self,
        project_id: &str,
        symbol_id: &str,
    ) -> Result<Vec<String>, IndexReadError> {
        let symbols = self.rows(
            "SELECT s.file_path, s.name
               FROM code_symbols s
               JOIN code_indexed_file_states fs
                 ON fs.project_id = s.project_id
                AND fs.file_path = s.file_path
                AND fs.content_hash = s.file_content_hash
              WHERE fs.machine_id = $1 AND s.project_id = $2::text::uuid
                AND s.id = $3::text::uuid",
            &[&self.machine_id, &project_id, &symbol_id],
        )?;
        let Some(symbol) = symbols.first() else {
            return Ok(Vec::new());
        };
        let modules: Vec<String> = module_names(column(symbol, 0)?).into_iter().collect();
        let name_pattern = whole_word_pattern(column(symbol, 1)?);
        self.rows(
            "SELECT consumer_path
               FROM (
                   SELECT c.file_path AS consumer_path
                     FROM code_indexed_file_states fs
                     JOIN code_calls c
                       ON c.project_id = fs.project_id
                      AND c.file_path = fs.file_path
                      AND c.content_hash = fs.content_hash
                    WHERE fs.machine_id = $1 AND fs.project_id = $2::text::uuid
                      AND c.callee_symbol_id = $3::text::uuid
                   UNION
                   SELECT i.source_file AS consumer_path
                     FROM code_indexed_file_states fs
                     JOIN code_imports i
                       ON i.project_id = fs.project_id
                      AND i.source_file = fs.file_path
                      AND i.content_hash = fs.content_hash
                    WHERE fs.machine_id = $1 AND fs.project_id = $2::text::uuid
                      AND i.target_module = ANY($4)
                      AND EXISTS (
                          SELECT 1
                            FROM code_content_chunks c
                           WHERE c.project_id = i.project_id
                             AND c.file_path = i.source_file
                             AND c.content_hash = i.content_hash
                             AND c.content ~ $5)
               ) AS usages
              ORDER BY consumer_path",
            &[
                &self.machine_id,
                &project_id,
                &symbol_id,
                &modules,
                &name_pattern,
            ],
        )?
        .iter()
        .map(|row| column(row, 0))
        .collect()
    }
}

/// A PostgreSQL pattern matching `name` as a whole word, escaped as Python's `re.escape` does.
fn whole_word_pattern(name: &str) -> String {
    let mut pattern = String::from(r"\m");
    for ch in name.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\u{b}\u{c}".contains(ch) {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push_str(r"\M");
    pattern
}

/// The names an import may use for the module in `file_path`: its path without the suffix and
/// without a trailing package file name, whole and after the first `src` and `lib` directory.
/// The path is split as Python's `PurePosixPath` splits it. A path without a file name, which
/// the index never records, has no names; Python raises.
fn module_names(file_path: &str) -> BTreeSet<String> {
    let root = match file_path.len() - file_path.trim_start_matches('/').len() {
        0 => None,
        2 => Some("//"),
        _ => Some("/"),
    };
    let mut parts: Vec<&str> = file_path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let Some(last) = parts.last_mut() else {
        return BTreeSet::new();
    };
    if let Some((stem, _)) = last.rsplit_once('.')
        && !stem.trim_start_matches('.').is_empty()
    {
        *last = stem;
    }
    if matches!(*last, "__init__" | "index" | "mod") {
        parts.pop();
    }
    if let Some(root) = root {
        parts.insert(0, root);
    }

    let mut suffixes = vec![parts.as_slice()];
    for marker in ["src", "lib"] {
        if let Some(position) = parts.iter().position(|part| *part == marker) {
            suffixes.push(&parts[position + 1..]);
        }
    }
    let mut names = BTreeSet::new();
    for suffix in suffixes.into_iter().filter(|suffix| !suffix.is_empty()) {
        let slash_name = suffix.join("/");
        let rust_name = suffix.join("::");
        names.extend([
            format!("./{slash_name}"),
            format!("crate::{rust_name}"),
            suffix.join("."),
            slash_name,
            rust_name,
        ]);
    }
    names
}

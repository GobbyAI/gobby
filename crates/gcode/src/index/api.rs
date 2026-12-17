use std::collections::HashSet;

use postgres::GenericClient;
use serde::{Deserialize, Serialize};

mod calls;
pub mod file_state;

pub use calls::upsert_calls;

pub use crate::index::indexer::{
    IndexDegradation, IndexDurations, IndexOptions, IndexOutcome, IndexProgressSink, IndexRequest,
    UnsupportedFileType, explicit_file_changed, index_files, index_files_for_freshness,
    project_changed_since, stale_paths,
};

use super::checkout_fence;
use super::import_resolution::UNPARSED_IMPORT_PREFIX;
use super::indexer::IndexTimings;
use crate::db::{id_param, id_params, opt_id_param};
use crate::graph::code_graph::WrittenEdgeKinds;
use crate::models::{
    CallRelation, ContentChunk, ImportRelation, IndexedFile, IndexedProject, InheritanceRelation,
    Symbol,
};

#[cfg(test)]
#[path = "api/calls/tests.rs"]
mod call_tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphSyncedFile {
    pub file_path: String,
    pub content_hash: String,
    /// The edge kinds the graph writer gives the version, each of which its copy must hold.
    pub writes: WrittenEdgeKinds,
}

const SYMBOL_UPSERT_BATCH_SIZE: usize = 500;
// Limit the text carried by each statement, particularly for content chunks,
// while fixed typed arrays keep the number of bind parameters constant.
const FILE_FACT_INSERT_BATCH_SIZE: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexWriteMode {
    Primary,
    Overlay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeFactWriteRequest {
    pub project_id: String,
    pub file_path: String,
    pub symbols: usize,
    pub imports: usize,
    pub calls: usize,
    pub inheritance: usize,
    pub chunks: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeFactWriteSummary {
    pub files_written: usize,
    pub symbols_written: usize,
    pub imports_written: usize,
    pub calls_written: usize,
    pub inheritance_written: usize,
    pub chunks_written: usize,
    pub graph_sync_pending: bool,
    pub vectors_sync_pending: bool,
}

impl CodeFactWriteSummary {
    pub fn for_file(
        symbols: usize,
        imports: usize,
        calls: usize,
        inheritance: usize,
        chunks: usize,
    ) -> Self {
        Self {
            files_written: 1,
            symbols_written: symbols,
            imports_written: imports,
            calls_written: calls,
            inheritance_written: inheritance,
            chunks_written: chunks,
            graph_sync_pending: true,
            vectors_sync_pending: true,
        }
    }
}

pub fn delete_stale_file_symbols(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    current_symbol_ids: &[String],
) -> anyhow::Result<usize> {
    let project_id = id_param(project_id)?;
    let deleted = if current_symbol_ids.is_empty() {
        conn.execute(
            "DELETE FROM code_symbols
             WHERE project_id = $1 AND file_path = $2 AND file_content_hash = $3",
            &[&project_id, &file_path, &content_hash],
        )?
    } else {
        let current_symbol_ids = id_params(current_symbol_ids)?;
        conn.execute(
            "DELETE FROM code_symbols
             WHERE project_id = $1
               AND file_path = $2
               AND file_content_hash = $3
               AND NOT (id = ANY($4::uuid[]))",
            &[&project_id, &file_path, &content_hash, &current_symbol_ids],
        )?
    };
    usize::try_from(deleted).map_err(|_| anyhow::anyhow!("deleted symbol count exceeds usize"))
}

pub fn delete_content_version_non_symbol_facts(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
) -> anyhow::Result<()> {
    let project_id = id_param(project_id)?;
    conn.execute(
        "DELETE FROM code_content_chunks
         WHERE project_id = $1 AND file_path = $2 AND content_hash = $3",
        &[&project_id, &file_path, &content_hash],
    )?;
    conn.execute(
        "DELETE FROM code_imports
         WHERE project_id = $1 AND source_file = $2 AND content_hash = $3",
        &[&project_id, &file_path, &content_hash],
    )?;
    conn.execute(
        "DELETE FROM code_calls
         WHERE project_id = $1 AND file_path = $2 AND content_hash = $3",
        &[&project_id, &file_path, &content_hash],
    )?;
    conn.execute(
        "DELETE FROM code_inheritance
         WHERE project_id = $1 AND file_path = $2 AND content_hash = $3",
        &[&project_id, &file_path, &content_hash],
    )?;
    Ok(())
}

pub fn upsert_symbols(conn: &mut impl GenericClient, symbols: &[Symbol]) -> anyhow::Result<usize> {
    for chunk in symbols.chunks(SYMBOL_UPSERT_BATCH_SIZE) {
        let ids = chunk
            .iter()
            .map(|sym| id_param(&sym.id))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let project_ids = chunk
            .iter()
            .map(|sym| id_param(&sym.project_id))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let file_paths = chunk
            .iter()
            .map(|sym| sym.file_path.clone())
            .collect::<Vec<_>>();
        let names = chunk.iter().map(|sym| sym.name.clone()).collect::<Vec<_>>();
        let qualified_names = chunk
            .iter()
            .map(|sym| sym.qualified_name.clone())
            .collect::<Vec<_>>();
        let kinds = chunk.iter().map(|sym| sym.kind.clone()).collect::<Vec<_>>();
        let languages = chunk
            .iter()
            .map(|sym| sym.language.clone())
            .collect::<Vec<_>>();
        let byte_starts = chunk
            .iter()
            .map(|sym| to_i32(sym.byte_start))
            .collect::<Vec<_>>();
        let byte_ends = chunk
            .iter()
            .map(|sym| to_i32(sym.byte_end))
            .collect::<Vec<_>>();
        let line_starts = chunk
            .iter()
            .map(|sym| to_i32(sym.line_start))
            .collect::<Vec<_>>();
        let line_ends = chunk
            .iter()
            .map(|sym| to_i32(sym.line_end))
            .collect::<Vec<_>>();
        let signatures = chunk
            .iter()
            .map(|sym| sym.signature.clone())
            .collect::<Vec<_>>();
        let docstrings = chunk
            .iter()
            .map(|sym| sym.docstring.clone())
            .collect::<Vec<_>>();
        let parent_symbol_ids = chunk
            .iter()
            .map(|sym| opt_id_param(sym.parent_symbol_id.as_deref().unwrap_or("")))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let file_content_hashes = chunk
            .iter()
            .map(|sym| sym.file_content_hash.clone())
            .collect::<Vec<_>>();
        let content_hashes = chunk
            .iter()
            .map(|sym| sym.content_hash.clone())
            .collect::<Vec<_>>();
        let summaries = chunk
            .iter()
            .map(|sym| sym.summary.clone())
            .collect::<Vec<_>>();

        conn.execute(
            "INSERT INTO code_symbols (
                id, project_id, file_path, name, qualified_name,
                kind, language, byte_start, byte_end,
                line_start, line_end, signature, docstring,
                parent_symbol_id, file_content_hash, content_hash, summary,
                created_at, updated_at
            )
            SELECT
                id, project_id, file_path, name, qualified_name,
                kind, language, byte_start, byte_end,
                line_start, line_end, signature, docstring,
                parent_symbol_id, file_content_hash, content_hash, summary,
                NOW(), NOW()
            FROM unnest(
                $1::uuid[], $2::uuid[], $3::text[], $4::text[],
                $5::text[], $6::text[], $7::text[], $8::int4[],
                $9::int4[], $10::int4[], $11::int4[], $12::text[],
                $13::text[], $14::uuid[], $15::text[], $16::text[], $17::text[]
            ) AS t(
                id, project_id, file_path, name, qualified_name,
                kind, language, byte_start, byte_end,
                line_start, line_end, signature, docstring,
                parent_symbol_id, file_content_hash, content_hash, summary
            )
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name, qualified_name=excluded.qualified_name,
                kind=excluded.kind, byte_start=excluded.byte_start,
                byte_end=excluded.byte_end, line_start=excluded.line_start,
                line_end=excluded.line_end, signature=excluded.signature,
                docstring=excluded.docstring, parent_symbol_id=excluded.parent_symbol_id,
                language=excluded.language, file_content_hash=excluded.file_content_hash,
                content_hash=excluded.content_hash,
                summary=CASE WHEN excluded.content_hash != code_symbols.content_hash
                             THEN NULL ELSE code_symbols.summary END,
                updated_at=NOW()",
            &[
                &ids,
                &project_ids,
                &file_paths,
                &names,
                &qualified_names,
                &kinds,
                &languages,
                &byte_starts,
                &byte_ends,
                &line_starts,
                &line_ends,
                &signatures,
                &docstrings,
                &parent_symbol_ids,
                &file_content_hashes,
                &content_hashes,
                &summaries,
            ],
        )?;
    }
    Ok(symbols.len())
}

pub fn upsert_file(conn: &mut impl GenericClient, file: &IndexedFile) -> anyhow::Result<()> {
    conn.execute(
        "INSERT INTO code_indexed_files (
            id, project_id, file_path, language, content_hash,
            symbol_count, byte_size, graph_synced, vectors_synced,
            graph_sync_attempted_at, vector_sync_attempted_at, indexed_at
        ) VALUES ($1,$2,$3,$4,$5,$6,$7,false,false,NULL,NULL,NOW())
        ON CONFLICT(id) DO UPDATE SET
            language=excluded.language,
            symbol_count=excluded.symbol_count,
            byte_size=excluded.byte_size,
            indexed_at=NOW(),
            last_referenced_at=NOW()",
        &[
            &id_param(&file.id)?,
            &id_param(&file.project_id)?,
            &file.file_path,
            &file.language,
            &file.content_hash,
            &to_i32(file.symbol_count),
            &to_i32(file.byte_size),
        ],
    )?;
    Ok(())
}

pub fn upsert_project_seed(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
    root_path: &std::path::Path,
    mode: IndexWriteMode,
) -> anyhow::Result<()> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let root_path = root_path.to_string_lossy().to_string();
    // Fence before the shared project row exists so a failed fence writes
    // nothing; the write below re-checks atomically and holds the share lock.
    if mode == IndexWriteMode::Primary {
        checkout_fence::require_registered_checkout(conn, &machine_id, &project_id, &root_path)?;
    }
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1)
         ON CONFLICT(id) DO UPDATE SET updated_at=NOW()",
        &[&project_id],
    )?;
    let written = match mode {
        IndexWriteMode::Primary => conn.execute(
            "WITH checkout AS (
                SELECT 1
                FROM project_checkouts
                WHERE machine_id = $1 AND project_id = $2 AND root_path = $3
                FOR SHARE
             )
             INSERT INTO code_indexed_project_states (
                machine_id, project_id, root_path, total_files, total_symbols,
                last_indexed_at, index_duration_ms
             )
             SELECT $1,$2,$3,0,0,NULL,0 FROM checkout
             ON CONFLICT(machine_id, project_id) DO UPDATE SET
                root_path=excluded.root_path,
                updated_at=NOW()",
            &[&machine_id, &project_id, &root_path],
        )?,
        IndexWriteMode::Overlay => conn.execute(
            "INSERT INTO code_indexed_project_states (
                machine_id, project_id, root_path, total_files, total_symbols,
                last_indexed_at, index_duration_ms
             ) VALUES ($1,$2,$3,0,0,NULL,0)
             ON CONFLICT(machine_id, project_id) DO UPDATE SET
                root_path=excluded.root_path,
                updated_at=NOW()",
            &[&machine_id, &project_id, &root_path],
        )?,
    };
    if written == 0 {
        return Err(checkout_fence::mismatch_error(
            conn,
            &machine_id,
            &project_id,
            &root_path,
        ));
    }
    Ok(())
}

pub fn upsert_content_chunks(
    conn: &mut impl GenericClient,
    chunks: &[ContentChunk],
) -> anyhow::Result<usize> {
    for batch in chunks.chunks(FILE_FACT_INSERT_BATCH_SIZE) {
        let ids: Vec<_> = batch
            .iter()
            .map(|chunk| id_param(&chunk.id))
            .collect::<anyhow::Result<_>>()?;
        let mut seen = HashSet::with_capacity(ids.len());
        let mut start = 0;
        for (index, &id) in ids.iter().enumerate() {
            // PostgreSQL cannot update one row twice in the same INSERT.
            // Split before a repeat so the first insert and later updates
            // still happen in the same order as the input.
            if !seen.insert(id) {
                insert_content_chunk_batch(conn, &ids[start..index], &batch[start..index])?;
                start = index;
                seen.clear();
                seen.insert(id);
            }
        }
        insert_content_chunk_batch(conn, &ids[start..], &batch[start..])?;
    }
    Ok(chunks.len())
}

fn insert_content_chunk_batch(
    conn: &mut impl GenericClient,
    ids: &[uuid::Uuid],
    chunks: &[ContentChunk],
) -> anyhow::Result<()> {
    let project_ids: Vec<_> = chunks
        .iter()
        .map(|chunk| id_param(&chunk.project_id))
        .collect::<anyhow::Result<_>>()?;
    let file_paths: Vec<_> = chunks
        .iter()
        .map(|chunk| chunk.file_path.as_str())
        .collect();
    let content_hashes: Vec<_> = chunks
        .iter()
        .map(|chunk| chunk.content_hash.as_str())
        .collect();
    let chunk_indices: Vec<_> = chunks
        .iter()
        .map(|chunk| to_i32(chunk.chunk_index))
        .collect();
    let line_starts: Vec<_> = chunks
        .iter()
        .map(|chunk| to_i32(chunk.line_start))
        .collect();
    let line_ends: Vec<_> = chunks.iter().map(|chunk| to_i32(chunk.line_end)).collect();
    let contents: Vec<_> = chunks.iter().map(|chunk| chunk.content.as_str()).collect();
    let languages: Vec<_> = chunks.iter().map(|chunk| chunk.language.as_str()).collect();
    conn.execute(
        "INSERT INTO code_content_chunks (
             id, project_id, file_path, content_hash, chunk_index,
             line_start, line_end, content, language, created_at
         )
         SELECT id, project_id, file_path, content_hash, chunk_index,
                line_start, line_end, content, language, NOW()
         FROM unnest(
             $1::uuid[], $2::uuid[], $3::text[], $4::text[], $5::int4[],
             $6::int4[], $7::int4[], $8::text[], $9::text[]
         ) AS chunk(id, project_id, file_path, content_hash, chunk_index,
                    line_start, line_end, content, language)
         ON CONFLICT (id) DO UPDATE SET
             content = excluded.content,
             line_start = excluded.line_start,
             line_end = excluded.line_end",
        &[
            &ids,
            &project_ids,
            &file_paths,
            &content_hashes,
            &chunk_indices,
            &line_starts,
            &line_ends,
            &contents,
            &languages,
        ],
    )?;
    Ok(())
}

pub fn upsert_project_stats(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project: &IndexedProject,
    mode: IndexWriteMode,
    advance_last_indexed_at: bool,
) -> anyhow::Result<()> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(&project.id)?;
    if mode == IndexWriteMode::Primary {
        checkout_fence::require_registered_checkout(
            conn,
            &machine_id,
            &project_id,
            &project.root_path,
        )?;
    }
    conn.execute(
        "INSERT INTO code_indexed_projects (id) VALUES ($1)
         ON CONFLICT(id) DO UPDATE SET updated_at=NOW()",
        &[&project_id],
    )?;
    let state_upsert = match mode {
        IndexWriteMode::Primary => {
            "WITH checkout AS (
            SELECT 1
            FROM project_checkouts
            WHERE machine_id = $1 AND project_id = $2 AND root_path = $3
            FOR SHARE
        )
        INSERT INTO code_indexed_project_states (
            machine_id, project_id, root_path, total_files, total_symbols,
            last_indexed_at, index_duration_ms, indexer_version
        ) SELECT $1,$2,$3,$4,$5,CASE WHEN $8 THEN NOW() END,$6,$7 FROM checkout
        ON CONFLICT(machine_id, project_id) DO UPDATE SET
            root_path=excluded.root_path,
            total_files=excluded.total_files,
            total_symbols=excluded.total_symbols,
            last_indexed_at=COALESCE(
                excluded.last_indexed_at,
                code_indexed_project_states.last_indexed_at
            ),
            index_duration_ms=excluded.index_duration_ms,
            indexer_version=COALESCE(
                excluded.indexer_version,
                code_indexed_project_states.indexer_version
            ),
            updated_at=NOW()"
        }
        IndexWriteMode::Overlay => {
            "INSERT INTO code_indexed_project_states (
            machine_id, project_id, root_path, total_files, total_symbols,
            last_indexed_at, index_duration_ms, indexer_version
        ) VALUES ($1,$2,$3,$4,$5,CASE WHEN $8 THEN NOW() END,$6,$7)
        ON CONFLICT(machine_id, project_id) DO UPDATE SET
            root_path=excluded.root_path,
            total_files=excluded.total_files,
            total_symbols=excluded.total_symbols,
            last_indexed_at=COALESCE(
                excluded.last_indexed_at,
                code_indexed_project_states.last_indexed_at
            ),
            index_duration_ms=excluded.index_duration_ms,
            indexer_version=COALESCE(
                excluded.indexer_version,
                code_indexed_project_states.indexer_version
            ),
            updated_at=NOW()"
        }
    };
    let written = conn.execute(
        state_upsert,
        &[
            &machine_id,
            &project_id,
            &project.root_path,
            &to_i32(project.total_files),
            &to_i32(project.total_symbols),
            &to_i32(project.index_duration_ms as usize),
            &project.indexer_version.as_deref(),
            &advance_last_indexed_at,
        ],
    )?;
    if written == 0 {
        return Err(checkout_fence::mismatch_error(
            conn,
            &machine_id,
            &project_id,
            &project.root_path,
        ));
    }
    Ok(())
}

pub fn project_indexer_version(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
) -> anyhow::Result<Option<String>> {
    let row = conn.query_opt(
        "SELECT indexer_version
         FROM code_indexed_project_states
         WHERE machine_id = $1 AND project_id = $2",
        &[&id_param(machine_id)?, &id_param(project_id)?],
    )?;
    Ok(row
        .map(|row| row.try_get::<_, Option<String>>("indexer_version"))
        .transpose()?
        .flatten())
}

/// Restore the prior stamp when repair's graph write stopped after the index pass.
pub(crate) fn restore_project_indexer_version(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
    interrupted_version: &str,
    previous_version: Option<&str>,
) -> anyhow::Result<()> {
    conn.execute(
        "UPDATE code_indexed_project_states
         SET indexer_version = $4
         WHERE machine_id = $1 AND project_id = $2 AND indexer_version = $3",
        &[
            &id_param(machine_id)?,
            &id_param(project_id)?,
            &interrupted_version,
            &previous_version,
        ],
    )?;
    Ok(())
}

/// The SQL condition that the `code_indexed_files` row aliased `f` names a version the DEFINES
/// writer gives an edge: a symbol row of that version with a non-empty name. The writer also drops
/// a symbol with an empty id, which a stored row never has (its id is a non-null uuid).
const WRITES_DEFINES_CONDITION: &str = "EXISTS (
              SELECT 1 FROM code_symbols sy
              WHERE sy.project_id = f.project_id
                AND sy.file_path = f.file_path
                AND sy.file_content_hash = f.content_hash
                AND sy.name <> ''
          )";

/// The SQL select-list columns `writes_defines` and `writes_imports` for the `code_indexed_files`
/// row aliased `f`: whether the graph writer gives its version a DEFINES edge (a symbol the
/// DEFINES writer keeps) and an IMPORTS edge (an import row whose module name the IMPORTS writer
/// keeps: not empty and not an unparsed import). The caller binds [`UNPARSED_IMPORT_PREFIX`] to
/// placeholder `$prefix_param`.
pub(crate) fn written_edge_kind_columns(prefix_param: usize) -> String {
    format!(
        "{WRITES_DEFINES_CONDITION} AS writes_defines,
         EXISTS (
              SELECT 1 FROM code_imports i
              WHERE i.project_id = f.project_id
                AND i.source_file = f.file_path
                AND i.content_hash = f.content_hash
                AND i.target_module <> ''
                AND NOT starts_with(i.target_module, ${prefix_param})
          ) AS writes_imports"
    )
}

/// Reads the `writes_defines` and `writes_imports` columns of [`written_edge_kind_columns`].
pub(crate) fn written_edge_kinds(row: &postgres::Row) -> anyhow::Result<WrittenEdgeKinds> {
    Ok(WrittenEdgeKinds {
        defines: row.try_get("writes_defines")?,
        imports: row.try_get("writes_imports")?,
    })
}

/// The files of `project_id` selected on `machine_id` whose selected version is graph-synced and
/// writes a DEFINES or an IMPORTS edge, in path order: the versions repair expects in the graph.
/// Each carries the edge kinds its version writes, the copies repair then checks it against.
pub fn graph_synced_files(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
) -> anyhow::Result<Vec<GraphSyncedFile>> {
    let rows = conn.query(
        &format!(
            "SELECT * FROM (
                 SELECT f.file_path, f.content_hash, {}
                 FROM code_indexed_file_states s
                 JOIN code_indexed_files f
                   ON f.project_id = s.project_id
                  AND f.file_path = s.file_path
                  AND f.content_hash = s.content_hash
                 WHERE s.machine_id = $1 AND s.project_id = $2 AND f.graph_synced
             ) v
             WHERE v.writes_defines OR v.writes_imports
             ORDER BY v.file_path",
            written_edge_kind_columns(3)
        ),
        &[
            &id_param(machine_id)?,
            &id_param(project_id)?,
            &UNPARSED_IMPORT_PREFIX,
        ],
    )?;
    rows.into_iter()
        .map(|row| {
            Ok(GraphSyncedFile {
                file_path: row.try_get("file_path")?,
                content_hash: row.try_get("content_hash")?,
                writes: written_edge_kinds(&row)?,
            })
        })
        .collect()
}

pub fn mark_graph_unsynced(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
    paths: &[String],
) -> anyhow::Result<usize> {
    if paths.is_empty() {
        return Ok(0);
    }
    let updated = conn.execute(
        "UPDATE code_indexed_files f
         SET graph_synced = FALSE, graph_sync_attempted_at = NULL
         FROM code_indexed_file_states s
         WHERE s.machine_id = $1 AND s.project_id = $2
           AND f.project_id = s.project_id
           AND f.file_path = s.file_path
           AND f.content_hash = s.content_hash
           AND f.file_path = ANY($3)",
        &[&id_param(machine_id)?, &id_param(project_id)?, &paths],
    )?;
    usize::try_from(updated).map_err(|_| anyhow::anyhow!("updated file count exceeds usize"))
}

pub fn upsert_imports(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    imports: &[ImportRelation],
) -> anyhow::Result<usize> {
    let project_id = id_param(project_id)?;
    conn.execute(
        "DELETE FROM code_imports
         WHERE project_id = $1 AND source_file = $2 AND content_hash = $3",
        &[&project_id, &file_path, &content_hash],
    )?;
    let mut rows_affected = 0usize;
    for batch in imports.chunks(FILE_FACT_INSERT_BATCH_SIZE) {
        let file_paths: Vec<_> = batch
            .iter()
            .map(|import| import.file_path.as_str())
            .collect();
        let modules: Vec<_> = batch
            .iter()
            .map(|import| import.module_name.as_str())
            .collect();
        rows_affected += conn.execute(
            "INSERT INTO code_imports (project_id, source_file, content_hash, target_module)
             SELECT $1, source_file, $2, target_module
             FROM unnest($3::text[], $4::text[]) AS incoming(source_file, target_module)
             ON CONFLICT (project_id, source_file, content_hash, target_module) DO NOTHING",
            &[&project_id, &content_hash, &file_paths, &modules],
        )? as usize;
    }
    Ok(rows_affected)
}

pub fn upsert_inheritance(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    inheritance: &[InheritanceRelation],
) -> anyhow::Result<usize> {
    let project_uuid = id_param(project_id)?;
    conn.execute(
        "DELETE FROM code_inheritance
         WHERE project_id = $1 AND file_path = $2 AND content_hash = $3",
        &[&project_uuid, &file_path, &content_hash],
    )?;
    let mut rows_affected = 0usize;
    for relation in inheritance {
        rows_affected += insert_inheritance(conn, project_id, content_hash, relation)?;
    }
    Ok(rows_affected)
}

fn insert_inheritance(
    conn: &mut impl GenericClient,
    project_id: &str,
    content_hash: &str,
    relation: &InheritanceRelation,
) -> anyhow::Result<usize> {
    let project_id = id_param(project_id)?;
    let source_symbol_id = opt_id_param(relation.source_symbol_id.as_deref().unwrap_or(""))?;
    let target_symbol_id = opt_id_param(relation.target_symbol_id.as_deref().unwrap_or(""))?;
    let rows = conn.execute(
        "INSERT INTO code_inheritance
         (project_id, source_symbol_id, source_name, source_kind, source_external_module,
          target_symbol_id, target_name, target_kind, target_external_module,
          heritage_kind, file_path, content_hash, line)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (
            project_id, file_path, content_hash,
            source_symbol_id, source_name, source_kind, source_external_module,
            target_symbol_id, target_name, target_kind, target_external_module,
            heritage_kind, line
         ) DO NOTHING",
        &[
            &project_id,
            &source_symbol_id,
            &relation.source_name,
            &relation.source_kind.as_str(),
            &relation.source_external_module.as_deref().unwrap_or(""),
            &target_symbol_id,
            &relation.target_name,
            &relation.target_kind.as_str(),
            &relation.target_external_module.as_deref().unwrap_or(""),
            &relation.heritage_kind.as_rel_type(),
            &relation.file_path,
            &content_hash,
            &to_i32(relation.line),
        ],
    )?;
    Ok(rows as usize)
}

/// Replace a pending inheritance row with an independently promoted form.
/// A source hit clears only `source_external_module`; a target hit clears only
/// `target_external_module`. A miss is not rewritten here.
pub fn promote_inheritance_row(
    conn: &mut impl GenericClient,
    project_id: &str,
    original: &InheritanceRelation,
    resolved: &InheritanceRelation,
) -> anyhow::Result<()> {
    let project_uuid = id_param(project_id)?;
    let source_symbol_id = opt_id_param(original.source_symbol_id.as_deref().unwrap_or(""))?;
    let target_symbol_id = opt_id_param(original.target_symbol_id.as_deref().unwrap_or(""))?;
    let deleted = conn.execute(
        "DELETE FROM code_inheritance
         WHERE project_id = $1
           AND file_path = $2
           AND content_hash = $3
           AND source_symbol_id IS NOT DISTINCT FROM $4
           AND source_name = $5
           AND source_kind = $6
           AND source_external_module = $7
           AND target_symbol_id IS NOT DISTINCT FROM $8
           AND target_name = $9
           AND target_kind = $10
           AND target_external_module = $11
           AND heritage_kind = $12
           AND line = $13",
        &[
            &project_uuid,
            &original.file_path,
            &original.content_hash,
            &source_symbol_id,
            &original.source_name,
            &original.source_kind.as_str(),
            &original.source_external_module.as_deref().unwrap_or(""),
            &target_symbol_id,
            &original.target_name,
            &original.target_kind.as_str(),
            &original.target_external_module.as_deref().unwrap_or(""),
            &original.heritage_kind.as_rel_type(),
            &to_i32(original.line),
        ],
    )?;
    if deleted == 1 {
        insert_inheritance(conn, project_id, &original.content_hash, resolved)?;
    }
    Ok(())
}

const LOCAL_IMPORT_PROMOTION_BATCH_SIZE: usize = 500;

/// Replace pending `local_import` call rows with their resolved forms. Each
/// `originals[i]` is a pending row (identified by its persisted columns) and
/// `resolved[i]` replaces it: a `Symbol` target on a hit, `Unresolved` on a miss.
/// Each chunk runs one batched delete and one batched insert. Used by the
/// post-write local-import resolution pass.
pub fn promote_local_import_calls(
    conn: &mut impl GenericClient,
    project_id: &str,
    originals: &[CallRelation],
    resolved: &[CallRelation],
) -> anyhow::Result<()> {
    anyhow::ensure!(
        originals.len() == resolved.len(),
        "local-import promotion needs one resolved call per pending row"
    );
    let project_uuid = id_param(project_id)?;
    let mut timings = IndexTimings::counted("local_import_calls.promotion");
    for (pending, replacements) in originals
        .chunks(LOCAL_IMPORT_PROMOTION_BATCH_SIZE)
        .zip(resolved.chunks(LOCAL_IMPORT_PROMOTION_BATCH_SIZE))
    {
        delete_pending_local_import_calls(conn, &project_uuid, pending)?;
        timings.statement_completed();
        let rows = pending
            .iter()
            .zip(replacements)
            .map(|(original, replacement)| (original.content_hash.as_str(), replacement))
            .collect::<Vec<_>>();
        calls::insert_call_batch(conn, &project_uuid, &rows)?;
        timings.statement_completed();
    }
    Ok(())
}

/// Delete each pending row by its persisted columns. Pending rows carry no callee,
/// and a NULL caller means module scope, so the caller predicate is NULL-aware.
fn delete_pending_local_import_calls(
    conn: &mut impl GenericClient,
    project_uuid: &uuid::Uuid,
    originals: &[CallRelation],
) -> anyhow::Result<()> {
    let caller_symbol_ids = originals
        .iter()
        .map(|call| opt_id_param(&call.caller_symbol_id))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let callee_names = originals
        .iter()
        .map(|call| call.callee_name.clone())
        .collect::<Vec<_>>();
    let external_modules = originals
        .iter()
        .map(|call| call.callee_external_module.clone().unwrap_or_default())
        .collect::<Vec<_>>();
    let file_paths = originals
        .iter()
        .map(|call| call.file_path.clone())
        .collect::<Vec<_>>();
    let content_hashes = originals
        .iter()
        .map(|call| call.content_hash.clone())
        .collect::<Vec<_>>();
    let lines = originals
        .iter()
        .map(|call| to_i32(call.line))
        .collect::<Vec<_>>();
    conn.execute(
        "DELETE FROM code_calls AS c
         USING unnest(
            $2::uuid[], $3::text[], $4::text[], $5::text[], $6::text[], $7::int4[]
         ) AS p(
            caller_symbol_id, callee_name, callee_external_module,
            file_path, content_hash, line
         )
         WHERE c.project_id = $1
           AND c.callee_symbol_id IS NULL
           AND c.callee_target_kind = 'local_import'
           AND c.caller_symbol_id IS NOT DISTINCT FROM p.caller_symbol_id
           AND c.callee_name = p.callee_name
           AND c.callee_external_module = p.callee_external_module
           AND c.file_path = p.file_path
           AND c.content_hash = p.content_hash
           AND c.line = p.line",
        &[
            project_uuid,
            &caller_symbol_ids,
            &callee_names,
            &external_modules,
            &file_paths,
            &content_hashes,
            &lines,
        ],
    )?;
    Ok(())
}

fn to_i32(value: usize) -> i32 {
    value.min(i32::MAX as usize) as i32
}

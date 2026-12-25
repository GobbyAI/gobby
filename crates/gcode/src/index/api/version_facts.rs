//! Version-scoped replacement of a content version's child fact rows.
//!
//! Each writer replaces the stored rows of one `(project, file, content hash)` version with
//! a proposal. One statement deletes the stored rows the entire proposal no longer holds,
//! compared on full row identity with NULL-safe equality, and batched inserts add only the
//! rows not already stored. Rows the proposal keeps are left untouched, so an unchanged
//! reparse writes no row version. Callers hold the version's `code_indexed_files` row lock
//! (taken by `upsert_file`) for the whole replacement.

use std::collections::{HashMap, HashSet};

use postgres::GenericClient;

use super::{FILE_FACT_INSERT_BATCH_SIZE, to_i32};
use crate::db::{id_param, opt_id_param};
use crate::models::{CallRelation, ContentChunk, ImportRelation, InheritanceRelation, Symbol};

/// Refuses a row whose own file path, or populated content hash, names another version.
/// An empty row hash is the parser's unset sentinel; the stored hash always comes from
/// the requested scope.
fn ensure_row_scope(
    kind: &str,
    row_file_path: &str,
    row_content_hash: &str,
    file_path: &str,
    content_hash: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        row_file_path == file_path,
        "{kind} row for {row_file_path} cannot be written to {file_path}"
    );
    anyhow::ensure!(
        row_content_hash.is_empty() || row_content_hash == content_hash,
        "{kind} row for content {row_content_hash} cannot be written to content {content_hash}"
    );
    Ok(())
}

pub(crate) fn ensure_calls_scope(
    file_path: &str,
    content_hash: &str,
    calls: &[CallRelation],
) -> anyhow::Result<()> {
    calls.iter().try_for_each(|call| {
        ensure_row_scope(
            "call",
            &call.file_path,
            &call.content_hash,
            file_path,
            content_hash,
        )
    })
}

pub(crate) fn ensure_imports_scope(
    file_path: &str,
    imports: &[ImportRelation],
) -> anyhow::Result<()> {
    imports
        .iter()
        .try_for_each(|import| ensure_row_scope("import", &import.file_path, "", file_path, ""))
}

pub(crate) fn ensure_inheritance_scope(
    file_path: &str,
    content_hash: &str,
    inheritance: &[InheritanceRelation],
) -> anyhow::Result<()> {
    inheritance.iter().try_for_each(|relation| {
        ensure_row_scope(
            "inheritance",
            &relation.file_path,
            &relation.content_hash,
            file_path,
            content_hash,
        )
    })
}

pub(crate) fn ensure_chunks_scope(
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    chunks: &[ContentChunk],
) -> anyhow::Result<()> {
    chunks.iter().try_for_each(|chunk| {
        anyhow::ensure!(
            chunk.project_id == project_id,
            "content chunk for project {} cannot be written to project {project_id}",
            chunk.project_id
        );
        ensure_row_scope(
            "content chunk",
            &chunk.file_path,
            &chunk.content_hash,
            file_path,
            content_hash,
        )
    })
}

/// Symbols carry their version in their own columns, so each must name the requested one.
pub(crate) fn ensure_symbols_scope(
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    symbols: &[Symbol],
) -> anyhow::Result<()> {
    symbols.iter().try_for_each(|symbol| {
        anyhow::ensure!(
            symbol.project_id == project_id
                && symbol.file_path == file_path
                && symbol.file_content_hash == content_hash,
            "symbol {} of {}@{} cannot be written to {file_path}@{content_hash}",
            symbol.qualified_name,
            symbol.file_path,
            symbol.file_content_hash
        );
        Ok(())
    })
}

/// Replaces the version's import rows with `imports`. Returns the number of distinct
/// proposed imports.
pub fn upsert_imports(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    imports: &[ImportRelation],
) -> anyhow::Result<usize> {
    ensure_imports_scope(file_path, imports)?;
    let project_id = id_param(project_id)?;
    let modules = imports
        .iter()
        .map(|import| import.module_name.as_str())
        .collect::<Vec<_>>();
    conn.execute(
        "DELETE FROM code_imports
         WHERE project_id = $1 AND source_file = $2 AND content_hash = $3
           AND target_module <> ALL($4::text[])",
        &[&project_id, &file_path, &content_hash, &modules],
    )?;
    for batch in modules.chunks(FILE_FACT_INSERT_BATCH_SIZE) {
        conn.execute(
            "INSERT INTO code_imports (project_id, source_file, content_hash, target_module)
             SELECT DISTINCT $1::uuid, $2::text, $3::text, incoming.target_module
             FROM unnest($4::text[]) AS incoming(target_module)
             WHERE NOT EXISTS (
                SELECT 1 FROM code_imports AS stored
                WHERE stored.project_id = $1 AND stored.source_file = $2
                  AND stored.content_hash = $3
                  AND stored.target_module = incoming.target_module
             )",
            &[&project_id, &file_path, &content_hash, &batch],
        )?;
    }
    Ok(modules.iter().collect::<HashSet<_>>().len())
}

/// Inheritance identity columns, with empty-id sentinels mapped to NULL.
struct InheritanceColumns {
    source_symbol_ids: Vec<Option<uuid::Uuid>>,
    source_names: Vec<String>,
    source_kinds: Vec<String>,
    source_external_modules: Vec<String>,
    target_symbol_ids: Vec<Option<uuid::Uuid>>,
    target_names: Vec<String>,
    target_kinds: Vec<String>,
    target_external_modules: Vec<String>,
    heritage_kinds: Vec<String>,
    lines: Vec<i32>,
}

impl InheritanceColumns {
    fn new(inheritance: &[InheritanceRelation]) -> anyhow::Result<Self> {
        Ok(Self {
            source_symbol_ids: inheritance
                .iter()
                .map(|relation| opt_id_param(relation.source_symbol_id.as_deref().unwrap_or("")))
                .collect::<anyhow::Result<_>>()?,
            source_names: inheritance.iter().map(|r| r.source_name.clone()).collect(),
            source_kinds: inheritance
                .iter()
                .map(|r| r.source_kind.as_str().to_string())
                .collect(),
            source_external_modules: inheritance
                .iter()
                .map(|r| r.source_external_module.clone().unwrap_or_default())
                .collect(),
            target_symbol_ids: inheritance
                .iter()
                .map(|relation| opt_id_param(relation.target_symbol_id.as_deref().unwrap_or("")))
                .collect::<anyhow::Result<_>>()?,
            target_names: inheritance.iter().map(|r| r.target_name.clone()).collect(),
            target_kinds: inheritance
                .iter()
                .map(|r| r.target_kind.as_str().to_string())
                .collect(),
            target_external_modules: inheritance
                .iter()
                .map(|r| r.target_external_module.clone().unwrap_or_default())
                .collect(),
            heritage_kinds: inheritance
                .iter()
                .map(|r| r.heritage_kind.as_rel_type().to_string())
                .collect(),
            lines: inheritance.iter().map(|r| to_i32(r.line)).collect(),
        })
    }

    fn distinct_len(&self) -> usize {
        (0..self.lines.len())
            .map(|i| {
                (
                    self.source_symbol_ids[i],
                    &self.source_names[i],
                    &self.source_kinds[i],
                    &self.source_external_modules[i],
                    self.target_symbol_ids[i],
                    &self.target_names[i],
                    &self.target_kinds[i],
                    &self.target_external_modules[i],
                    &self.heritage_kinds[i],
                    self.lines[i],
                )
            })
            .collect::<HashSet<_>>()
            .len()
    }
}

const INHERITANCE_PROPOSAL: &str = "unnest(
        $4::uuid[], $5::text[], $6::text[], $7::text[], $8::uuid[],
        $9::text[], $10::text[], $11::text[], $12::text[], $13::int4[]
    ) AS p(
        source_symbol_id, source_name, source_kind, source_external_module, target_symbol_id,
        target_name, target_kind, target_external_module, heritage_kind, line
    )";

const INHERITANCE_MATCH: &str = "stored.source_symbol_id IS NOT DISTINCT FROM p.source_symbol_id
        AND stored.source_name = p.source_name
        AND stored.source_kind = p.source_kind
        AND stored.source_external_module = p.source_external_module
        AND stored.target_symbol_id IS NOT DISTINCT FROM p.target_symbol_id
        AND stored.target_name = p.target_name
        AND stored.target_kind = p.target_kind
        AND stored.target_external_module = p.target_external_module
        AND stored.heritage_kind = p.heritage_kind
        AND stored.line = p.line";

/// Replaces the version's inheritance rows with `inheritance`. Returns the number of
/// distinct proposed relations.
pub fn upsert_inheritance(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    inheritance: &[InheritanceRelation],
) -> anyhow::Result<usize> {
    ensure_inheritance_scope(file_path, content_hash, inheritance)?;
    let project_id = id_param(project_id)?;
    let all = InheritanceColumns::new(inheritance)?;
    conn.execute(
        &format!(
            "DELETE FROM code_inheritance AS stored
             WHERE stored.project_id = $1 AND stored.file_path = $2
               AND stored.content_hash = $3
               AND NOT EXISTS (SELECT 1 FROM {INHERITANCE_PROPOSAL} WHERE {INHERITANCE_MATCH})"
        ),
        &[
            &project_id,
            &file_path,
            &content_hash,
            &all.source_symbol_ids,
            &all.source_names,
            &all.source_kinds,
            &all.source_external_modules,
            &all.target_symbol_ids,
            &all.target_names,
            &all.target_kinds,
            &all.target_external_modules,
            &all.heritage_kinds,
            &all.lines,
        ],
    )?;
    for batch in inheritance.chunks(FILE_FACT_INSERT_BATCH_SIZE) {
        let rows = InheritanceColumns::new(batch)?;
        conn.execute(
            &format!(
                "INSERT INTO code_inheritance
                 (project_id, file_path, content_hash, source_symbol_id, source_name,
                  source_kind, source_external_module, target_symbol_id, target_name,
                  target_kind, target_external_module, heritage_kind, line)
                 SELECT DISTINCT $1::uuid, $2::text, $3::text, p.source_symbol_id,
                        p.source_name, p.source_kind, p.source_external_module,
                        p.target_symbol_id, p.target_name, p.target_kind,
                        p.target_external_module, p.heritage_kind, p.line
                 FROM {INHERITANCE_PROPOSAL}
                 WHERE NOT EXISTS (
                    SELECT 1 FROM code_inheritance AS stored
                    WHERE stored.project_id = $1 AND stored.file_path = $2
                      AND stored.content_hash = $3 AND {INHERITANCE_MATCH}
                 )"
            ),
            &[
                &project_id,
                &file_path,
                &content_hash,
                &rows.source_symbol_ids,
                &rows.source_names,
                &rows.source_kinds,
                &rows.source_external_modules,
                &rows.target_symbol_ids,
                &rows.target_names,
                &rows.target_kinds,
                &rows.target_external_modules,
                &rows.heritage_kinds,
                &rows.lines,
            ],
        )?;
    }
    Ok(all.distinct_len())
}

/// Replaces the version's content chunks with `chunks`. A repeated chunk id keeps its last
/// occurrence, as the id upsert did. Returns the number of chunks given.
pub fn replace_content_chunks(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    chunks: &[ContentChunk],
) -> anyhow::Result<usize> {
    ensure_chunks_scope(project_id, file_path, content_hash, chunks)?;
    let project_id = id_param(project_id)?;
    let mut last_by_id = HashMap::with_capacity(chunks.len());
    for (index, chunk) in chunks.iter().enumerate() {
        last_by_id.insert(id_param(&chunk.id)?, index);
    }
    let mut kept = last_by_id.into_iter().collect::<Vec<_>>();
    kept.sort_by_key(|(_, index)| *index);
    let ids = kept.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    let kept = kept
        .iter()
        .map(|(_, index)| &chunks[*index])
        .collect::<Vec<_>>();
    let chunk_indices = kept
        .iter()
        .map(|chunk| to_i32(chunk.chunk_index))
        .collect::<Vec<_>>();
    let line_starts = kept
        .iter()
        .map(|chunk| to_i32(chunk.line_start))
        .collect::<Vec<_>>();
    let line_ends = kept
        .iter()
        .map(|chunk| to_i32(chunk.line_end))
        .collect::<Vec<_>>();
    let contents = kept
        .iter()
        .map(|chunk| chunk.content.as_str())
        .collect::<Vec<_>>();
    let languages = kept
        .iter()
        .map(|chunk| chunk.language.as_str())
        .collect::<Vec<_>>();
    conn.execute(
        "DELETE FROM code_content_chunks AS stored
         WHERE stored.project_id = $1 AND stored.file_path = $2 AND stored.content_hash = $3
           AND NOT EXISTS (
              SELECT 1
              FROM unnest($4::uuid[], $5::int4[], $6::int4[], $7::int4[], $8::text[], $9::text[])
                AS p(id, chunk_index, line_start, line_end, content, language)
              WHERE stored.id = p.id AND stored.chunk_index = p.chunk_index
                AND stored.line_start = p.line_start AND stored.line_end = p.line_end
                AND stored.content = p.content
                AND stored.language IS NOT DISTINCT FROM p.language
           )",
        &[
            &project_id,
            &file_path,
            &content_hash,
            &ids,
            &chunk_indices,
            &line_starts,
            &line_ends,
            &contents,
            &languages,
        ],
    )?;
    let mut start = 0;
    while start < ids.len() {
        let end = (start + FILE_FACT_INSERT_BATCH_SIZE).min(ids.len());
        // A stored row with a proposed id survived the delete only if it equals the
        // proposal, so the id alone decides whether a chunk is new.
        conn.execute(
            "INSERT INTO code_content_chunks (
                 id, project_id, file_path, content_hash, chunk_index,
                 line_start, line_end, content, language, created_at
             )
             SELECT p.id, $1, $2, $3, p.chunk_index, p.line_start, p.line_end,
                    p.content, p.language, NOW()
             FROM unnest($4::uuid[], $5::int4[], $6::int4[], $7::int4[], $8::text[], $9::text[])
               AS p(id, chunk_index, line_start, line_end, content, language)
             WHERE NOT EXISTS (SELECT 1 FROM code_content_chunks AS stored WHERE stored.id = p.id)",
            &[
                &project_id,
                &file_path,
                &content_hash,
                &&ids[start..end],
                &&chunk_indices[start..end],
                &&line_starts[start..end],
                &&line_ends[start..end],
                &&contents[start..end],
                &&languages[start..end],
            ],
        )?;
        start = end;
    }
    Ok(chunks.len())
}

/// Locks the parent `code_indexed_files` rows of `owners` (file path, content hash) in id
/// order, at the strength a later graph-dirty `UPDATE` of the same rows needs. A promotion
/// takes this lock before it reads or changes any child row, so it serializes with every
/// version writer and with other promotions without a lock upgrade.
pub fn lock_version_owners<'a>(
    conn: &mut impl GenericClient,
    project_id: &str,
    owners: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> anyhow::Result<()> {
    let project_id = id_param(project_id)?;
    let (file_paths, content_hashes): (Vec<&str>, Vec<&str>) = owners.into_iter().unzip();
    conn.query(
        "SELECT 1 FROM code_indexed_files
         WHERE project_id = $1
           AND (file_path, content_hash) IN (SELECT * FROM unnest($2::text[], $3::text[]))
         ORDER BY id
         FOR NO KEY UPDATE",
        &[&project_id, &file_paths, &content_hashes],
    )?;
    Ok(())
}

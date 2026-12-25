use std::collections::HashMap;
use std::time::SystemTime;

use anyhow::bail;
use postgres::GenericClient;

use super::ids::{id_param, opt_id_string};
use crate::models::{
    CallRelation, CallTargetKind, HeritageKind, ImportRelation, InheritanceRelation, Symbol,
};
use crate::utils::i64_to_usize;

#[derive(Debug, Clone)]
pub struct GraphSyncAttempt {
    pub content_hash: String,
    pub attempted_at: SystemTime,
}

#[derive(Debug, Clone)]
pub struct VectorSyncAttempt {
    pub content_hash: String,
    pub attempted_at: SystemTime,
}

#[derive(Debug, Clone)]
pub struct GraphFileFacts {
    pub file_path: String,
    pub content_hash: String,
    pub imports: Vec<ImportRelation>,
    pub definitions: Vec<Symbol>,
    pub calls: Vec<CallRelation>,
    pub inheritance: Vec<InheritanceRelation>,
}

pub fn list_indexed_file_paths(
    conn: &mut impl GenericClient,
    project_id: &str,
    machine_id: &str,
) -> anyhow::Result<Vec<String>> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        "SELECT file_path
         FROM code_indexed_file_states
         WHERE machine_id = $1 AND project_id = $2
         ORDER BY file_path",
        &[&machine_id, &project_id],
    )?;
    rows.into_iter()
        .map(|row| row.try_get("file_path").map_err(Into::into))
        .collect()
}

/// File paths referenced by any machine's file-state for the project.
///
/// Projection orphan cleanup must compute its keep-set from this listing: a
/// shared projection row survives while any machine's file-state references
/// its path, so a machine-scoped listing would delete other machines' live
/// projection data.
pub fn list_all_machine_indexed_file_paths(
    conn: &mut impl GenericClient,
    project_id: &str,
) -> anyhow::Result<Vec<String>> {
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        "SELECT DISTINCT file_path
         FROM code_indexed_file_states
         WHERE project_id = $1
         ORDER BY file_path",
        &[&project_id],
    )?;
    rows.into_iter()
        .map(|row| row.try_get("file_path").map_err(Into::into))
        .collect()
}

pub fn indexed_project_exists(
    conn: &mut impl GenericClient,
    project_id: &str,
) -> anyhow::Result<bool> {
    let project_id = id_param(project_id)?;
    Ok(conn
        .query_opt(
            "SELECT 1 FROM code_indexed_projects WHERE id = $1",
            &[&project_id],
        )?
        .is_some())
}

pub fn read_graph_file_facts(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
) -> anyhow::Result<GraphFileFacts> {
    read_machine_graph_file_facts(
        conn,
        &gobby_core::machine::read_local_machine_id()?,
        project_id,
        file_path,
    )
}

pub(crate) fn read_machine_graph_file_facts(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
    file_path: &str,
) -> anyhow::Result<GraphFileFacts> {
    let machine_id = id_param(machine_id)?;
    let project_uuid = id_param(project_id)?;
    let content_hash: String = conn
        .query_one(
            "SELECT content_hash
             FROM code_indexed_file_states
             WHERE machine_id = $1 AND project_id = $2 AND file_path = $3",
            &[&machine_id, &project_uuid, &file_path],
        )?
        .try_get("content_hash")?;
    read_version_graph_facts(conn, project_id, file_path, &content_hash)
}

pub(crate) fn read_version_graph_facts(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
) -> anyhow::Result<GraphFileFacts> {
    let imports = read_imports_for_file(conn, project_id, file_path, content_hash)?;
    let definitions = read_symbols_for_file(conn, project_id, file_path, content_hash)?;
    let calls = read_calls_for_file(conn, project_id, file_path, content_hash)?;
    let inheritance = read_inheritance_for_file(conn, project_id, file_path, content_hash)?;

    Ok(GraphFileFacts {
        file_path: file_path.to_string(),
        content_hash: content_hash.to_string(),
        imports,
        definitions,
        calls,
        inheritance,
    })
}

pub fn mark_graph_sync_attempted(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
) -> anyhow::Result<Option<GraphSyncAttempt>> {
    mark_machine_graph_sync_attempted(
        conn,
        &gobby_core::machine::read_local_machine_id()?,
        project_id,
        file_path,
    )
}

pub(crate) fn mark_machine_graph_sync_attempted(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
    file_path: &str,
) -> anyhow::Result<Option<GraphSyncAttempt>> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let row = conn.query_opt(
        "UPDATE code_indexed_files cif
         SET graph_synced = false, graph_sync_attempted_at = NOW()
         FROM code_indexed_file_states cifs
         WHERE cifs.machine_id = $1
           AND cifs.project_id = $2 AND cifs.file_path = $3
           AND cif.project_id = cifs.project_id
           AND cif.file_path = cifs.file_path
           AND cif.content_hash = cifs.content_hash
         RETURNING cif.content_hash, cif.graph_sync_attempted_at",
        &[&machine_id, &project_id, &file_path],
    )?;
    row.map(|row| {
        Ok(GraphSyncAttempt {
            content_hash: row.try_get("content_hash")?,
            attempted_at: row.try_get("graph_sync_attempted_at")?,
        })
    })
    .transpose()
}

pub fn mark_graph_synced(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    attempted_at: SystemTime,
) -> anyhow::Result<bool> {
    mark_machine_graph_synced(
        conn,
        &gobby_core::machine::read_local_machine_id()?,
        project_id,
        file_path,
        content_hash,
        attempted_at,
    )
}

pub(crate) fn mark_machine_graph_synced(
    conn: &mut impl GenericClient,
    machine_id: &str,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    attempted_at: SystemTime,
) -> anyhow::Result<bool> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let succeeded: bool = conn
        .query_one(
            "WITH cas AS (
                UPDATE code_indexed_files cif
                SET graph_synced = true
                FROM code_indexed_file_states cifs
                WHERE cifs.machine_id = $1
                  AND cifs.project_id = $2 AND cifs.file_path = $3
                  AND cif.project_id = cifs.project_id
                  AND cif.file_path = cifs.file_path
                  AND cif.content_hash = cifs.content_hash
                  AND cif.content_hash = $4
                  AND cif.graph_sync_attempted_at IS NOT DISTINCT FROM $5
                RETURNING cif.file_path
             ), dirty AS (
                UPDATE code_indexed_files cif
                SET graph_synced = false, graph_sync_attempted_at = NULL
                WHERE NOT EXISTS (SELECT 1 FROM cas)
                  AND cif.project_id = $2 AND cif.file_path = $3
                  AND (cif.content_hash = $4 OR EXISTS (
                      SELECT 1 FROM code_indexed_file_states cifs
                      WHERE cifs.machine_id = $1
                        AND cifs.project_id = cif.project_id
                        AND cifs.file_path = cif.file_path
                        AND cifs.content_hash = cif.content_hash))
                RETURNING cif.file_path
             )
             SELECT EXISTS (SELECT 1 FROM cas) AS succeeded",
            &[
                &machine_id,
                &project_id,
                &file_path,
                &content_hash,
                &attempted_at,
            ],
        )?
        .try_get("succeeded")?;
    Ok(succeeded)
}

/// Clear graph-sync completion on the active content row without stamping a
/// cooloff. Promotion uses this so pending recovery can project the new typed
/// edge; do not call [`mark_graph_sync_attempted`] for that dirty.
pub fn dirty_graph_sync_for_file(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
) -> anyhow::Result<()> {
    let project_id = id_param(project_id)?;
    conn.execute(
        "UPDATE code_indexed_files cif
         SET graph_synced = false, graph_sync_attempted_at = NULL
         FROM code_indexed_file_states cifs
         WHERE cifs.project_id = $1
           AND cifs.file_path = $2
           AND cifs.content_hash = $3
           AND cif.project_id = cifs.project_id
           AND cif.file_path = cifs.file_path
           AND cif.content_hash = cifs.content_hash",
        &[&project_id, &file_path, &content_hash],
    )?;
    Ok(())
}

/// Reset the named projection flags on one content version. A flag passed as
/// `false` keeps its value and attempt stamp. Returns whether the version row
/// matched and at least one flag was named.
pub(crate) fn dirty_version_sync(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    vectors: bool,
    graph: bool,
) -> anyhow::Result<bool> {
    let project_id = id_param(project_id)?;
    let rows = conn.execute(
        "UPDATE code_indexed_files
         SET vectors_synced = CASE WHEN $4 THEN false ELSE vectors_synced END,
             vector_sync_attempted_at = CASE WHEN $4 THEN NULL ELSE vector_sync_attempted_at END,
             graph_synced = CASE WHEN $5 THEN false ELSE graph_synced END,
             graph_sync_attempted_at = CASE WHEN $5 THEN NULL ELSE graph_sync_attempted_at END
         WHERE project_id = $1
           AND file_path = $2
           AND content_hash = $3
           AND ($4 OR $5)",
        &[&project_id, &file_path, &content_hash, &vectors, &graph],
    )?;
    Ok(rows > 0)
}

/// Reset graph sync flags for every machine's referenced content rows.
///
/// `graph clear`/`graph rebuild` wipe the shared per-project projection, so
/// rows referenced only by other machines must also drop to unsynced or those
/// machines would never resync into the emptied projection.
pub fn reset_graph_sync_for_project(
    conn: &mut impl GenericClient,
    project_id: &str,
) -> anyhow::Result<u64> {
    Ok(reset_graph_sync_by_id(conn, id_param(project_id)?)?)
}

pub(crate) fn reset_graph_sync_by_id(
    conn: &mut impl GenericClient,
    project_id: uuid::Uuid,
) -> Result<u64, postgres::Error> {
    conn.execute(
        "UPDATE code_indexed_files cif
         SET graph_synced = false, graph_sync_attempted_at = NULL
         FROM code_indexed_file_states cifs
         WHERE cifs.project_id = $1
           AND cif.project_id = cifs.project_id
           AND cif.file_path = cifs.file_path
           AND cif.content_hash = cifs.content_hash",
        &[&project_id],
    )
}

/// The code overlay this session's own managed binding claims, read once from the database.
///
/// `None` when the binding claims no overlay, and for a session that is no managed principal at
/// all (its role is not a direct member of the gcode capability role, so it has no binding to
/// read; a superuser counts as a member of every role, hence the direct membership test).
pub fn session_overlay_claim(
    conn: &mut impl GenericClient,
) -> Result<Option<uuid::Uuid>, postgres::Error> {
    conn.query_one(
        "SELECT CASE WHEN EXISTS (
                         SELECT 1
                         FROM pg_catalog.pg_auth_members AS membership
                         JOIN pg_catalog.pg_roles AS member ON member.oid = membership.member
                         WHERE member.rolname = session_user
                           AND membership.roleid = 'gobby_gcode_capability'::regrole
                     )
                     THEN gobby_agent_auth.current_code_overlay_project_id()
                END",
        &[],
    )?
    .try_get(0)
}

/// Mark every pin of `overlay_project_id` on `machine_id` as not projected into the graph.
///
/// A graph clear empties the overlay's namespace, pinned copies included, so its pins must stop
/// claiming a projection or the pending-pin worker would never project them again.
pub fn reset_pin_graph_projection(
    conn: &mut impl GenericClient,
    machine_id: &str,
    overlay_project_id: &str,
) -> anyhow::Result<u64> {
    Ok(reset_pin_graph_by_id(
        conn,
        id_param(machine_id)?,
        id_param(overlay_project_id)?,
    )?)
}

pub(crate) fn reset_pin_graph_by_id(
    conn: &mut impl GenericClient,
    machine_id: uuid::Uuid,
    overlay_project_id: uuid::Uuid,
) -> Result<u64, postgres::Error> {
    conn.execute(
        "UPDATE code_overlay_pins
         SET graph_projected = false, graph_attempted_at = NULL
         WHERE machine_id = $1 AND overlay_project_id = $2",
        &[&machine_id, &overlay_project_id],
    )
}

pub fn mark_vector_sync_attempted(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
) -> anyhow::Result<Option<VectorSyncAttempt>> {
    let machine_id = id_param(&gobby_core::machine::read_local_machine_id()?)?;
    let project_id = id_param(project_id)?;
    let row = conn.query_opt(
        "UPDATE code_indexed_files cif
         SET vectors_synced = false, vector_sync_attempted_at = NOW()
         FROM code_indexed_file_states cifs
         WHERE cifs.machine_id = $1
           AND cifs.project_id = $2 AND cifs.file_path = $3
           AND cif.project_id = cifs.project_id
           AND cif.file_path = cifs.file_path
           AND cif.content_hash = cifs.content_hash
         RETURNING cif.content_hash, cif.vector_sync_attempted_at",
        &[&machine_id, &project_id, &file_path],
    )?;
    row.map(|row| {
        Ok(VectorSyncAttempt {
            content_hash: row.try_get("content_hash")?,
            attempted_at: row.try_get("vector_sync_attempted_at")?,
        })
    })
    .transpose()
}

/// Symbol ids the hub still holds for one file across every content version. A vector
/// point whose id is absent here is an orphan and may be deleted.
pub fn file_symbol_ids(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
) -> anyhow::Result<Vec<String>> {
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        "SELECT id::text AS id
         FROM code_symbols
         WHERE project_id = $1 AND file_path = $2
         ORDER BY id",
        &[&project_id, &file_path],
    )?;
    rows.into_iter()
        .map(|row| row.try_get("id").map_err(Into::into))
        .collect()
}

pub fn mark_vectors_synced(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    attempted_at: SystemTime,
) -> anyhow::Result<bool> {
    let machine_id = id_param(&gobby_core::machine::read_local_machine_id()?)?;
    let project_id = id_param(project_id)?;
    let succeeded: bool = conn
        .query_one(
            "WITH cas AS (
                UPDATE code_indexed_files cif
                SET vectors_synced = true
                FROM code_indexed_file_states cifs
                WHERE cifs.machine_id = $1
                  AND cifs.project_id = $2 AND cifs.file_path = $3
                  AND cif.project_id = cifs.project_id
                  AND cif.file_path = cifs.file_path
                  AND cif.content_hash = cifs.content_hash
                  AND cif.content_hash = $4
                  AND cif.vector_sync_attempted_at IS NOT DISTINCT FROM $5
                RETURNING cif.file_path
             ), dirty AS (
                UPDATE code_indexed_files cif
                SET vectors_synced = false, vector_sync_attempted_at = NULL
                WHERE NOT EXISTS (SELECT 1 FROM cas)
                  AND cif.project_id = $2 AND cif.file_path = $3
                  AND (cif.content_hash = $4 OR EXISTS (
                      SELECT 1 FROM code_indexed_file_states cifs
                      WHERE cifs.machine_id = $1
                        AND cifs.project_id = cif.project_id
                        AND cifs.file_path = cif.file_path
                        AND cifs.content_hash = cif.content_hash))
                RETURNING cif.file_path
             )
             SELECT EXISTS (SELECT 1 FROM cas) AS succeeded",
            &[
                &machine_id,
                &project_id,
                &file_path,
                &content_hash,
                &attempted_at,
            ],
        )?
        .try_get("succeeded")?;
    Ok(succeeded)
}

/// Mark this machine's not-yet-synced current files as attempted and return
/// each one's CAS token for [`mark_vectors_synced`]. Already-synced files keep
/// their flag, which is what lets an interrupted rebuild resume.
pub fn mark_unsynced_vector_sync_attempted(
    conn: &mut impl GenericClient,
    project_id: &str,
) -> anyhow::Result<HashMap<String, VectorSyncAttempt>> {
    let machine_id = id_param(&gobby_core::machine::read_local_machine_id()?)?;
    let project_id = id_param(project_id)?;
    conn.query(
        "UPDATE code_indexed_files cif
         SET vector_sync_attempted_at = NOW()
         FROM code_indexed_file_states cifs
         WHERE cifs.machine_id = $1 AND cifs.project_id = $2
           AND cif.project_id = cifs.project_id
           AND cif.file_path = cifs.file_path
           AND cif.content_hash = cifs.content_hash
           AND NOT cif.vectors_synced
         RETURNING cif.file_path, cif.content_hash, cif.vector_sync_attempted_at",
        &[&machine_id, &project_id],
    )?
    .into_iter()
    .map(|row| {
        Ok((
            row.try_get("file_path")?,
            VectorSyncAttempt {
                content_hash: row.try_get("content_hash")?,
                attempted_at: row.try_get("vector_sync_attempted_at")?,
            },
        ))
    })
    .collect()
}

/// Reset vector sync flags for every machine's referenced content rows.
///
/// `vector clear`/`vector rebuild` wipe the shared per-project Qdrant
/// collection, so rows referenced only by other machines must also drop to
/// unsynced or those machines would never resync into the emptied collection.
pub fn reset_vectors_sync_for_project(
    conn: &mut impl GenericClient,
    project_id: &str,
) -> anyhow::Result<u64> {
    Ok(reset_vectors_sync_by_id(conn, id_param(project_id)?)?)
}

pub(crate) fn reset_vectors_sync_by_id(
    conn: &mut impl GenericClient,
    project_id: uuid::Uuid,
) -> Result<u64, postgres::Error> {
    conn.execute(
        "UPDATE code_indexed_files cif
         SET vectors_synced = false, vector_sync_attempted_at = NULL
         FROM code_indexed_file_states cifs
         WHERE cifs.project_id = $1
           AND cif.project_id = cifs.project_id
           AND cif.file_path = cifs.file_path
           AND cif.content_hash = cifs.content_hash",
        &[&project_id],
    )
}

/// Active visible `(source_file, target_module)` pairs for this machine's
/// current content hashes. MCG seed equivalence (plan 3.3) unions these with
/// path-derived aliases; do not persist a provider file on IMPORTS edges.
#[cfg(test)]
pub fn read_active_imports(
    conn: &mut impl GenericClient,
    project_id: &str,
    machine_id: &str,
) -> anyhow::Result<Vec<ImportRelation>> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        "SELECT ci.source_file, ci.target_module
         FROM code_imports ci
         JOIN code_indexed_file_states cifs
           ON cifs.project_id = ci.project_id
          AND cifs.file_path = ci.source_file
          AND cifs.content_hash = ci.content_hash
          AND cifs.machine_id = $1
         WHERE ci.project_id = $2
         ORDER BY ci.source_file, ci.target_module",
        &[&machine_id, &project_id],
    )?;
    rows.into_iter()
        .map(|row| {
            Ok(ImportRelation {
                file_path: row.try_get("source_file")?,
                module_name: row.try_get("target_module")?,
            })
        })
        .collect()
}

fn read_imports_for_file(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
) -> anyhow::Result<Vec<ImportRelation>> {
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        "SELECT source_file, target_module
         FROM code_imports
         WHERE project_id = $1 AND source_file = $2 AND content_hash = $3
         ORDER BY target_module",
        &[&project_id, &file_path, &content_hash],
    )?;
    rows.into_iter()
        .map(|row| {
            Ok(ImportRelation {
                file_path: row.try_get("source_file")?,
                module_name: row.try_get("target_module")?,
            })
        })
        .collect()
}

fn read_symbols_for_file(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
) -> anyhow::Result<Vec<Symbol>> {
    let project_id = id_param(project_id)?;
    let query = format!(
        "SELECT {} FROM code_symbols s
         WHERE s.project_id = $1 AND s.file_path = $2 AND s.file_content_hash = $3
         ORDER BY s.line_start, s.byte_start",
        symbol_select_columns("s")
    );
    let rows = conn.query(&query, &[&project_id, &file_path, &content_hash])?;
    rows.iter().map(Symbol::from_row).collect()
}

fn read_inheritance_for_file(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
) -> anyhow::Result<Vec<InheritanceRelation>> {
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        &format!(
            "SELECT {INHERITANCE_SELECT}
             FROM code_inheritance ci
             WHERE ci.project_id = $1 AND ci.file_path = $2 AND ci.content_hash = $3
             ORDER BY ci.line, ci.source_name, ci.target_name"
        ),
        &[&project_id, &file_path, &content_hash],
    )?;
    rows.iter().map(inheritance_relation_from_row).collect()
}

fn read_calls_for_file(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
) -> anyhow::Result<Vec<CallRelation>> {
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        "SELECT c.caller_symbol_id, c.callee_symbol_id, c.callee_name,
                c.callee_target_kind, c.callee_external_module, c.file_path, c.content_hash,
                c.line::BIGINT AS line,
                callee.file_path AS callee_file_path,
                callee.file_content_hash AS callee_file_content_hash
         FROM code_calls c
         LEFT JOIN code_symbols callee ON callee.id = c.callee_symbol_id
         WHERE c.project_id = $1 AND c.file_path = $2 AND c.content_hash = $3
         ORDER BY line, c.caller_symbol_id, c.callee_name",
        &[&project_id, &file_path, &content_hash],
    )?;
    rows.iter()
        .map(|row| {
            let mut call = call_relation_from_row(row)?;
            // The callee's version identity stamps its graph placeholder. An
            // unresolved callee has no symbol row, so both stay None.
            call.callee_file_path = row.try_get("callee_file_path")?;
            call.callee_file_content_hash = row.try_get("callee_file_content_hash")?;
            Ok(call)
        })
        .collect()
}

fn call_relation_from_row(row: &postgres::Row) -> anyhow::Result<CallRelation> {
    let target_kind: String = row.try_get("callee_target_kind")?;
    let callee_external_module: String = row.try_get("callee_external_module")?;
    Ok(CallRelation {
        // NULL caller means module scope; the domain keeps the "" sentinel.
        caller_symbol_id: opt_id_string(row, "caller_symbol_id")?.unwrap_or_default(),
        callee_symbol_id: opt_id_string(row, "callee_symbol_id")?,
        callee_file_path: None,
        callee_file_content_hash: None,
        callee_name: row.try_get("callee_name")?,
        callee_target_kind: call_target_kind_from_str(&target_kind)?,
        callee_external_module: non_empty(callee_external_module),
        file_path: row.try_get("file_path")?,
        content_hash: row.try_get("content_hash")?,
        line: i64_to_usize(row.try_get("line")?, "line")?,
    })
}

/// Read the pending `local_import` calls written for `file_paths` during the
/// current index run. Each returned `CallRelation` carries its candidate target
/// files in `callee_external_module` (see `CallRelation::with_local_import_target`).
pub fn read_local_import_calls(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_paths: &[String],
) -> anyhow::Result<Vec<CallRelation>> {
    if file_paths.is_empty() {
        return Ok(Vec::new());
    }
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        "SELECT caller_symbol_id, callee_symbol_id, callee_name,
                callee_target_kind, callee_external_module, file_path, content_hash,
                line::BIGINT AS line
         FROM code_calls
         WHERE project_id = $1 AND file_path = ANY($2)
           AND callee_target_kind = 'local_import'
         ORDER BY file_path, line, caller_symbol_id, callee_name",
        &[&project_id, &file_paths],
    )?;
    rows.iter().map(call_relation_from_row).collect()
}

pub fn read_project_local_import_calls(
    conn: &mut impl GenericClient,
    project_id: &str,
) -> anyhow::Result<Vec<CallRelation>> {
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        "SELECT caller_symbol_id, callee_symbol_id, callee_name,
                callee_target_kind, callee_external_module, file_path, content_hash,
                line::BIGINT AS line
         FROM code_calls
         WHERE project_id = $1 AND callee_target_kind = 'local_import'
         ORDER BY file_path, line, caller_symbol_id, callee_name",
        &[&project_id],
    )?;
    rows.iter().map(call_relation_from_row).collect()
}

const INHERITANCE_SELECT: &str = "ci.source_symbol_id, ci.source_name, ci.source_kind,
                ci.source_external_module, ci.target_symbol_id, ci.target_name,
                ci.target_kind, ci.target_external_module, ci.heritage_kind,
                ci.file_path, ci.content_hash, ci.line::BIGINT AS line";

fn inheritance_relation_from_row(row: &postgres::Row) -> anyhow::Result<InheritanceRelation> {
    let source_kind: String = row.try_get("source_kind")?;
    let target_kind: String = row.try_get("target_kind")?;
    let source_external_module: String = row.try_get("source_external_module")?;
    let target_external_module: String = row.try_get("target_external_module")?;
    let heritage_kind: String = row.try_get("heritage_kind")?;
    Ok(InheritanceRelation {
        source_symbol_id: opt_id_string(row, "source_symbol_id")?,
        source_name: row.try_get("source_name")?,
        source_kind: call_target_kind_from_str(&source_kind)?,
        source_external_module: non_empty(source_external_module),
        target_symbol_id: opt_id_string(row, "target_symbol_id")?,
        target_name: row.try_get("target_name")?,
        target_kind: call_target_kind_from_str(&target_kind)?,
        target_external_module: non_empty(target_external_module),
        heritage_kind: heritage_kind_from_str(&heritage_kind)?,
        file_path: row.try_get("file_path")?,
        content_hash: row.try_get("content_hash")?,
        line: i64_to_usize(row.try_get("line")?, "line")?,
    })
}

/// Pending LocalImport inheritance rows owned by `file_paths` on this machine's
/// active content hash. Inactive retained rows are excluded.
pub fn read_local_import_inheritance(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_paths: &[String],
    machine_id: &str,
) -> anyhow::Result<Vec<InheritanceRelation>> {
    if file_paths.is_empty() {
        return Ok(Vec::new());
    }
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        &format!(
            "SELECT {INHERITANCE_SELECT}
             FROM code_inheritance ci
             JOIN code_indexed_file_states cifs
               ON cifs.project_id = ci.project_id
              AND cifs.file_path = ci.file_path
              AND cifs.content_hash = ci.content_hash
              AND cifs.machine_id = $1
             WHERE ci.project_id = $2 AND ci.file_path = ANY($3)
               AND (ci.source_kind = 'local_import' OR ci.target_kind = 'local_import')
             ORDER BY ci.file_path, ci.line, ci.source_name, ci.target_name"
        ),
        &[&machine_id, &project_id, &file_paths],
    )?;
    rows.iter().map(inheritance_relation_from_row).collect()
}

/// Project-wide pending LocalImport inheritance rows on this machine's active
/// content. Used for provider-later recovery and full-index sweeps.
pub fn read_project_local_import_inheritance(
    conn: &mut impl GenericClient,
    project_id: &str,
    machine_id: &str,
) -> anyhow::Result<Vec<InheritanceRelation>> {
    let machine_id = id_param(machine_id)?;
    let project_id = id_param(project_id)?;
    let rows = conn.query(
        &format!(
            "SELECT {INHERITANCE_SELECT}
             FROM code_inheritance ci
             JOIN code_indexed_file_states cifs
               ON cifs.project_id = ci.project_id
              AND cifs.file_path = ci.file_path
              AND cifs.content_hash = ci.content_hash
              AND cifs.machine_id = $1
             WHERE ci.project_id = $2
               AND (ci.source_kind = 'local_import' OR ci.target_kind = 'local_import')
             ORDER BY ci.file_path, ci.line, ci.source_name, ci.target_name"
        ),
        &[&machine_id, &project_id],
    )?;
    rows.iter().map(inheritance_relation_from_row).collect()
}

fn non_empty(value: String) -> Option<String> {
    if value.is_empty() { None } else { Some(value) }
}

fn heritage_kind_from_str(value: &str) -> anyhow::Result<HeritageKind> {
    match value {
        "INHERITS" => Ok(HeritageKind::Inherits),
        "EXTENDS" => Ok(HeritageKind::Extends),
        "IMPLEMENTS" => Ok(HeritageKind::Implements),
        other => bail!("unknown code_inheritance.heritage_kind `{other}`"),
    }
}

fn call_target_kind_from_str(value: &str) -> anyhow::Result<CallTargetKind> {
    match value {
        "symbol" => Ok(CallTargetKind::Symbol),
        "unresolved" => Ok(CallTargetKind::Unresolved),
        "external" => Ok(CallTargetKind::External),
        // A completed index run rewrites every `local_import` row to `symbol` or
        // `unresolved`, but an interrupted run can leave one behind; parse it so
        // read-back (and the post-write resolver) never hard-errors.
        "local_import" => Ok(CallTargetKind::LocalImport),
        other => bail!("unknown code_calls.callee_target_kind `{other}`"),
    }
}

pub fn symbol_select_columns(alias: &str) -> String {
    assert!(
        safe_symbol_select_alias(alias),
        "symbol_select_columns alias must be empty or a safe SQL identifier"
    );
    let prefix = if alias.is_empty() {
        String::new()
    } else {
        format!("{alias}.")
    };
    format!(
        "{p}id, {p}project_id, {p}file_path, {p}name, {p}qualified_name, \
         {p}kind, {p}language, {p}byte_start::BIGINT AS byte_start, \
         {p}byte_end::BIGINT AS byte_end, {p}line_start::BIGINT AS line_start, \
         {p}line_end::BIGINT AS line_end, {p}signature, {p}docstring, \
         {p}parent_symbol_id, {p}file_content_hash, {p}content_hash, {p}summary, \
         {p}created_at::TEXT AS created_at, {p}updated_at::TEXT AS updated_at",
        p = prefix
    )
}

fn safe_symbol_select_alias(alias: &str) -> bool {
    if alias.is_empty() {
        return true;
    }
    let mut chars = alias.chars();
    chars
        .next()
        .is_some_and(|ch| ch == '_' || ch.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

#[cfg(test)]
#[path = "queries_cas_tests.rs"]
mod queries_cas_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_select_columns_accepts_empty_or_safe_alias() {
        assert!(symbol_select_columns("").starts_with("id, project_id"));
        assert!(symbol_select_columns("cs").starts_with("cs.id, cs.project_id"));
        assert!(symbol_select_columns("_symbols1").starts_with("_symbols1.id"));
    }

    #[test]
    #[should_panic(expected = "safe SQL identifier")]
    fn symbol_select_columns_rejects_unsafe_alias() {
        let _ = symbol_select_columns("cs;DROP TABLE code_symbols");
    }
}

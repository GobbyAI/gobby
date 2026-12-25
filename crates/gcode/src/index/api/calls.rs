use std::collections::HashSet;

use postgres::GenericClient;

use crate::db::{id_param, opt_id_param};
use crate::models::CallRelation;

use super::to_i32;

const CALL_UPSERT_BATCH_SIZE: usize = 500;

/// Call identity columns below the version scope, with empty-id sentinels mapped to NULL.
struct CallColumns {
    caller_symbol_ids: Vec<Option<uuid::Uuid>>,
    callee_symbol_ids: Vec<Option<uuid::Uuid>>,
    callee_names: Vec<String>,
    callee_target_kinds: Vec<String>,
    callee_external_modules: Vec<String>,
    lines: Vec<i32>,
}

impl CallColumns {
    fn new(calls: &[CallRelation]) -> anyhow::Result<Self> {
        Ok(Self {
            caller_symbol_ids: calls
                .iter()
                .map(|call| opt_id_param(&call.caller_symbol_id))
                .collect::<anyhow::Result<_>>()?,
            callee_symbol_ids: calls
                .iter()
                .map(|call| opt_id_param(call.callee_symbol_id.as_deref().unwrap_or("")))
                .collect::<anyhow::Result<_>>()?,
            callee_names: calls.iter().map(|call| call.callee_name.clone()).collect(),
            callee_target_kinds: calls
                .iter()
                .map(|call| call.callee_target_kind.as_str().to_string())
                .collect(),
            callee_external_modules: calls
                .iter()
                .map(|call| call.callee_external_module.clone().unwrap_or_default())
                .collect(),
            lines: calls.iter().map(|call| to_i32(call.line)).collect(),
        })
    }

    fn distinct_len(&self) -> usize {
        (0..self.lines.len())
            .map(|i| {
                (
                    self.caller_symbol_ids[i],
                    self.callee_symbol_ids[i],
                    &self.callee_names[i],
                    &self.callee_target_kinds[i],
                    &self.callee_external_modules[i],
                    self.lines[i],
                )
            })
            .collect::<HashSet<_>>()
            .len()
    }
}

const CALL_PROPOSAL: &str = "unnest(
        $4::uuid[], $5::uuid[], $6::text[], $7::text[], $8::text[], $9::int4[]
    ) AS p(
        caller_symbol_id, callee_symbol_id, callee_name, callee_target_kind,
        callee_external_module, line
    )";

// The unique key is NULLS NOT DISTINCT, so identity compares the nullable ids the same way.
const CALL_MATCH: &str = "stored.caller_symbol_id IS NOT DISTINCT FROM p.caller_symbol_id
        AND stored.callee_symbol_id IS NOT DISTINCT FROM p.callee_symbol_id
        AND stored.callee_name = p.callee_name
        AND stored.callee_target_kind = p.callee_target_kind
        AND stored.callee_external_module = p.callee_external_module
        AND stored.line = p.line";

/// Replaces the version's call rows with `calls`: one statement deletes the stored calls
/// the entire proposal no longer holds, and batched inserts add only calls not already
/// stored. Returns the number of distinct proposed calls.
pub fn upsert_calls(
    conn: &mut impl GenericClient,
    project_id: &str,
    file_path: &str,
    content_hash: &str,
    calls: &[CallRelation],
) -> anyhow::Result<usize> {
    super::version_facts::ensure_calls_scope(file_path, content_hash, calls)?;
    let project_id = id_param(project_id)?;
    let all = CallColumns::new(calls)?;
    conn.execute(
        &format!(
            "DELETE FROM code_calls AS stored
             WHERE stored.project_id = $1 AND stored.file_path = $2
               AND stored.content_hash = $3
               AND NOT EXISTS (SELECT 1 FROM {CALL_PROPOSAL} WHERE {CALL_MATCH})"
        ),
        &[
            &project_id,
            &file_path,
            &content_hash,
            &all.caller_symbol_ids,
            &all.callee_symbol_ids,
            &all.callee_names,
            &all.callee_target_kinds,
            &all.callee_external_modules,
            &all.lines,
        ],
    )?;
    for chunk in calls.chunks(CALL_UPSERT_BATCH_SIZE) {
        let rows = CallColumns::new(chunk)?;
        conn.execute(
            &format!(
                "INSERT INTO code_calls
                 (project_id, file_path, content_hash, caller_symbol_id, callee_symbol_id,
                  callee_name, callee_target_kind, callee_external_module, line)
                 SELECT DISTINCT $1::uuid, $2::text, $3::text, p.caller_symbol_id,
                        p.callee_symbol_id, p.callee_name, p.callee_target_kind,
                        p.callee_external_module, p.line
                 FROM {CALL_PROPOSAL}
                 WHERE NOT EXISTS (
                    SELECT 1 FROM code_calls AS stored
                    WHERE stored.project_id = $1 AND stored.file_path = $2
                      AND stored.content_hash = $3 AND {CALL_MATCH}
                 )"
            ),
            &[
                &project_id,
                &file_path,
                &content_hash,
                &rows.caller_symbol_ids,
                &rows.callee_symbol_ids,
                &rows.callee_names,
                &rows.callee_target_kinds,
                &rows.callee_external_modules,
                &rows.lines,
            ],
        )?;
    }
    Ok(all.distinct_len())
}

/// Inserts calls in one statement. Each row carries its own content hash, so
/// rows from different files can share a batch.
pub(super) fn insert_call_batch(
    conn: &mut impl GenericClient,
    project_id: &uuid::Uuid,
    rows: &[(&str, &CallRelation)],
) -> anyhow::Result<usize> {
    let calls = rows.iter().map(|(_, call)| *call).collect::<Vec<_>>();
    let content_hashes = rows
        .iter()
        .map(|(content_hash, _)| (*content_hash).to_string())
        .collect::<Vec<_>>();
    let caller_symbol_ids = calls
        .iter()
        .map(|call| opt_id_param(&call.caller_symbol_id))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let callee_symbol_ids = calls
        .iter()
        .map(|call| opt_id_param(call.callee_symbol_id.as_deref().unwrap_or("")))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let callee_names = calls
        .iter()
        .map(|call| call.callee_name.clone())
        .collect::<Vec<_>>();
    let callee_target_kinds = calls
        .iter()
        .map(|call| call.callee_target_kind.as_str().to_string())
        .collect::<Vec<_>>();
    let callee_external_modules = calls
        .iter()
        .map(|call| call.callee_external_module.clone().unwrap_or_default())
        .collect::<Vec<_>>();
    let file_paths = calls
        .iter()
        .map(|call| call.file_path.clone())
        .collect::<Vec<_>>();
    let lines = calls
        .iter()
        .map(|call| to_i32(call.line))
        .collect::<Vec<_>>();

    // Empty IDs are domain sentinels for nullable UUID targets. The unique
    // constraint uses NULLS NOT DISTINCT, preserving deduplication for them.
    let inserted = conn.execute(
        "INSERT INTO code_calls
         (project_id, caller_symbol_id, callee_symbol_id, callee_name,
          callee_target_kind, callee_external_module, file_path, content_hash, line)
         SELECT $1, caller_symbol_id, callee_symbol_id, callee_name,
                callee_target_kind, callee_external_module, file_path, content_hash, line
         FROM unnest(
            $2::uuid[], $3::uuid[], $4::text[], $5::text[],
            $6::text[], $7::text[], $8::text[], $9::int4[]
         ) AS calls(
            caller_symbol_id, callee_symbol_id, callee_name,
            callee_target_kind, callee_external_module, file_path, content_hash, line
         )
         ON CONFLICT (
            project_id, file_path, content_hash, caller_symbol_id, callee_symbol_id,
            callee_name, callee_target_kind, callee_external_module, line
         ) DO NOTHING",
        &[
            &project_id,
            &caller_symbol_ids,
            &callee_symbol_ids,
            &callee_names,
            &callee_target_kinds,
            &callee_external_modules,
            &file_paths,
            &content_hashes,
            &lines,
        ],
    )?;
    Ok(inserted as usize)
}

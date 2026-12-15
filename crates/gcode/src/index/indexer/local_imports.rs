//! Post-write resolution of cross-file local-import calls.
//!
//! Parsing a file records each cross-file local import as a `local_import`
//! `CallRelation` carrying the original imported name plus the candidate target
//! files (derived by pure path logic — no file reads, no UUID compute). This
//! pass runs once per index run *after* every file's symbols and calls are
//! written, so `code_symbols` is fully current. For each pending call it looks
//! the target up by `(candidate files, original name)` and rewrites the row to a
//! `Symbol` target on a hit or `Unresolved` on a miss. JavaScript default
//! imports use a conservative fallback: exactly one top-level callable/type
//! symbol in the candidate files. Rust `Type::assoc()` calls through an imported
//! type match the method `Type::assoc` by qualified name.
//!
//! Because the rewrite uses the real indexed symbol id (never a recomputed
//! UUID), a phantom `CALLS` edge to a non-existent symbol is structurally
//! impossible. The pass reads `code_symbols`, which is fully populated by the
//! time it runs, so resolution is order-independent: it does not matter whether
//! the caller or the callee file was indexed first.

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use postgres::{Client, GenericClient};

use crate::db;
use crate::index::api;
use crate::models::{CallRelation, CallTargetKind, InheritanceRelation};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalImportRepair {
    pub pending: usize,
    pub resolved: usize,
    pub owners: Vec<String>,
}

/// Resolve every pending `local_import` call written for `file_paths` during this
/// run. Returns the number of calls promoted to a `Symbol` target.
///
/// Work is bounded by the calls in the changed file set (`O(changed-calls)`),
/// not the repository size — the candidate target files come from the call row
/// itself, so no project-wide file scan is performed.
pub(super) fn resolve_local_import_calls(
    conn: &mut Client,
    project_id: &str,
    machine_id: &str,
    file_paths: &[String],
    deadline: Option<Instant>,
) -> anyhow::Result<usize> {
    let pending = db::read_local_import_calls(conn, project_id, file_paths)?;
    Ok(
        resolve_pending_local_import_calls(conn, project_id, machine_id, pending, deadline)?
            .resolved,
    )
}

/// Resolve every pending `local_import` row in the project, including rows an
/// earlier interrupted pass left behind. Whole-project indexes call this so those
/// rows are not stranded on files a later run skips as current.
pub(crate) fn resolve_project_local_import_calls(
    conn: &mut Client,
    project_id: &str,
    machine_id: &str,
    deadline: Option<Instant>,
) -> anyhow::Result<LocalImportRepair> {
    let pending = db::read_project_local_import_calls(conn, project_id)?;
    resolve_pending_local_import_calls(conn, project_id, machine_id, pending, deadline)
}

/// Resolve and promote `pending` in one transaction. Once `deadline` passes, the
/// pass stops before its next lookup and promotes only the calls it reached; the
/// rest stay `local_import` for the next whole-project index.
fn resolve_pending_local_import_calls(
    conn: &mut Client,
    project_id: &str,
    machine_id: &str,
    mut pending: Vec<CallRelation>,
    deadline: Option<Instant>,
) -> anyhow::Result<LocalImportRepair> {
    let mut lookups = HashMap::new();
    let mut resolved_count = 0usize;
    let mut replacements = Vec::with_capacity(pending.len());
    // One transaction covers every lookup and write, so the pass commits once.
    let mut tx = conn.transaction()?;
    for call in &pending {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        let resolved =
            match resolve_pending_callee(&mut tx, project_id, machine_id, call, &mut lookups)? {
                Some(id) => {
                    resolved_count += 1;
                    resolved_symbol_call(call, id)
                }
                None => unresolved_call(call),
            };
        replacements.push(resolved);
    }
    pending.truncate(replacements.len());
    api::promote_local_import_calls(&mut tx, project_id, &pending, &replacements)?;
    tx.commit()?;
    let owners = pending_call_owners(&pending);
    Ok(LocalImportRepair {
        pending: pending.len(),
        resolved: resolved_count,
        owners: owners.into_iter().collect(),
    })
}

/// The lookup a pending call needs. Calls that share a lookup and candidate
/// files get the same answer, so the pass runs each distinct lookup once.
#[derive(Clone, PartialEq, Eq, Hash)]
enum CalleeLookup {
    DefaultExport,
    TypeMember { qualifier: String, name: String },
    Callee { name: String },
}

type CalleeLookups = HashMap<(CalleeLookup, Vec<String>), Option<String>>;

fn resolve_pending_callee(
    conn: &mut impl GenericClient,
    project_id: &str,
    machine_id: &str,
    call: &CallRelation,
    lookups: &mut CalleeLookups,
) -> anyhow::Result<Option<String>> {
    let candidate_files = call.local_import_candidate_files();
    let lookup = if call.local_import_uses_default_export_fallback() {
        CalleeLookup::DefaultExport
    } else if let Some(qualifier) = call.local_import_type_member_qualifier() {
        CalleeLookup::TypeMember {
            qualifier,
            name: call.callee_name.clone(),
        }
    } else {
        CalleeLookup::Callee {
            name: call.callee_name.clone(),
        }
    };
    let key = (lookup, candidate_files);
    if let Some(resolved) = lookups.get(&key) {
        return Ok(resolved.clone());
    }
    let (lookup, candidate_files) = &key;
    let resolved = match lookup {
        CalleeLookup::DefaultExport => {
            db::resolve_default_import_symbol_id(conn, project_id, machine_id, candidate_files)?
        }
        CalleeLookup::TypeMember { qualifier, name } => db::resolve_local_type_member_symbol_id(
            conn,
            project_id,
            machine_id,
            candidate_files,
            qualifier,
            name,
        )?,
        CalleeLookup::Callee { name } => {
            db::resolve_local_callee_symbol_id(conn, project_id, machine_id, candidate_files, name)?
        }
    };
    lookups.insert(key, resolved.clone());
    Ok(resolved)
}

fn pending_call_owners(pending: &[CallRelation]) -> BTreeSet<String> {
    pending.iter().map(|call| call.file_path.clone()).collect()
}

/// A `local_import` call that matched a canonical symbol, rewritten to a `Symbol`
/// target with the candidate-file carrier cleared.
fn resolved_symbol_call(original: &CallRelation, callee_symbol_id: String) -> CallRelation {
    CallRelation::new(
        original.caller_symbol_id.clone(),
        original.callee_name.clone(),
        original.file_path.clone(),
        original.line,
    )
    .with_symbol_target(callee_symbol_id)
}

/// A `local_import` call that matched no canonical symbol, degraded to
/// `Unresolved` (the same outcome as before this resolution mechanism existed).
fn unresolved_call(original: &CallRelation) -> CallRelation {
    CallRelation::new(
        original.caller_symbol_id.clone(),
        original.callee_name.clone(),
        original.file_path.clone(),
        original.line,
    )
}

/// Promote pending LocalImport inheritance rows whose owner file or candidate
/// provider just appeared. Misses stay LocalImport with their candidate carrier.
/// Returns distinct owning file paths whose rows changed.
pub(super) fn resolve_local_import_inheritance(
    conn: &mut Client,
    project_id: &str,
    machine_id: &str,
    trigger_paths: &[String],
) -> anyhow::Result<Vec<String>> {
    if trigger_paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut pending =
        db::read_local_import_inheritance(conn, project_id, trigger_paths, machine_id)?;
    let extra = db::read_project_local_import_inheritance(conn, project_id, machine_id)?;
    pending.extend(
        extra
            .into_iter()
            .filter(|row| inheritance_names_trigger(row, trigger_paths)),
    );
    dedup_inheritance(&mut pending);
    Ok(resolve_pending_local_import_inheritance(conn, project_id, machine_id, pending)?.owners)
}

pub(crate) fn resolve_project_local_import_inheritance(
    conn: &mut Client,
    project_id: &str,
    machine_id: &str,
) -> anyhow::Result<LocalImportRepair> {
    let pending = db::read_project_local_import_inheritance(conn, project_id, machine_id)?;
    resolve_pending_local_import_inheritance(conn, project_id, machine_id, pending)
}

fn inheritance_names_trigger(row: &InheritanceRelation, trigger_paths: &[String]) -> bool {
    if trigger_paths.iter().any(|path| path == &row.file_path) {
        return true;
    }
    row.source_local_import_candidate_files()
        .into_iter()
        .chain(row.target_local_import_candidate_files())
        .any(|candidate| trigger_paths.iter().any(|path| path == &candidate))
}

fn dedup_inheritance(rows: &mut Vec<InheritanceRelation>) {
    let mut seen = BTreeSet::new();
    rows.retain(|row| {
        seen.insert((
            row.file_path.clone(),
            row.content_hash.clone(),
            row.source_name.clone(),
            row.target_name.clone(),
            row.heritage_kind.as_rel_type(),
            row.line,
            row.source_kind.as_str(),
            row.target_kind.as_str(),
            row.source_external_module.clone(),
            row.target_external_module.clone(),
        ))
    });
}

const INHERITANCE_PROMOTION_BATCH: usize = 32;

fn resolve_pending_local_import_inheritance(
    conn: &mut Client,
    project_id: &str,
    machine_id: &str,
    pending: Vec<InheritanceRelation>,
) -> anyhow::Result<LocalImportRepair> {
    let pending_count = pending.len();
    let mut owners = BTreeSet::new();
    let mut to_promote = Vec::new();
    for original in pending {
        let mut updated = original.clone();
        let mut changed = false;
        if original.source_kind == CallTargetKind::LocalImport {
            let candidates = original.source_local_import_candidate_files();
            if let Some(id) = db::resolve_local_callee_symbol_id(
                conn,
                project_id,
                machine_id,
                &candidates,
                &original.source_name,
            )? {
                updated.source_symbol_id = Some(id);
                updated.source_kind = CallTargetKind::Symbol;
                updated.source_external_module = None;
                changed = true;
            }
        }
        if original.target_kind == CallTargetKind::LocalImport {
            let candidates = original.target_local_import_candidate_files();
            if let Some(id) = db::resolve_local_callee_symbol_id(
                conn,
                project_id,
                machine_id,
                &candidates,
                &original.target_name,
            )? {
                updated.target_symbol_id = Some(id);
                updated.target_kind = CallTargetKind::Symbol;
                updated.target_external_module = None;
                changed = true;
            }
        }
        if changed {
            to_promote.push((original, updated));
        }
    }
    let resolved_count = to_promote.len();
    for chunk in to_promote.chunks(INHERITANCE_PROMOTION_BATCH) {
        let mut tx = conn.transaction()?;
        for (original, updated) in chunk {
            api::promote_inheritance_row(&mut tx, project_id, original, updated)?;
            db::dirty_graph_sync_for_file(
                &mut tx,
                project_id,
                &original.file_path,
                &original.content_hash,
            )?;
        }
        tx.commit()?;
        for (original, _) in chunk {
            owners.insert(original.file_path.clone());
        }
    }
    Ok(LocalImportRepair {
        pending: pending_count,
        resolved: resolved_count,
        owners: owners.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_call_owner_collection_is_distinct_and_sorted() {
        let call = |path: &str, line| {
            CallRelation::new(
                "caller".to_string(),
                "callee".to_string(),
                path.to_string(),
                line,
            )
            .with_local_import_target("callee".to_string(), vec!["target.rs".to_string()])
        };
        let pending = vec![
            call("src/b.rs", 1),
            call("src/a.rs", 2),
            call("src/b.rs", 3),
        ];
        assert_eq!(
            pending_call_owners(&pending)
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );
    }
}

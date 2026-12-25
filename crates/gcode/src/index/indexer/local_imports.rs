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

use super::IndexTimings;
use crate::db;
use crate::index::api;
use crate::models::{CallRelation, CallTargetKind, InheritanceRelation};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalImportRepair {
    pub pending: usize,
    pub resolved: usize,
    pub owners: Vec<String>,
    /// Calls the pass made into the `db` symbol resolvers. Each call runs one
    /// statement, or two when an exact-file miss falls back to module prefixes.
    pub lookups: usize,
}

/// Resolve every pending `local_import` call written for `file_paths` during this
/// run. Returns the number of calls promoted to a `Symbol` target.
///
/// Work is bounded by the calls in the changed file set (`O(changed-calls)`),
/// not the repository size — the candidate target files come from the call row
/// itself, so no project-wide file scan is performed.
pub(super) fn resolve_local_import_calls(
    conn: &mut Client,
    lease: Option<&db::IndexLease>,
    project_id: &str,
    machine_id: &str,
    file_paths: &[String],
    deadline: Option<Instant>,
) -> anyhow::Result<usize> {
    if file_paths.is_empty() {
        return Ok(0);
    }
    let pending = IndexTimings::sql("local_import_calls.pending", || {
        db::read_local_import_calls(conn, project_id, file_paths)
    })?;
    Ok(
        resolve_pending_local_import_calls(conn, lease, project_id, machine_id, pending, deadline)?
            .resolved,
    )
}

/// Resolve every pending `local_import` row in the project, including rows an
/// earlier interrupted pass left behind. Whole-project indexes call this so those
/// rows are not stranded on files a later run skips as current.
pub(crate) fn resolve_project_local_import_calls(
    conn: &mut Client,
    lease: Option<&db::IndexLease>,
    project_id: &str,
    machine_id: &str,
    deadline: Option<Instant>,
) -> anyhow::Result<LocalImportRepair> {
    let pending = IndexTimings::sql("local_import_calls.pending", || {
        db::read_project_local_import_calls(conn, project_id)
    })?;
    resolve_pending_local_import_calls(conn, lease, project_id, machine_id, pending, deadline)
}

/// Resolve and promote `pending` in chunks of `LOCAL_IMPORT_RESOLVE_CHUNK`, each
/// committed before the next starts. `deadline` is checked before each chunk, so a
/// pass can run one chunk past it; the calls it did not reach stay `local_import`
/// for the next whole-project index.
fn resolve_pending_local_import_calls(
    conn: &mut Client,
    lease: Option<&db::IndexLease>,
    project_id: &str,
    machine_id: &str,
    pending: Vec<CallRelation>,
    deadline: Option<Instant>,
) -> anyhow::Result<LocalImportRepair> {
    let expired = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
    resolve_pending_in_chunks(
        conn,
        lease,
        project_id,
        machine_id,
        pending,
        LOCAL_IMPORT_RESOLVE_CHUNK,
        expired,
    )
}

/// Pending calls resolved and promoted per transaction. Each commit trades its size
/// (row locks held, one promotion write) against the work redone when a pass is cut
/// or its process is killed before the commit: everything since the last commit
/// stays `local_import` and is resolved again by the next run. 500 is one
/// `api::promote_local_import_calls` write batch, so each commit writes one batch.
/// The inheritance pass promotes row by row with a graph-dirty write per row, a
/// different per-commit cost, so its `INHERITANCE_PROMOTION_BATCH` is not reused.
const LOCAL_IMPORT_RESOLVE_CHUNK: usize = 500;

/// Resolve and promote `pending` `chunk_size` calls per transaction. `stop` is
/// checked before each chunk; `true` leaves that chunk and the rest pending. Each
/// chunk answers its calls with at most one batch resolver call per lookup kind,
/// and answers carry across chunks.
pub(super) fn resolve_pending_in_chunks(
    conn: &mut Client,
    lease: Option<&db::IndexLease>,
    project_id: &str,
    machine_id: &str,
    pending: Vec<CallRelation>,
    chunk_size: usize,
    mut stop: impl FnMut() -> bool,
) -> anyhow::Result<LocalImportRepair> {
    let mut answers = CalleeAnswers::new();
    let mut repair = LocalImportRepair::default();
    let mut owners = BTreeSet::new();
    for chunk in pending.chunks(chunk_size.max(1)) {
        if stop() {
            break;
        }
        let mut tx = {
            let mut timings = IndexTimings::counted("local_import_calls.begin");
            let tx = conn
                .build_transaction()
                .isolation_level(postgres::IsolationLevel::ReadCommitted)
                .start()?;
            timings.statement_completed();
            tx
        };
        // Lock every owner version first, so a concurrent reparse of an owner either
        // finishes before the promotion reads its rows or waits for it to commit.
        api::lock_version_owners(
            &mut tx,
            project_id,
            chunk
                .iter()
                .map(|call| (call.file_path.as_str(), call.content_hash.as_str())),
        )?;
        repair.lookups +=
            resolve_chunk_lookups(&mut tx, project_id, machine_id, chunk, &mut answers)?;
        let mut replacements = Vec::with_capacity(chunk.len());
        let mut hits = Vec::with_capacity(chunk.len());
        for call in chunk {
            match answers.get(&lookup_key(call)).cloned().flatten() {
                Some(id) => {
                    repair.resolved += 1;
                    hits.push(true);
                    replacements.push(resolved_symbol_call(call, id));
                }
                None => {
                    hits.push(false);
                    replacements.push(unresolved_call(call));
                }
            }
        }
        if let Some(lease) = lease {
            lease.guard(&mut tx)?;
        }
        let replaced = api::promote_local_import_calls(&mut tx, project_id, chunk, &replacements)?;
        // Only a hit whose pending row was still stored adds a CALLS edge to its owner.
        let promoted_owners = chunk
            .iter()
            .zip(hits.iter().zip(&replaced))
            .filter(|(_, (hit, replaced))| **hit && **replaced)
            .map(|(call, _)| (call.file_path.as_str(), call.content_hash.as_str()))
            .collect::<BTreeSet<_>>();
        // The new CALLS edges reach the graph only when the owner syncs again; the
        // dirty commits with its chunk, so a later failure cannot strand it.
        {
            let mut timings = IndexTimings::counted("local_import_calls.graph_dirty");
            for (file_path, content_hash) in promoted_owners {
                db::dirty_graph_sync_for_file(&mut tx, project_id, file_path, content_hash)?;
                timings.statement_completed();
            }
        }
        IndexTimings::sql("local_import_calls.commit", || tx.commit())?;
        repair.pending += chunk.len();
        owners.extend(pending_call_owners(chunk));
    }
    repair.owners = owners.into_iter().collect();
    Ok(repair)
}

/// The lookup a pending call needs. Calls that share a lookup and candidate
/// files get the same answer, so the pass looks each distinct key up once.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum CalleeLookup {
    DefaultExport,
    TypeMember { qualifier: String, name: String },
    Callee { name: String },
}

type LookupKey = (CalleeLookup, Vec<String>);
type CalleeAnswers = HashMap<LookupKey, Option<String>>;

fn lookup_key(call: &CallRelation) -> LookupKey {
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
    (lookup, call.local_import_candidate_files())
}

/// Answer every key in `chunk` not yet in `answers`, with one batch resolver call
/// per lookup kind that has keys. Returns the number of resolver calls made.
fn resolve_chunk_lookups(
    conn: &mut impl GenericClient,
    project_id: &str,
    machine_id: &str,
    chunk: &[CallRelation],
    answers: &mut CalleeAnswers,
) -> anyhow::Result<usize> {
    let mut seen = BTreeSet::new();
    let mut callees = Vec::new();
    let mut members = Vec::new();
    let mut defaults = Vec::new();
    for call in chunk {
        let key = lookup_key(call);
        if answers.contains_key(&key) || !seen.insert(key.clone()) {
            continue;
        }
        let files = key.1.clone();
        match &key.0 {
            CalleeLookup::DefaultExport => defaults.push((files, key)),
            CalleeLookup::TypeMember { qualifier, name } => {
                members.push(((files, qualifier.clone(), name.clone()), key));
            }
            CalleeLookup::Callee { name } => callees.push(((files, name.clone()), key)),
        }
    }
    let mut calls = 0;
    if !callees.is_empty() {
        let (requests, keys): (Vec<_>, Vec<_>) = callees.into_iter().unzip();
        let ids = db::resolve_local_callee_symbol_ids(conn, project_id, machine_id, &requests)?;
        answers.extend(keys.into_iter().zip(ids));
        calls += 1;
    }
    if !members.is_empty() {
        let (requests, keys): (Vec<_>, Vec<_>) = members.into_iter().unzip();
        let ids =
            db::resolve_local_type_member_symbol_ids(conn, project_id, machine_id, &requests)?;
        answers.extend(keys.into_iter().zip(ids));
        calls += 1;
    }
    if !defaults.is_empty() {
        let (requests, keys): (Vec<_>, Vec<_>) = defaults.into_iter().unzip();
        let ids = db::resolve_default_import_symbol_ids(conn, project_id, machine_id, &requests)?;
        answers.extend(keys.into_iter().zip(ids));
        calls += 1;
    }
    Ok(calls)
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
    lease: Option<&db::IndexLease>,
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
    Ok(
        resolve_pending_local_import_inheritance(conn, lease, project_id, machine_id, pending)?
            .owners,
    )
}

pub(crate) fn resolve_project_local_import_inheritance(
    conn: &mut Client,
    lease: Option<&db::IndexLease>,
    project_id: &str,
    machine_id: &str,
) -> anyhow::Result<LocalImportRepair> {
    let pending = db::read_project_local_import_inheritance(conn, project_id, machine_id)?;
    resolve_pending_local_import_inheritance(conn, lease, project_id, machine_id, pending)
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
    lease: Option<&db::IndexLease>,
    project_id: &str,
    machine_id: &str,
    pending: Vec<InheritanceRelation>,
) -> anyhow::Result<LocalImportRepair> {
    let pending_count = pending.len();
    let mut owners = BTreeSet::new();
    let mut to_promote = Vec::new();
    let mut lookups = 0usize;
    for original in pending {
        let mut updated = original.clone();
        let mut changed = false;
        if original.source_kind == CallTargetKind::LocalImport {
            lookups += 1;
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
            lookups += 1;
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
        let mut tx = conn
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::ReadCommitted)
            .start()?;
        api::lock_version_owners(
            &mut tx,
            project_id,
            chunk
                .iter()
                .map(|(original, _)| (original.file_path.as_str(), original.content_hash.as_str())),
        )?;
        if let Some(lease) = lease {
            lease.guard(&mut tx)?;
        }
        let mut changed = Vec::with_capacity(chunk.len());
        for (original, updated) in chunk {
            // A row a reparse has since retired is not resurrected and dirties nothing.
            if api::promote_inheritance_row(&mut tx, project_id, original, updated)? {
                db::dirty_graph_sync_for_file(
                    &mut tx,
                    project_id,
                    &original.file_path,
                    &original.content_hash,
                )?;
                changed.push(original.file_path.clone());
            }
        }
        tx.commit()?;
        owners.extend(changed);
    }
    Ok(LocalImportRepair {
        pending: pending_count,
        resolved: resolved_count,
        owners: owners.into_iter().collect(),
        lookups,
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

//! Effective pin: copies an ancestor checkout's clean selectors into an overlay's base rows.

#[cfg(test)]
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use postgres::types::ToSql;
use postgres::{Client, Row, ToStatement, Transaction};
use serde::Serialize;

use crate::config::{Context, ProjectIndexScope};
use crate::db;
use crate::git::{git_output, parse_ls_tree};
use crate::index_lock::{self, IndexLockPolicy};
use crate::output::{self, Format};
use crate::projection::retire;
use crate::visibility::catalog::{self, EffectiveSelector};

/// Outcome of one pin. `reason` is set only for a semantic cold pin.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PinReport {
    pub(crate) warm: bool,
    pub(crate) reason: Option<&'static str>,
    pub(crate) pinned: Vec<String>,
    pub(crate) gaps: Vec<String>,
    /// Paths whose prior pin this pin removed or moved to another version, so the copies of
    /// those versions in the overlay's graph namespace may no longer be referenced.
    #[serde(skip)]
    pub(crate) unpinned: Vec<String>,
}

/// Ancestor identity and selected commit from the isolation marker.
pub(crate) struct PinSource<'a> {
    pub(crate) project_id: &'a str,
    pub(crate) root: &'a Path,
    pub(crate) base_commit: &'a str,
}

/// Replaces the overlay's pin rows with the ancestor's clean effective selectors.
///
/// Semantic misses (no provenance, no live checkout, unresolvable commit, failed
/// `ls-tree`) durably write a cold pin and return `Ok`. Storage failures return `Err`
/// and leave the prior rows in place.
pub(crate) fn apply_pin(
    conn: &mut Client,
    machine_id: &str,
    overlay_project_id: &str,
    source: Option<PinSource<'_>>,
) -> anyhow::Result<PinReport> {
    let Some(source) = source else {
        return write_cold(
            conn,
            machine_id,
            overlay_project_id,
            "no_pin_provenance",
            Vec::new(),
        );
    };
    let tree = match read_tree(source.root, source.base_commit) {
        Ok(tree) => tree,
        Err(reason) => return write_cold(conn, machine_id, overlay_project_id, reason, Vec::new()),
    };
    let tracked: BTreeSet<String> = tree.keys().cloned().collect();
    if !has_live_checkout(conn, machine_id, source.project_id)? {
        let gaps = derive_gaps(&tracked, &BTreeSet::new());
        return write_cold(
            conn,
            machine_id,
            overlay_project_id,
            "no_live_checkout",
            gaps,
        );
    }

    let pins: Vec<EffectiveSelector> =
        catalog::effective_selectors(conn, machine_id, source.project_id)?
            .into_iter()
            .filter(|selector| {
                selector.git_blob_id.as_deref().is_some_and(|blob| {
                    tree.get(&selector.file_path).map(String::as_str) == Some(blob)
                })
            })
            .collect();
    let pinned: Vec<String> = pins.iter().map(|pin| pin.file_path.clone()).collect();
    let gaps = derive_gaps(&tracked, &pinned.iter().cloned().collect());
    let unpinned = replace_pins(conn, machine_id, overlay_project_id, &pins, &gaps)?;
    Ok(PinReport {
        warm: true,
        reason: None,
        pinned,
        gaps,
        unpinned,
    })
}

/// Tracked paths the overlay still lacks a pin for. The one gap rule child indexing and
/// reconciliation share.
pub(crate) fn derive_gaps(tracked: &BTreeSet<String>, pinned: &BTreeSet<String>) -> Vec<String> {
    tracked.difference(pinned).cloned().collect()
}

pub fn run(ctx: &Context, format: Format) -> anyhow::Result<()> {
    let marker = gobby_core::project::read_isolation_marker(&ctx.project_root);
    let source = marker
        .as_ref()
        .and_then(|marker| marker.pin.as_ref())
        .map(|pin| PinSource {
            project_id: &pin.ancestor_checkout_identity,
            root: Path::new(&pin.ancestor_checkout_path),
            base_commit: &pin.base_commit,
        });
    let overlay_project_id = match &ctx.index_scope {
        ProjectIndexScope::Overlay {
            overlay_project_id, ..
        } => overlay_project_id,
        ProjectIndexScope::Single => &ctx.project_id,
    };
    let machine_id = gobby_core::machine::read_local_machine_id()?;
    let mut conn = db::connect_readwrite(&ctx.database_url)?;
    let report = apply_pin(&mut conn, &machine_id, overlay_project_id, source)?;
    drop(conn);
    retire_unpinned_copies(ctx, &report.unpinned);
    match format {
        Format::Json => output::print_json(&report),
        Format::Text => output::print_text(&pin_text(&report)),
    }
}

/// Deletes from the overlay's graph namespace the copies of the versions the pin stopped naming,
/// once nothing else references them. Each path is retired under its own exclusive lock; a path
/// whose lock is busy keeps its copy. A moved pin's old copy is deleted by the later pinned sync
/// of its path; a removed pin's copy, which no later sync names, stays until the clear of the
/// overlay's namespace removes it. A failed retirement is logged and leaves its copies the same
/// way: the pin rows are already committed, and a pin failure stops the agent spawn that asked
/// for it, so the graph cleanup never fails the pin.
fn retire_unpinned_copies(ctx: &Context, unpinned: &[String]) {
    if let Err(error) = try_retire_unpinned_copies(ctx, unpinned) {
        log::warn!(
            "the pin of {} was recorded, but retiring the graph copies it unpinned failed: {error:#}",
            ctx.project_id
        );
    }
}

fn try_retire_unpinned_copies(ctx: &Context, unpinned: &[String]) -> anyhow::Result<()> {
    if unpinned.is_empty() || !retire::retires_on_events(ctx) || ctx.falkordb.is_none() {
        return Ok(());
    }
    let paths: Vec<PathBuf> = unpinned.iter().map(PathBuf::from).collect();
    let locks =
        index_lock::lock_project_files(ctx, &paths, IndexLockPolicy::brief_index_flush_try())?;
    if !locks.busy_files.is_empty() {
        log::debug!(
            "left the graph copies of {} busy unpinned path(s) in {} for a later pass",
            locks.busy_files.len(),
            ctx.project_id
        );
    }
    let acquired: Vec<String> = locks
        .acquired_files
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    retire::retire_overlay_paths(ctx, &acquired, db::connect_readwrite).map_err(|failure| {
        match failure.file_path {
            Some(path) => anyhow::anyhow!("{path}: {}", failure.message),
            None => anyhow::anyhow!("{}", failure.message),
        }
    })
}

fn pin_text(report: &PinReport) -> String {
    match report.reason {
        None => format!(
            "warm pin: {} pinned, {} gaps",
            report.pinned.len(),
            report.gaps.len()
        ),
        Some(reason) => format!("cold pin: {reason}; {} gaps", report.gaps.len()),
    }
}

/// Tracked blob paths at `commit`, or the semantic reason it cannot be read.
fn read_tree(root: &Path, commit: &str) -> Result<HashMap<String, String>, &'static str> {
    let peeled = format!("{commit}^{{commit}}");
    git_output(root, &["rev-parse", "--verify", "--quiet", peeled.as_str()])
        .map_err(|_| "unresolvable_commit")?;
    let listing =
        git_output(root, &["ls-tree", "-r", "-z", commit]).map_err(|_| "git_ls_tree_failed")?;
    Ok(parse_ls_tree(&listing))
}

fn has_live_checkout(
    conn: &mut Client,
    machine_id: &str,
    project_id: &str,
) -> anyhow::Result<bool> {
    let machine_id = db::id_param(machine_id)?;
    let project_id = db::id_param(project_id)?;
    Ok(conn
        .query_opt(
            "SELECT 1 FROM project_checkouts WHERE machine_id = $1 AND project_id = $2",
            &[&machine_id, &project_id],
        )?
        .is_some())
}

fn write_cold(
    conn: &mut Client,
    machine_id: &str,
    overlay_project_id: &str,
    reason: &'static str,
    gaps: Vec<String>,
) -> anyhow::Result<PinReport> {
    let unpinned = replace_pins(conn, machine_id, overlay_project_id, &[], &gaps)?;
    Ok(PinReport {
        warm: false,
        reason: Some(reason),
        pinned: Vec::new(),
        gaps,
        unpinned,
    })
}

// Hub statements issued by `replace_pins`, counted in test builds only.
#[cfg(test)]
thread_local! {
    static HUB_STATEMENTS: Cell<usize> = const { Cell::new(0) };
}

/// Runs one statement on the pin transaction, counting it as a hub round trip in test builds.
fn execute_counted<T: ?Sized + ToStatement>(
    tx: &mut Transaction<'_>,
    query: &T,
    params: &[&(dyn ToSql + Sync)],
) -> Result<u64, postgres::Error> {
    #[cfg(test)]
    HUB_STATEMENTS.with(|count| count.set(count.get() + 1));
    tx.execute(query, params)
}

/// Runs one row-returning statement on the pin transaction, counted like `execute_counted`.
fn query_counted<T: ?Sized + ToStatement>(
    tx: &mut Transaction<'_>,
    query: &T,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<Row>, postgres::Error> {
    #[cfg(test)]
    HUB_STATEMENTS.with(|count| count.set(count.get() + 1));
    tx.query(query, params)
}

/// Replaces the overlay's pin and gap rows. Returns the paths whose prior pin the new pins no
/// longer name at the same version, sorted.
fn replace_pins(
    conn: &mut Client,
    machine_id: &str,
    overlay_project_id: &str,
    pins: &[EffectiveSelector],
    gaps: &[String],
) -> anyhow::Result<Vec<String>> {
    let machine_id = db::id_param(machine_id)?;
    let overlay_project_id = db::id_param(overlay_project_id)?;
    let file_paths = pins
        .iter()
        .map(|pin| pin.file_path.as_str())
        .collect::<Vec<_>>();
    let source_project_ids = pins
        .iter()
        .map(|pin| db::id_param(&pin.source_project_id))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let content_hashes = pins
        .iter()
        .map(|pin| pin.content_hash.as_str())
        .collect::<Vec<_>>();
    let git_blob_ids = pins
        .iter()
        .map(|pin| pin.git_blob_id.as_deref())
        .collect::<Vec<_>>();
    // One overlay lock, then one DELETE and one unnest INSERT per table, whatever the row count.
    // A row equal to its replacement on the full pin identity stays in place with its projection
    // state; any other prior row is deleted, and only the rows no stored row equals are inserted.
    let mut tx = conn.transaction()?;
    // The DELETE leaves an equal row unlocked, so two concurrent replacements would otherwise
    // both commit their disjoint inserts. One replacement per machine and overlay at a time.
    execute_counted(
        &mut tx,
        "SELECT pg_advisory_xact_lock(
            hashtextextended('code_overlay_pins:' || $1::uuid::text || ':' || $2::uuid::text, 0)
         )",
        &[&machine_id, &overlay_project_id],
    )?;
    let new_pins: BTreeSet<(&str, &str)> = file_paths
        .iter()
        .copied()
        .zip(content_hashes.iter().copied())
        .collect();
    let unpinned: BTreeSet<String> = query_counted(
        &mut tx,
        "DELETE FROM code_overlay_pins AS stored
         WHERE stored.machine_id = $1 AND stored.overlay_project_id = $2
           AND NOT EXISTS (
               SELECT 1
               FROM unnest(
                  $3::text[], $4::uuid[], $5::text[], $6::text[]
               ) AS pins(file_path, source_project_id, content_hash, git_blob_id)
               WHERE pins.file_path = stored.file_path
                 AND pins.source_project_id = stored.source_project_id
                 AND pins.content_hash = stored.content_hash
                 AND pins.git_blob_id IS NOT DISTINCT FROM stored.git_blob_id
           )
         RETURNING stored.file_path, stored.content_hash",
        &[
            &machine_id,
            &overlay_project_id,
            &file_paths,
            &source_project_ids,
            &content_hashes,
            &git_blob_ids,
        ],
    )?
    .iter()
    .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
    .filter(|(path, hash)| !new_pins.contains(&(path.as_str(), hash.as_str())))
    .map(|(path, _)| path)
    .collect();
    execute_counted(
        &mut tx,
        "DELETE FROM code_overlay_pin_gaps
         WHERE machine_id = $1 AND overlay_project_id = $2 AND file_path <> ALL($3::text[])",
        &[&machine_id, &overlay_project_id, &gaps],
    )?;
    execute_counted(
        &mut tx,
        "INSERT INTO code_overlay_pins (
            machine_id, overlay_project_id, file_path, source_project_id,
            content_hash, git_blob_id
         )
         SELECT $1::uuid, $2::uuid, pins.file_path, pins.source_project_id,
                pins.content_hash, pins.git_blob_id
         FROM unnest(
            $3::text[], $4::uuid[], $5::text[], $6::text[]
         ) AS pins(file_path, source_project_id, content_hash, git_blob_id)
         WHERE NOT EXISTS (
             SELECT 1
             FROM code_overlay_pins AS stored
             WHERE stored.machine_id = $1 AND stored.overlay_project_id = $2
               AND stored.file_path = pins.file_path
               AND stored.source_project_id = pins.source_project_id
               AND stored.content_hash = pins.content_hash
               AND stored.git_blob_id IS NOT DISTINCT FROM pins.git_blob_id
         )",
        &[
            &machine_id,
            &overlay_project_id,
            &file_paths,
            &source_project_ids,
            &content_hashes,
            &git_blob_ids,
        ],
    )?;
    execute_counted(
        &mut tx,
        "INSERT INTO code_overlay_pin_gaps (machine_id, overlay_project_id, file_path)
         SELECT $1::uuid, $2::uuid, gaps.file_path
         FROM unnest($3::text[]) AS gaps(file_path)
         ON CONFLICT (machine_id, overlay_project_id, file_path) DO NOTHING",
        &[&machine_id, &overlay_project_id, &gaps],
    )?;
    tx.commit()?;
    Ok(unpinned.into_iter().collect())
}

#[cfg(test)]
pub(crate) use crate::db::persisted_gaps;

#[cfg(test)]
mod tests;

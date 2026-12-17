use std::collections::{BTreeSet, HashSet};

use postgres::Client;

use crate::commands::scope;
use crate::config::{Context, anchored};
use crate::visibility;

#[cfg(test)]
thread_local! {
    static LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn valid_indexed_paths(
    conn: &mut Client,
    ctx: &Context,
    file_paths: &BTreeSet<String>,
) -> BTreeSet<String> {
    let candidates: Vec<String> = file_paths.iter().cloned().collect();
    let indexed = indexed_file_paths(conn, ctx, &candidates);
    // A held checkout answers by its descriptor; a name is never resolved to find the file.
    if let Some(anchor) = crate::config::anchored::current() {
        return crate::config::anchored::reachable(anchor, indexed)
            .into_iter()
            .collect();
    }
    indexed
        .into_iter()
        .filter(|file_path| scope::path_exists_in_current_project(ctx, file_path))
        .collect()
}

/// Whether `file_path` is present for this read: through the held checkout's descriptor when
/// there is one, so its name is never resolved, and in the current project otherwise.
pub(super) fn present(ctx: &Context, file_path: &str) -> bool {
    match anchored::current() {
        Some(anchor) => !anchored::reachable(anchor, [file_path.to_owned()]).is_empty(),
        None => scope::path_exists_in_current_project(ctx, file_path),
    }
}

/// Keeps the rows whose file `reachable` keeps. Each distinct file is offered once, in the order
/// first seen; a row that names no file has nothing to reach and is kept.
pub(super) fn retain_reachable<T>(
    rows: Vec<T>,
    file_path: impl Fn(&T) -> &str,
    reachable: impl FnOnce(Vec<String>) -> Vec<String>,
) -> Vec<T> {
    let mut seen = HashSet::new();
    let offered: Vec<String> = rows
        .iter()
        .map(&file_path)
        .filter(|path| !path.is_empty() && seen.insert(*path))
        .map(str::to_owned)
        .collect();
    if offered.is_empty() {
        return rows;
    }
    let kept: HashSet<String> = reachable(offered).into_iter().collect();
    rows.into_iter()
        .filter(|row| {
            let path = file_path(row);
            path.is_empty() || kept.contains(path)
        })
        .collect()
}

/// Under a held checkout, keeps the rows whose file it still reaches; any other read keeps all.
pub(super) fn retain_held<T>(rows: Vec<T>, file_path: impl Fn(&T) -> &str) -> Vec<T> {
    match anchored::current() {
        Some(anchor) => {
            retain_reachable(rows, file_path, |paths| anchored::reachable(anchor, paths))
        }
        None => rows,
    }
}

/// The subset of `file_paths` that `visibility::indexed_file_exists` accepts for
/// each path, answered by one statement for the whole set.
pub(super) fn indexed_file_paths(
    conn: &mut Client,
    ctx: &Context,
    file_paths: &[String],
) -> BTreeSet<String> {
    if file_paths.is_empty() {
        return BTreeSet::new();
    }
    let Some(machine_id) = visibility::machine_uuid_or_invisible(&ctx.machine_id) else {
        return BTreeSet::new();
    };
    record_lookup();
    let Some(project_id) = visibility::project_uuid_or_invisible(visibility::scope_project_id(ctx))
    else {
        return BTreeSet::new();
    };
    let selectors = visibility::visible_selectors_sql(ctx, "$1", "$2");
    let rows = conn.query(
        &format!("SELECT file_path FROM ({selectors}) visible WHERE file_path = ANY($3)"),
        &[&machine_id, &project_id, &file_paths],
    );
    rows.unwrap_or_default()
        .iter()
        .filter_map(|row| row.try_get::<_, String>(0).ok())
        .collect()
}

#[cfg(test)]
fn record_lookup() {
    LOOKUPS.with(|count| count.set(count.get() + 1));
}

#[cfg(not(test))]
fn record_lookup() {}

#[cfg(test)]
pub(super) fn reset_lookup_count() {
    LOOKUPS.with(|count| count.set(0));
}

#[cfg(test)]
pub(super) fn lookup_count() -> usize {
    LOOKUPS.with(std::cell::Cell::get)
}

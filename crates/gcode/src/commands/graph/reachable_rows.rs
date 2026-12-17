//! The graph rows a held-checkout read keeps.

use crate::commands::indexed_paths;
use crate::config::anchored;
use crate::models::{GraphPathStep, GraphResult};
use crate::search::fts::ResolvedGraphSymbol;

/// Keeps the rows whose file `reachable` keeps. Each distinct file is offered once, so the dropped
/// note counts files, not rows.
pub(crate) fn retain_reachable_rows(
    rows: Vec<GraphResult>,
    reachable: impl FnOnce(Vec<String>) -> Vec<String>,
) -> Vec<GraphResult> {
    indexed_paths::retain_reachable(rows, |row| row.file_path.as_str(), reachable)
}

/// Under a held checkout, keeps the rows whose file it still reaches; any other read keeps all.
pub(super) fn held_rows(rows: Vec<GraphResult>) -> Vec<GraphResult> {
    match anchored::current() {
        Some(anchor) => retain_reachable_rows(rows, |paths| anchored::reachable(anchor, paths)),
        None => rows,
    }
}

/// Under a held checkout, keeps a resolved symbol only while its declaring file is still reached,
/// so a read never prints the ID or name of one that is not. A symbol with no file is kept.
pub(super) fn held_symbol(symbol: Option<ResolvedGraphSymbol>) -> Option<ResolvedGraphSymbol> {
    symbol.filter(
        |symbol| match (anchored::current(), symbol.file_path.as_ref()) {
            (Some(anchor), Some(file)) => !anchored::reachable(anchor, [file.clone()]).is_empty(),
            _ => true,
        },
    )
}

/// Under a held checkout, keeps the rows a file's imports read returns only while the checkout
/// still reaches that file.
pub(super) fn held_import_rows(file: &str, rows: Vec<GraphResult>) -> Vec<GraphResult> {
    match anchored::current() {
        Some(anchor) if anchored::reachable(anchor, [file.to_owned()]).is_empty() => Vec::new(),
        _ => held_rows(rows),
    }
}

/// Under a held checkout, keeps a path only while every step's file is still reached: a path with
/// a step left out would no longer connect its ends.
pub(super) fn held_path(path: Vec<GraphPathStep>) -> Vec<GraphPathStep> {
    let Some(anchor) = anchored::current() else {
        return path;
    };
    let steps = path.len();
    let kept = indexed_paths::retain_reachable(
        path,
        |step| step.file_path.as_str(),
        |paths| anchored::reachable(anchor, paths),
    );
    if kept.len() == steps {
        kept
    } else {
        Vec::new()
    }
}

/// The ambiguity suggestions a read prints. Each names an indexed file, so a held checkout prints
/// only how many there are rather than files it may no longer reach.
pub(super) fn held_suggestions(suggestions: &[String]) -> String {
    if anchored::current().is_some() {
        format!("{} (not listed for a held checkout)", suggestions.len())
    } else {
        suggestions.join(", ")
    }
}

#[cfg(test)]
#[path = "reachable_rows/tests.rs"]
mod tests;

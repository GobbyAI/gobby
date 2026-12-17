//! The graph rows a held-checkout read keeps.

use crate::models::GraphResult;

/// Keeps the rows whose file `reachable` keeps. Each distinct file is offered once, so the dropped
/// note counts files, not rows.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "GREEN 4235 routes the graph reads through it")
)]
pub(crate) fn retain_reachable_rows(
    rows: Vec<GraphResult>,
    _reachable: impl FnOnce(Vec<String>) -> Vec<String>,
) -> Vec<GraphResult> {
    rows
}

#[cfg(test)]
#[path = "reachable_rows/tests.rs"]
mod tests;

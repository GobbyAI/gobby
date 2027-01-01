mod layout;
pub(crate) mod mcp;
mod model;
pub(crate) mod occupancy;
pub(crate) mod operations;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TERM-2 commit 9 claims workspace_op")
)]
mod ops;
pub mod pane_io;
pub(crate) mod pane_labels;
pub mod placement;
mod read_selection;
pub(crate) mod read_store;
pub(crate) mod read_sweep;
pub(crate) mod read_ws;
mod repository;
mod snapshot;
pub(crate) mod ws;

/// Ends a workspace read or sweep statement, lock waits included, that another session holds
/// up. PostgreSQL ends it, so the connection goes back to the pool idle. The limit is for each
/// statement: a call that runs several can hold the workspace fence for several times as long,
/// plus the pool's wait for a connection. Python sets no such limit.
const STATEMENT_LIMIT: &str = "SET LOCAL statement_timeout = '5s'";

#[cfg(test)]
#[path = "tests/mod.rs"]
mod tests;

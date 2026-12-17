mod layout;
pub(crate) mod mcp;
mod model;
pub(crate) mod occupancy;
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

#[cfg(test)]
#[path = "tests/mod.rs"]
mod tests;

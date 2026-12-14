mod layout;
mod model;
pub(crate) mod occupancy;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TERM-2 commit 9 claims workspace_op")
)]
mod ops;
pub mod pane_io;
mod repository;

#[cfg(test)]
#[path = "tests/mod.rs"]
mod tests;

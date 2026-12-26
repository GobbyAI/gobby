//! Native replay startup and committed status integration.

mod admission;
mod scheduler;
mod service;

pub(crate) use service::{Dispatch, FAMILY, WakeReplay, owner_cut};

#[cfg(test)]
#[path = "replay/tests.rs"]
pub(super) mod tests;

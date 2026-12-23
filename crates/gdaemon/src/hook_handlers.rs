//! Dormant native event bodies for the hook dispatch seam.

pub mod after_tool;
pub mod agent;
pub mod compact_continuation;
pub mod compaction;
pub mod composer;
pub mod continuation_delivery;
pub mod droid_compact_start;
pub mod observation;
pub mod session_end;
pub mod session_start;
pub mod shell_receipts;
pub mod stop;
pub mod tool;
pub mod worktree;

#[cfg(test)]
pub(crate) mod test_support;

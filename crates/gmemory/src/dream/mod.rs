//! Dormant persistence and execution for memory dream runs.

mod actions;
mod apply;
mod decisions;
mod journal;
mod options;
mod plan;
mod purge;
mod revert;
mod store;

pub use apply::{AppliedAction, DreamApplyError};
pub use decisions::{DecisionDraft, DecisionStatus};
pub use plan::{DreamAction, PlannedAction};
pub use purge::DreamHiddenAction;
pub use store::{ActiveRun, Admission, DreamRun, DreamStore, DreamStoreError, RunEnding};

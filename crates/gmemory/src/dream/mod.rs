//! Dormant persistence and execution for memory dream runs.

mod actions;
mod apply;
mod decisions;
mod journal;
mod options;
mod orchestrator;
mod plan;
mod planner;
mod purge;
mod related;
mod revert;
mod store;

pub use apply::{AppliedAction, DreamApplyError};
pub use decisions::{DecisionDraft, DecisionStatus};
pub use orchestrator::{
    DreamScope, DreamSweep, DreamSweepConfig, DreamSweepError, DreamSweepMode, DreamSweepOptions,
    DreamSweepResult, DreamSweepState,
};
pub use plan::{DreamAction, PlannedAction};
pub use planner::{DreamPlanner, DreamPlannerRequest};
pub use purge::DreamHiddenAction;
pub use related::{DreamStoredVectors, DreamVectorHits, DreamVectors};
pub use store::{ActiveRun, Admission, DreamRun, DreamStore, DreamStoreError, RunEnding};

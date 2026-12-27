//! Dormant persistence and execution for memory dream runs.

mod actions;
mod aggregate;
mod apply;
mod binding;
mod decisions;
mod journal;
mod nightly;
mod options;
mod orchestrator;
mod plan;
mod planner;
mod purge;
pub(crate) mod recovery;
mod related;
mod report;
mod revert;
pub(crate) mod service;
mod store;
mod truth_digest;

pub use apply::{AppliedAction, DreamApplyError};
pub use binding::ServiceDreamPlanner;
pub use decisions::{DecisionDraft, DecisionStatus};
pub use nightly::NightlyDreamError;
pub use orchestrator::{
    DreamScope, DreamSweep, DreamSweepConfig, DreamSweepError, DreamSweepMode, DreamSweepOptions,
    DreamSweepResult, DreamSweepState,
};
pub use plan::{DreamAction, PlannedAction};
pub use planner::{DreamPlanner, DreamPlannerRequest, DreamPlannerSettings};
pub use purge::DreamHiddenAction;
pub use related::{DreamStoredVectors, DreamVectorHits, DreamVectors, related_keyword_fixture};
pub(crate) use related::{RelatedFailure, older as related_older};
pub use service::{DreamRunRequest, DreamServiceConfig, DreamServiceError, MemoryDreamService};
pub use store::{ActiveRun, Admission, DreamRun, DreamStore, DreamStoreError, RunEnding};
pub use truth_digest::current_truth_digest;

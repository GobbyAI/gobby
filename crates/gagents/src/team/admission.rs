//! Team admission: the admitting step's caller check, the landing lock, and create, join and
//! re-admit over the admission records port.

use serde_json::Value;

use super::records::{StepRow, TeamBinding, TeamReads};
use super::tree::{TeamTreeEffects, TreeFacts};
use super::{BoxFut, TeamError, TeamReadFailure};

/// The invoking step a trusted in-process dispatch names (S17), distinct from any argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepProvenance {
    pub execution_id: String,
    pub step_row_id: String,
}

/// One admit_team call's arguments and its trusted provenance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdmitRequest {
    pub caller_session_id: String,
    pub provenance: Option<StepProvenance>,
    pub task: String,
    pub team_id: Option<String>,
    pub parent_team_id: Option<String>,
    pub reviewer_agent: Option<String>,
    /// "worktree" when omitted.
    pub checkout_mode: Option<String>,
    pub tab_title: Option<String>,
}

/// A held landing lock; dropping it releases the lock.
pub struct LandingLockGuard {
    _release: Box<dyn Send>,
}

impl LandingLockGuard {
    pub fn new(release: impl Send + 'static) -> Self {
        Self {
            _release: Box::new(release),
        }
    }
}

/// Admission's port: team reads, the shared landing lock, and the admission record writes.
pub trait AdmissionRecords: TeamReads {
    /// Acquire the project's landing lock (B0-CLOSE's shared acquire) on `key`.
    fn acquire_landing_lock<'a>(
        &'a self,
        key: &'a str,
    ) -> BoxFut<'a, Result<LandingLockGuard, TeamReadFailure>>;

    /// Set the step output's `team` key to `team`, keeping its other keys.
    fn merge_admission_output<'a>(
        &'a self,
        step_row_id: &'a str,
        team: Value,
    ) -> BoxFut<'a, Result<(), TeamReadFailure>>;

    /// Why `reviewer` cannot review a team in `project_id`, or None when it can.
    fn reviewer_refusal<'a>(
        &'a self,
        project_id: &'a str,
        reviewer: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, TeamReadFailure>>;

    /// Admit rows of untorn-down treeless teams recorded for `task_id`, ordered by row id.
    fn treeless_admissions<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<StepRow>, TeamReadFailure>>;

    /// The ids of the teams admitted on a tree, oldest first.
    fn prior_team_ids<'a>(
        &'a self,
        worktree_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, TeamReadFailure>>;

    /// Whether a seat of the team still works.
    fn team_seats_live<'a>(
        &'a self,
        binding: &'a TeamBinding,
    ) -> BoxFut<'a, Result<bool, TeamReadFailure>>;

    fn tree<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<TreeFacts>, TeamReadFailure>>;

    fn tree_by_task<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Option<TreeFacts>, TeamReadFailure>>;

    fn tree_by_branch<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Result<Option<TreeFacts>, TeamReadFailure>>;
}

/// The advisory lock key team admission and landing share for a project.
pub fn landing_lock_key(_project_id: &str) -> String {
    // Red: inert until the green.
    String::new()
}

/// Admit the calling execution's team for the task, or join, re-admit or create it.
pub async fn admit_team<P: AdmissionRecords + TeamTreeEffects + ?Sized>(
    _ports: &P,
    _request: &AdmitRequest,
) -> Result<TeamBinding, TeamError> {
    // Red: inert until the green.
    Err(TeamError::Read(TeamReadFailure))
}

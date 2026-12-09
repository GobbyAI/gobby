//! The team binding an admit step's output carries, the facts AG-5 reads, and the read port.

use serde_json::Value;

use super::{BoxFut, TeamReadFailure, TeamRefusal};

/// The pipeline step whose output carries a team's record.
pub const ADMISSION_STEP: &str = "admit";
/// A team bound to an epic's open leaves.
pub const EPIC_MODE: &str = "epic";
/// A team bound to one task; also the mode of a record written before modes existed.
pub const SINGLE_MODE: &str = "single";
/// The checkout_mode of a treeless team, whose seats work in the main checkout.
pub const TREELESS: &str = "none";
/// The checkout_mode of a team with its own branch and worktree.
pub const WORKTREE: &str = "worktree";

/// One admitted team: its task, branch and worktree, and the admitting execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamBinding {
    pub team_id: String,
    pub task_id: String,
    pub project_id: String,
    pub branch: String,
    pub base_branch: String,
    /// None for a treeless team, whose record carries an explicit null.
    pub worktree_id: Option<String>,
    pub worktree_path: Option<String>,
    /// Reviewer definitions the team admits; a join must name one of them.
    pub reviewers: Vec<String>,
    pub mode: String,
    /// The resolved runbook tab, shared by replacements and later seat spawns.
    pub tab_title: Option<String>,
    pub parent_team_id: Option<String>,
}

/// Where a pipeline seat spawn asks to run, as the spawn tool received it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatTarget {
    pub task_id: Option<String>,
    pub checkout_mode: Option<String>,
    pub branch_name: Option<String>,
    pub base_branch: Option<String>,
    pub clone_id: Option<String>,
    pub worktree_id: Option<String>,
    pub project_path: Option<String>,
    pub main_checkout: bool,
}

/// The binding in a team record, `Ok(None)` when the record is absent or incomplete.
///
/// A record whose reviewers are neither a list, a mapping nor null is refused.
pub fn binding_from_record(_record: &Value) -> Result<Option<TeamBinding>, TeamRefusal> {
    // Red: inert until the green; reads every record as absent.
    Ok(None)
}

/// The record a binding writes, with every key Python's dataclass serialization writes.
pub fn binding_record(_binding: &TeamBinding) -> Value {
    // Red: inert until the green.
    Value::Null
}

/// A session row's fields the team checks read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionFacts {
    pub id: String,
    pub source: String,
    pub external_id: String,
    pub project_id: Option<String>,
    pub machine_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub agent_run_id: Option<String>,
}

/// A stored pipeline definition as the execution row holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefinitionRead {
    /// Null or empty definition JSON.
    Missing,
    /// Definition JSON the pipeline model refuses.
    Unparseable,
    Parsed {
        declares_admit_step: bool,
    },
}

/// A pipeline execution row's fields the team checks read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionFacts {
    pub id: String,
    pub project_id: String,
    /// The stored status text: pending, running, waiting_approval, completed, failed, cancelled...
    pub status: String,
    pub definition: DefinitionRead,
}

/// An admit step row: its id and its stored output text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepRow {
    pub id: String,
    pub execution_id: String,
    pub output_json: Option<String>,
}

/// A task row's fields the team checks read; the owner computes the derived states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskFacts {
    pub id: String,
    pub project_id: String,
    pub seq_num: Option<i64>,
    pub title: String,
    pub task_type: String,
    pub closed: bool,
    /// Open and not escalated (`is_task_actionable`).
    pub actionable: bool,
    /// Unresolved dependencies or a merge hold (`is_task_blocked`).
    pub blocked: bool,
    pub escalated: bool,
    pub claimed_by_session_id: Option<String>,
}

/// A live team as the shared live-team rows define it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeTeam {
    pub team_id: String,
    pub task_id: String,
    pub mode: String,
}

/// An open task below an epic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedTask {
    pub id: String,
    pub parent_task_id: Option<String>,
    pub task_type: String,
    pub claimed_by_session_id: Option<String>,
}

/// An agent run row's fields the seat lineage reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunFacts {
    pub id: String,
    pub task_id: Option<String>,
    pub parent_session_id: Option<String>,
    /// `resume_metadata_json.resume_previous_run_id` when it is a string.
    pub resume_previous_run_id: Option<String>,
}

/// The read port every team check uses. Owners bind it over shared rows.
pub trait TeamReads: Send + Sync {
    fn session<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<SessionFacts>, TeamReadFailure>>;

    /// Project-scoped when `project_id` is given; unscoped for a team id read.
    fn execution<'a>(
        &'a self,
        project_id: Option<&'a str>,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<ExecutionFacts>, TeamReadFailure>>;

    /// The execution's admit step row.
    fn admission_step<'a>(
        &'a self,
        execution_id: &'a str,
    ) -> BoxFut<'a, Result<Option<StepRow>, TeamReadFailure>>;

    fn task<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<TaskFacts>, TeamReadFailure>>;

    /// A task reference resolved in `project_id`; None when it names no task there.
    fn resolve_task_ref<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, TeamReadFailure>>;

    /// A worktree reference resolved to its id; None when it names none.
    fn resolve_tree_ref<'a>(
        &'a self,
        reference: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, TeamReadFailure>>;

    /// The live teams bound to `task_ids`, in admit row order.
    fn live_teams<'a>(
        &'a self,
        task_ids: &'a [String],
    ) -> BoxFut<'a, Result<Vec<ScopeTeam>, TeamReadFailure>>;

    /// Every ancestor of a task, open or closed.
    fn ancestor_ids<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<String>, TeamReadFailure>>;

    /// Every open task below a task, at any depth, ordered by id.
    fn open_descendants<'a>(
        &'a self,
        task_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<ScopedTask>, TeamReadFailure>>;

    /// Whether any task names this one as its parent.
    fn has_children<'a>(&'a self, task_id: &'a str) -> BoxFut<'a, Result<bool, TeamReadFailure>>;

    fn agent_run<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<RunFacts>, TeamReadFailure>>;

    fn agent_run_by_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<RunFacts>, TeamReadFailure>>;

    /// Whether the session's installed definition declares the team manager variable true.
    fn declares_team_manager<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Result<bool, TeamReadFailure>>;
}

//! Team admission: the admitting step's caller check, the landing lock, and create, join and
//! re-admit over the admission records port.

use serde_json::{Map, Value, json};

use super::records::{
    ADMISSION_STEP, EPIC_MODE, SessionFacts, StepRow, TREELESS, TaskFacts, TeamBinding, TeamReads,
    WORKTREE, binding_from_record, binding_record, parse_uuid_reference, py_blank, py_repr, py_str,
    recorded_team, reviewer_names, str_repr, team_binding,
};
use super::scope::{
    PIPELINE_PREFIX, PIPELINE_SOURCE, any_live_team, open_leaf_below, pod_parent, pod_relaunch,
};
use super::tree::{
    TeamTreeEffects, TreeFacts, create_team_tree, create_treeless_team, live_treeless_team,
    verify_tree,
};
use super::{BoxFut, TeamError, TeamReadFailure, TeamRefusal, TeamRefusalCode as Code, refuse};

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
pub fn landing_lock_key(project_id: &str) -> String {
    format!("main_checkout_landing:{project_id}")
}

/// A running team runbook execution, verified as the caller, and its admit row.
pub(crate) struct Caller {
    pub(crate) session: SessionFacts,
    pub(crate) project_id: String,
    pub(crate) execution_id: String,
    pub(crate) step: StepRow,
}

/// Admit the calling execution's team for the task, or join, re-admit or create it.
///
/// Arguments are checked before any read, then the caller and the task. Admission runs under
/// the project's landing lock, so team admission and landing serialize; the task is read again
/// under it. A team is recorded before its tree is created, so a re-run after a crash adopts it.
pub async fn admit_team<P: AdmissionRecords + TeamTreeEffects + ?Sized>(
    ports: &P,
    request: &AdmitRequest,
) -> Result<TeamBinding, TeamError> {
    let mode = request.checkout_mode.as_deref().unwrap_or(WORKTREE);
    if mode != WORKTREE && mode != TREELESS {
        return refuse(
            Code::CheckoutModeInvalid,
            format!("checkout_mode {mode} is not worktree or none"),
        );
    }
    if request.tab_title.as_deref().is_some_and(py_blank) {
        return refuse(
            Code::TeamTabInvalid,
            "tab_title must be nonblank when supplied",
        );
    }
    let mut team_id = match &request.team_id {
        None => None,
        Some(raw) => match parse_uuid_reference(raw) {
            Some(team) => Some(team),
            None => {
                return refuse(
                    Code::TeamMissing,
                    format!("team {raw} requires a full execution UUID for team_id"),
                );
            }
        },
    };
    let caller = team_caller(ports, request).await?;
    open_task(ports, &request.task, &caller.project_id).await?;
    if request.parent_team_id.is_some() && mode != WORKTREE {
        return refuse(
            Code::PodOptionsInvalid,
            "a pod creates its own worktree team",
        );
    }
    let reviewer = request.reviewer_agent.as_deref();
    if let Some(reviewer) = reviewer
        && let Some(refusal) = ports.reviewer_refusal(&caller.project_id, reviewer).await?
    {
        return refuse(Code::ReviewerRefused, refusal);
    }
    let _landing = ports
        .acquire_landing_lock(&landing_lock_key(&caller.project_id))
        .await?;
    // Admission may have waited while its execution stopped or its admit row changed, so the
    // caller is verified again under the lock (ruling cf66ca6d), before the task is reread. It
    // must still belong to the project whose lock is held (ruling efc2b75c).
    let rechecked = team_caller(ports, request).await?;
    if rechecked.project_id != caller.project_id {
        return refuse(
            Code::TeamCallerInvalid,
            format!(
                "caller session {} changed project while admission waited",
                request.caller_session_id
            ),
        );
    }
    let caller = rechecked;
    // Admission may have waited while the task was closed or escalated.
    let task = open_task(ports, &request.task, &caller.project_id).await?;
    let own = recorded_team(Some(&caller.step));
    if let Some(Value::Object(own)) = own {
        let tab = bound_tab(own.get("tab_title"), request.tab_title.as_deref())?;
        let parent = json!(request.parent_team_id);
        if own.get("parent_team_id").unwrap_or(&Value::Null) != &parent && team_id.is_none() {
            return refuse(Code::TeamBindingDrift, "the team's parent cannot change");
        }
        let admission = Admission {
            caller: &caller,
            task: &task,
            reviewer,
        };
        return readmit(ports, &admission, own, team_id.as_deref(), tab).await;
    }
    let mut parent = None;
    if let Some(parent_id) = &request.parent_team_id {
        let manager = caller.session.parent_session_id.as_deref().unwrap_or("");
        match &team_id {
            None => parent = Some(pod_parent(ports, manager, &task.id, parent_id).await?),
            // A relaunch may follow the leaf's claim: only the epic's authority is checked.
            Some(team) => {
                pod_relaunch(ports, manager, &task.id, team, Some(parent_id)).await?;
            }
        }
    }
    if team_id.is_none() && mode == TREELESS {
        // A treeless admission for a task joins the task's live treeless team.
        team_id = live_treeless_team(ports, &caller.project_id, &task.id).await?;
    }
    let tab = request.tab_title.as_deref();
    match team_id {
        // Only a team with no record is new; recorded and joined teams keep working.
        None if mode == TREELESS => {
            create_treeless_team(ports, &caller, &task, reviewer, tab).await
        }
        None => create_team_tree(ports, &caller, &task, reviewer, tab, parent.as_ref()).await,
        Some(team) => {
            let admission = Admission {
                caller: &caller,
                task: &task,
                reviewer,
            };
            join(ports, &admission, &team, request.tab_title.as_deref()).await
        }
    }
}

/// One admission's verified caller, open task and proposed reviewer.
struct Admission<'a> {
    caller: &'a Caller,
    task: &'a TaskFacts,
    reviewer: Option<&'a str>,
}

/// The calling pipeline execution, when its own running execution's admit step dispatched the
/// call. The trusted provenance must name that execution and its admit row (R1).
async fn team_caller<P: AdmissionRecords + ?Sized>(
    ports: &P,
    request: &AdmitRequest,
) -> Result<Caller, TeamError> {
    let session_id = &request.caller_session_id;
    let session = ports.session(session_id).await?.filter(|session| {
        session.source == PIPELINE_SOURCE && session.external_id.starts_with(PIPELINE_PREFIX)
    });
    let Some((session, project_id)) = session.and_then(|session| {
        let project_id = session.project_id.clone()?;
        Some((session, project_id))
    }) else {
        return refuse(
            Code::TeamCallerInvalid,
            format!(
                "caller session {session_id} is not a pipeline child: admit_team admits only a \
                 team pipeline's admission step; launch the team with run_pipeline"
            ),
        );
    };
    let execution_id = session
        .external_id
        .strip_prefix(PIPELINE_PREFIX)
        .unwrap_or_default()
        .to_owned();
    let running = ports
        .execution(Some(&project_id), &execution_id)
        .await?
        .is_some_and(|execution| execution.status == "running");
    if !running {
        return refuse(
            Code::TeamCallerInvalid,
            format!("pipeline execution {execution_id} is not running"),
        );
    }
    let Some(step) = ports.admission_step(&execution_id).await? else {
        return refuse(
            Code::TeamCallerInvalid,
            format!("execution {execution_id} admits a team only from its '{ADMISSION_STEP}' step"),
        );
    };
    let dispatched = request.provenance.as_ref().is_some_and(|provenance| {
        provenance.execution_id == execution_id && provenance.step_row_id == step.id
    });
    if !dispatched {
        return refuse(
            Code::TeamCallerInvalid,
            "admit_team runs only from the calling execution's own admit step",
        );
    }
    Ok(Caller {
        session,
        project_id,
        execution_id,
        step,
    })
}

/// The open, actionable task `reference` names in the caller's project. A reference that names
/// no task there refuses with a fixed reason (S4).
async fn open_task<P: AdmissionRecords + ?Sized>(
    ports: &P,
    reference: &str,
    project_id: &str,
) -> Result<TaskFacts, TeamError> {
    let unknown = || {
        refuse(
            Code::TeamTaskUnknown,
            "task reference could not be resolved",
        )
    };
    let Some(task_id) = ports.resolve_task_ref(reference, project_id).await? else {
        return unknown();
    };
    let Some(task) = ports
        .task(&task_id)
        .await?
        .filter(|task| task.project_id == project_id)
    else {
        return unknown();
    };
    if task.closed {
        return refuse(Code::TeamTaskClosed, format!("task {} is closed", task.id));
    }
    if !task.actionable {
        return refuse(
            Code::TeamTaskNotActionable,
            format!("task {} is not actionable", task.id),
        );
    }
    if task.seq_num.is_none() {
        return refuse(
            Code::TeamTaskUnknown,
            format!("task {} has no sequence number", task.id),
        );
    }
    Ok(task)
}

/// The team's tab: a recorded tab is fixed; a team recorded without one takes `proposed`.
fn bound_tab(recorded: Option<&Value>, proposed: Option<&str>) -> Result<Value, TeamRefusal> {
    match recorded {
        None | Some(Value::Null) => Ok(json!(proposed)),
        Some(recorded) => match proposed {
            Some(proposed) if recorded.as_str() != Some(proposed) => Err(TeamRefusal::new(
                Code::TeamBindingDrift,
                format!(
                    "team tab is {}, not {}",
                    py_repr(recorded),
                    str_repr(proposed)
                ),
            )),
            _ => Ok(recorded.clone()),
        },
    }
}

/// A team binds its reviewer definitions; a join must name one the team already binds.
fn bound_reviewer(
    reviewers: Option<&Value>,
    reviewer: Option<&str>,
    team_id: &str,
) -> Result<(), TeamRefusal> {
    let mut names = reviewer_names(reviewers)?;
    let Some(reviewer) = reviewer else {
        return Ok(());
    };
    if names.is_empty() || names.iter().any(|name| name == reviewer) {
        return Ok(());
    }
    names.sort();
    Err(TeamRefusal::new(
        Code::ReviewerMismatch,
        format!(
            "{reviewer} cannot join team {team_id} bound to {}",
            names.join(", ")
        ),
    ))
}

/// The caller already recorded a team: return it, adopting a tree made before a crash.
///
/// `tab` is the team's bound tab; a record made before tab binding records it now.
async fn readmit<P: AdmissionRecords + TeamTreeEffects + ?Sized>(
    ports: &P,
    admission: &Admission<'_>,
    mut own: Map<String, Value>,
    team_id: Option<&str>,
    tab: Value,
) -> Result<TeamBinding, TeamError> {
    let caller = admission.caller;
    let task = admission.task;
    let null = Value::Null;
    let own_team = own.get("team_id").unwrap_or(&null).clone();
    let treeless = own.get("checkout_mode").and_then(Value::as_str) == Some(TREELESS);
    let named = match team_id {
        // A treeless team is named by its task, so a joined execution re-admits the team it
        // joined.
        None if treeless => py_str(&own_team),
        named => named.unwrap_or(&caller.execution_id).to_owned(),
    };
    let admitted = own
        .get("admitted_task_id")
        .or_else(|| own.get("task_id"))
        .unwrap_or(&null);
    if admitted.as_str() != Some(task.id.as_str()) || own_team.as_str() != Some(named.as_str()) {
        return refuse(
            Code::TeamBindingDrift,
            format!(
                "execution {} is bound to team {} for task {}",
                caller.execution_id,
                py_str(&own_team),
                py_str(own.get("task_id").unwrap_or(&null))
            ),
        );
    }
    bound_reviewer(own.get("reviewers"), admission.reviewer, &py_str(&own_team))?;
    if own.get("task_id").and_then(Value::as_str) != Some(task.id.as_str()) {
        team(ports, admission, &named).await?;
    }
    let rebound = &tab != own.get("tab_title").unwrap_or(&null);
    own.insert("tab_title".to_owned(), tab.clone());
    let own = Value::Object(own);
    if let Some(binding) = binding_from_record(&own)? {
        if !treeless {
            verify_tree(ports, &binding).await?;
        }
        if rebound {
            ports.merge_admission_output(&caller.step.id, own).await?;
        }
        return Ok(binding);
    }
    if treeless {
        // A treeless record is written whole; an incomplete one must not fall through to a tree.
        return refuse(
            Code::TeamBindingDrift,
            format!(
                "treeless team {} has an incomplete record",
                py_str(&own_team)
            ),
        );
    }
    let branch = py_str(own.get("branch").unwrap_or(&null));
    let tree = match ports.tree_by_branch(&caller.project_id, &branch).await? {
        Some(tree) if ports.dir_exists(&tree.worktree_path).await => tree,
        _ => {
            let parent = match own.get("parent_team_id").and_then(Value::as_str) {
                Some(parent) if !parent.is_empty() => team_binding(ports, parent).await?,
                _ => None,
            };
            let tab = tab.as_str();
            return create_team_tree(
                ports,
                caller,
                task,
                admission.reviewer,
                tab,
                parent.as_ref(),
            )
            .await;
        }
    };
    rebind_tree(ports, caller, task, own, &branch, &tree).await
}

/// Bind the tree Git made for the recorded intent before a crash, when it is the task's.
async fn rebind_tree<P: AdmissionRecords + TeamTreeEffects + ?Sized>(
    ports: &P,
    caller: &Caller,
    task: &TaskFacts,
    mut own: Value,
    branch: &str,
    tree: &TreeFacts,
) -> Result<TeamBinding, TeamError> {
    if tree.task_id.as_deref() != Some(task.id.as_str()) {
        return refuse(
            Code::TeamBranchTaken,
            format!(
                "branch {branch} belongs to tree {} of another task",
                tree.id
            ),
        );
    }
    if let Some(record) = own.as_object_mut() {
        record.remove("admitted_task_id");
        record.insert("worktree_id".to_owned(), json!(tree.id));
        record.insert("worktree_path".to_owned(), json!(tree.worktree_path));
    }
    // The intent carries every other binding field; Python fails the call when it does not.
    let binding = binding_from_record(&own)?.ok_or(TeamReadFailure)?;
    verify_tree(ports, &binding).await?;
    ports
        .merge_admission_output(&caller.step.id, binding_record(&binding))
        .await?;
    Ok(binding)
}

/// Team `team_id`'s admit row and its complete binding for the admission's task.
///
/// An epic team also binds an open leaf below its epic that has no live team of its own.
async fn team<P: AdmissionRecords + ?Sized>(
    ports: &P,
    admission: &Admission<'_>,
    team_id: &str,
) -> Result<(StepRow, TeamBinding), TeamError> {
    let caller = admission.caller;
    let task = admission.task;
    let step = match ports.execution(Some(&caller.project_id), team_id).await? {
        Some(_) => ports.admission_step(team_id).await?,
        None => None,
    };
    let record = recorded_team(step.as_ref()).unwrap_or_default();
    let binding = binding_from_record(&record)?;
    let (Some(step), Some(binding)) = (step, binding) else {
        return refuse(
            Code::TeamMissing,
            format!("team {team_id} has no complete admission"),
        );
    };
    if binding.project_id != caller.project_id {
        return refuse(
            Code::TeamMissing,
            format!("team {team_id} has no complete admission"),
        );
    }
    let binds_leaf = binding.task_id == task.id
        || (binding.mode == EPIC_MODE
            && open_leaf_below(ports, &binding.task_id, &task.id)
                .await?
                .is_some()
            && !any_live_team(ports, std::slice::from_ref(&task.id)).await?);
    if !binds_leaf {
        return refuse(
            Code::TeamTaskMismatch,
            format!("team {team_id} is bound to task {}", binding.task_id),
        );
    }
    Ok((step, binding))
}

/// A replacement execution joins team `team_id` for the same task, recording its binding on
/// its own admit row.
async fn join<P: AdmissionRecords + TeamTreeEffects + ?Sized>(
    ports: &P,
    admission: &Admission<'_>,
    team_id: &str,
    tab_title: Option<&str>,
) -> Result<TeamBinding, TeamError> {
    let (step, mut binding) = team(ports, admission, team_id).await?;
    let tab = bound_tab(Some(&json!(binding.tab_title)), tab_title)?;
    bound_reviewer(Some(&json!(binding.reviewers)), admission.reviewer, team_id)?;
    let mut team = recorded_team(Some(&step)).unwrap_or_else(|| json!({}));
    // A treeless team has no tree to verify; its joined executions record the same marker.
    let treeless = team.get("checkout_mode").and_then(Value::as_str) == Some(TREELESS);
    if !treeless {
        verify_tree(ports, &binding).await?;
    }
    let tab = tab.as_str().map(str::to_owned);
    if tab != binding.tab_title {
        // A team admitted before tab binding records the first proposed tab as its own.
        binding.tab_title = tab;
        team["tab_title"] = json!(binding.tab_title);
        ports.merge_admission_output(&step.id, team).await?;
    }
    let mut record = binding_record(&binding);
    if treeless {
        record["checkout_mode"] = json!(TREELESS);
    }
    if binding.task_id != admission.task.id {
        record["admitted_task_id"] = json!(admission.task.id);
    }
    ports
        .merge_admission_output(&admission.caller.step.id, record)
        .await?;
    Ok(binding)
}

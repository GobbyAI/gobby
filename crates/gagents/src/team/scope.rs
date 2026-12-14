//! A team's spawn scope and membership: the spawn guard, the pod authority checks and the three
//! membership readers other owners call.

use std::collections::HashSet;

use serde_json::Value;

use super::records::{
    DefinitionRead, EPIC_MODE, SINGLE_MODE, ScopeTeam, ScopedTask, SeatTarget, SessionFacts,
    TaskFacts, TeamBinding, TeamReads, binding_from_record, parse_uuid_reference, recorded_team,
    team_binding,
};
use super::{BoxFut, TeamError, TeamReadFailure, TeamRefusalCode as Code, refuse};

pub(crate) const PIPELINE_SOURCE: &str = "pipeline";
pub(crate) const PIPELINE_PREFIX: &str = "pipeline-";
/// The agent depth limit bounds the walk from a seat to its runbook.
const SEAT_DEPTH_LIMIT: usize = 5;
const EPIC_TASK_TYPE: &str = "epic";

/// The verified spawning session's facts the spawn guard reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnCaller {
    pub session_id: String,
    pub external_id: String,
    pub project_id: Option<String>,
    pub machine_id: Option<String>,
}

/// The spawn guard's port: the team reads plus the main checkout root and path resolution.
pub trait SpawnScope: TeamReads {
    /// The project's main checkout root on `machine_id`. A missing machine or checkout is the
    /// owner's refusal, which the guard passes through unchanged.
    fn main_checkout_root<'a>(
        &'a self,
        project_id: &'a str,
        machine_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, TeamError>>;

    /// A path resolved as Python's non-strict `Path.resolve` resolves it.
    fn resolve_path<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<String, TeamReadFailure>>;
}

/// Refuse a seat spawn by a team runbook that would leave its admitted team.
///
/// `Ok(())` also covers a caller whose runbook declares no admission step. A binding that
/// cannot be read refuses rather than passing.
pub async fn check_team_spawn<P: SpawnScope + ?Sized>(
    ports: &P,
    caller: &SpawnCaller,
    target: &SeatTarget,
) -> Result<(), TeamError> {
    let Some(binding) =
        caller_binding(ports, caller.project_id.as_deref(), &caller.external_id).await?
    else {
        return Ok(());
    };
    if required_task(ports, &binding.task_id).await?.closed {
        return refuse(
            Code::TeamClosed,
            format!(
                "team {} collapsed when task {} closed",
                binding.team_id, binding.task_id
            ),
        );
    }
    // Python reads an empty option as unset.
    let set = |value: &Option<String>| value.as_deref().is_some_and(|text| !text.is_empty());
    if matches!(target.checkout_mode.as_deref(), Some("worktree" | "clone"))
        || set(&target.branch_name)
        || set(&target.base_branch)
        || set(&target.clone_id)
    {
        return refuse(
            Code::TeamTreeFixed,
            "team seats join the admitted tree; they cannot create a branch, worktree or clone",
        );
    }
    if let Some(reference) = &target.task_id {
        let resolved = ports
            .resolve_task_ref(reference, &binding.project_id)
            .await?;
        if resolved.as_deref() != Some(binding.task_id.as_str()) {
            return refuse(
                Code::TeamTaskMismatch,
                format!(
                    "team {} is bound to task {}",
                    binding.team_id, binding.task_id
                ),
            );
        }
    }
    if target.main_checkout {
        let main = ports
            .main_checkout_root(&binding.project_id, caller.machine_id.as_deref())
            .await?;
        let at_main = match (&target.worktree_id, &target.project_path) {
            (None, Some(path)) => {
                ports.resolve_path(path).await? == ports.resolve_path(&main).await?
            }
            _ => false,
        };
        if !at_main {
            return refuse(
                Code::TeamTreeMismatch,
                "this seat must use the main checkout",
            );
        }
        return Ok(());
    }
    let tree = binding.worktree_id.as_deref().unwrap_or("None");
    if target.worktree_id.is_none() && target.project_path.is_none() {
        return refuse(
            Code::TeamTreeRequired,
            format!("team seats name the team tree {tree} by worktree_id or project_path"),
        );
    }
    // An explicit reference must resolve to the team's own tree. An unresolvable one names no
    // tree, so it refuses even for a treeless team, whose binding also has none (ruling cf66ca6d).
    if let Some(reference) = &target.worktree_id {
        let resolved = ports.resolve_tree_ref(reference).await?;
        if resolved.is_none() || resolved != binding.worktree_id {
            return refuse(
                Code::TeamTreeMismatch,
                format!("team {} works in tree {tree}", binding.team_id),
            );
        }
    }
    if let Some(path) = &target.project_path {
        let inside = match &binding.worktree_path {
            Some(own) => ports.resolve_path(path).await? == ports.resolve_path(own).await?,
            None => false,
        };
        if !inside {
            let own = binding.worktree_path.as_deref().unwrap_or("None");
            return refuse(
                Code::TeamTreeMismatch,
                format!("team {} works in {own}", binding.team_id),
            );
        }
    }
    Ok(())
}

/// The task's own live team, or its containing epic team for a primary leaf.
pub async fn task_team<R: TeamReads + ?Sized>(
    reads: &R,
    task_id: &str,
) -> Result<Option<TeamBinding>, TeamError> {
    // The live rows come in admission order; the latest live team on the task stands for it.
    let own = reads
        .live_teams(&[task_id.to_owned()])
        .await?
        .into_iter()
        .rev()
        .find(|team| team.task_id == task_id);
    let scoped = match own {
        Some(team) => Some(team),
        None => epic_team_above(reads, task_id).await?,
    };
    match scoped {
        Some(team) => team_binding(reads, &team.team_id).await,
        None => Ok(None),
    }
}

/// The live epic-mode team above `task_id`. Python keys the live rows by task: each task keeps
/// the position of its first live admission and its latest row stands for it.
async fn epic_team_above<R: TeamReads + ?Sized>(
    reads: &R,
    task_id: &str,
) -> Result<Option<ScopeTeam>, TeamReadFailure> {
    let ancestors = reads.ancestor_ids(task_id).await?;
    if ancestors.is_empty() {
        return Ok(None);
    }
    let rows = reads.live_teams(&ancestors).await?;
    let mut seen = HashSet::new();
    for row in &rows {
        if !seen.insert(row.task_id.as_str()) {
            continue;
        }
        let latest = rows.iter().rev().find(|team| team.task_id == row.task_id);
        if let Some(team) = latest.filter(|team| team.mode == EPIC_MODE) {
            return Ok(Some(team.clone()));
        }
    }
    Ok(None)
}

/// A bound manager's own team, or one of its open leaf pods.
pub async fn managed_task_team<R: TeamReads + ?Sized>(
    reads: &R,
    caller_id: &str,
    task_id: &str,
) -> Result<Option<TeamBinding>, TeamError> {
    let Some(manager) = seat_team(reads, caller_id).await? else {
        return Ok(None);
    };
    if !bound_coordinator(reads, caller_id, &manager.task_id).await? {
        return Ok(None);
    }
    if task_id != manager.task_id
        && (manager.mode != EPIC_MODE
            || open_leaf_below(reads, &manager.task_id, task_id)
                .await?
                .is_none())
    {
        return Ok(None);
    }
    Ok(task_team(reads, task_id).await?.filter(|team| {
        team.team_id == manager.team_id
            || team.parent_team_id.as_deref() == Some(manager.team_id.as_str())
    }))
}

/// The parent epic team, when its bound manager admits a pod for an unclaimed open leaf.
pub async fn pod_parent<R: TeamReads + ?Sized>(
    reads: &R,
    caller_id: &str,
    task_id: &str,
    parent_id: &str,
) -> Result<TeamBinding, TeamError> {
    let parent = epic_manager(reads, caller_id, task_id, parent_id).await?;
    let leaf = required_task(reads, task_id).await?;
    if leaf
        .claimed_by_session_id
        .as_deref()
        .is_some_and(|claim| !claim.is_empty())
    {
        return refuse(
            Code::PodLeafClaimed,
            "release the leaf claim before admitting its pod",
        );
    }
    if leaf.blocked {
        return refuse(
            Code::PodLeafBlocked,
            "resolve the leaf's dependencies first",
        );
    }
    Ok(parent)
}

/// The admitted pod `team_id`, when the epic's bound manager relaunches its seats.
///
/// A relaunch may follow the leaf's claim, so only the epic's authority is checked.
pub async fn pod_relaunch<R: TeamReads + ?Sized>(
    reads: &R,
    caller_id: &str,
    task_id: &str,
    team_id: &str,
    parent_id: Option<&str>,
) -> Result<TeamBinding, TeamError> {
    let binding = match parse_uuid_reference(team_id) {
        Some(team) => team_binding(reads, &team).await?,
        None => None,
    };
    let Some(binding) = binding else {
        return refuse(Code::TeamMissing, format!("team {team_id} is not admitted"));
    };
    let Some(pod_parent) = binding.parent_team_id.clone() else {
        return refuse(Code::TeamNotPod, format!("team {team_id} is not a Dev Pod"));
    };
    if let Some(parent_id) = parent_id
        && pod_parent != parent_id
    {
        return refuse(
            Code::PodParentMismatch,
            format!("team {team_id} is not a pod of epic team {parent_id}; pass team_id alone"),
        );
    }
    if binding.task_id != task_id {
        return refuse(
            Code::TeamTaskMismatch,
            format!("team {team_id} is not admitted for task {task_id}"),
        );
    }
    match epic_manager(reads, caller_id, task_id, &pod_parent).await {
        Err(TeamError::Refused(refusal)) if refusal.code == Code::PodParentInvalid => refuse(
            refusal.code,
            format!(
                "{}; to relaunch an admitted pod, pass team_id alone",
                refusal.message
            ),
        ),
        Err(other) => Err(other),
        Ok(_) => Ok(binding),
    }
}

/// The parent team, when its declared coordinator admits an open leaf below its epic.
async fn epic_manager<R: TeamReads + ?Sized>(
    reads: &R,
    caller_id: &str,
    task_id: &str,
    parent_id: &str,
) -> Result<TeamBinding, TeamError> {
    let invalid = || {
        refuse(
            Code::PodParentInvalid,
            "only the parent team's declared coordinator admits a leaf team",
        )
    };
    let Some(parent) = seat_team(reads, caller_id).await? else {
        return invalid();
    };
    if parent.team_id != parent_id || parent.mode != EPIC_MODE {
        return invalid();
    }
    // The live rows come in admission order; a later live team on the epic task supersedes.
    let live = reads
        .live_teams(std::slice::from_ref(&parent.task_id))
        .await?;
    let current = live
        .iter()
        .rev()
        .find(|team| team.task_id == parent.task_id);
    if current.is_none_or(|team| team.team_id != parent.team_id)
        || !bound_coordinator(reads, caller_id, &parent.task_id).await?
        || open_leaf_below(reads, &parent.task_id, task_id)
            .await?
            .is_none()
    {
        return invalid();
    }
    if seat_team_held(reads, &parent).await? {
        return refuse(
            Code::TeamHeld,
            "the epic is held; resume after its hold is lifted",
        );
    }
    Ok(parent)
}

/// Whether the caller's run is bound to `task_id` and its installed definition declares it the
/// team's manager.
async fn bound_coordinator<R: TeamReads + ?Sized>(
    reads: &R,
    caller_id: &str,
    task_id: &str,
) -> Result<bool, TeamReadFailure> {
    let run = reads.agent_run_by_session(caller_id).await?;
    if run.is_none_or(|run| run.task_id.as_deref() != Some(task_id)) {
        return Ok(false);
    }
    reads.declares_team_manager(caller_id).await
}

/// Whether an epic team, or a pod's parent epic team, is held. A pod whose parent has no
/// complete binding is held.
async fn seat_team_held<R: TeamReads + ?Sized>(
    reads: &R,
    binding: &TeamBinding,
) -> Result<bool, TeamError> {
    let epic = match &binding.parent_team_id {
        Some(parent_id) => match team_binding(reads, parent_id).await? {
            Some(parent) => parent,
            None => return Ok(true),
        },
        None => binding.clone(),
    };
    if epic.mode != EPIC_MODE {
        return Ok(false);
    }
    Ok(required_task(reads, &epic.task_id).await?.escalated)
}

/// The admitted team whose runbook launched this seat, or None outside any team.
///
/// The original run's parent comes first, then each resumed run's and the session's own parent:
/// a resume re-parents the seat, and the runbook that launched it stays authoritative. A parent
/// whose binding refuses or is absent is skipped; only a port failure surfaces.
pub async fn seat_team<R: TeamReads + ?Sized>(
    reads: &R,
    session_id: &str,
) -> Result<Option<TeamBinding>, TeamReadFailure> {
    let Some(seat) = reads.session(session_id).await? else {
        return Ok(None);
    };
    let mut parents = Vec::new();
    let mut seen = HashSet::new();
    let mut run = match &seat.agent_run_id {
        Some(run_id) => reads.agent_run(run_id).await?,
        None => None,
    };
    while let Some(current) = run {
        if !seen.insert(current.id.clone()) {
            break;
        }
        parents.extend(current.parent_session_id);
        run = match &current.resume_previous_run_id {
            Some(previous) => reads.agent_run(previous).await?,
            None => None,
        };
    }
    parents.reverse();
    parents.extend(seat.parent_session_id.filter(|parent| !parent.is_empty()));
    for parent in parents {
        let Some(runbook) = pipeline_ancestor(reads, &parent).await? else {
            continue;
        };
        match caller_binding(reads, runbook.project_id.as_deref(), &runbook.external_id).await {
            Ok(Some(team)) => return Ok(Some(team)),
            Ok(None) | Err(TeamError::Refused(_)) => {}
            Err(TeamError::Read(failure)) => return Err(failure),
        }
    }
    Ok(None)
}

/// The nearest pipeline session at or above `session_id`, within the agent depth limit.
async fn pipeline_ancestor<R: TeamReads + ?Sized>(
    reads: &R,
    session_id: &str,
) -> Result<Option<SessionFacts>, TeamReadFailure> {
    let mut session = reads.session(session_id).await?;
    for _ in 0..SEAT_DEPTH_LIMIT {
        let Some(current) = session else {
            return Ok(None);
        };
        if current.source == PIPELINE_SOURCE {
            return Ok(Some(current));
        }
        session = match current.parent_session_id.as_deref() {
            Some(parent) if !parent.is_empty() => reads.session(parent).await?,
            _ => None,
        };
    }
    Ok(None)
}

/// The team of the pipeline execution a session runs, or None when its runbook declares no
/// admission step. A caller outside any readable execution refuses as unreadable (R8).
async fn caller_binding<R: TeamReads + ?Sized>(
    reads: &R,
    project_id: Option<&str>,
    external_id: &str,
) -> Result<Option<TeamBinding>, TeamError> {
    let unreadable = || refuse(Code::TeamBindingUnreadable, "team binding cannot be read");
    let (Some(project_id), Some(execution_id)) =
        (project_id, external_id.strip_prefix(PIPELINE_PREFIX))
    else {
        return unreadable();
    };
    let Some(execution) = reads.execution(Some(project_id), execution_id).await? else {
        return unreadable();
    };
    match execution.definition {
        DefinitionRead::Missing | DefinitionRead::Unparseable => return unreadable(),
        DefinitionRead::Parsed {
            declares_admit_step: false,
        } => return Ok(None),
        DefinitionRead::Parsed { .. } => {}
    }
    let step = reads.admission_step(execution_id).await?;
    let record = recorded_team(step.as_ref()).unwrap_or(Value::Null);
    match binding_from_record(&record)? {
        Some(binding) => Ok(Some(binding)),
        None => refuse(
            Code::TeamAdmissionIncomplete,
            format!("execution {execution_id} launches team seats before its admission completed"),
        ),
    }
}

/// A task row the store must hold; its absence is a store failure.
pub(crate) async fn required_task<R: TeamReads + ?Sized>(
    reads: &R,
    task_id: &str,
) -> Result<TaskFacts, TeamReadFailure> {
    reads.task(task_id).await?.ok_or(TeamReadFailure)
}

/// The open, non-epic task `task_id` below `epic_id` with no children of its own, or None.
pub(crate) async fn open_leaf_below<R: TeamReads + ?Sized>(
    reads: &R,
    epic_id: &str,
    task_id: &str,
) -> Result<Option<ScopedTask>, TeamReadFailure> {
    if reads.has_children(task_id).await? {
        return Ok(None);
    }
    Ok(reads
        .open_descendants(epic_id)
        .await?
        .into_iter()
        .find(|task| task.id == task_id && task.task_type != EPIC_TASK_TYPE))
}

/// Whether any of `task_ids` has a live team.
pub(crate) async fn any_live_team<R: TeamReads + ?Sized>(
    reads: &R,
    task_ids: &[String],
) -> Result<bool, TeamReadFailure> {
    if task_ids.is_empty() {
        return Ok(false);
    }
    Ok(!reads.live_teams(task_ids).await?.is_empty())
}

/// The mode admitting `task` runs in. A live team above it, or below an epic, overlaps; the
/// refusal names no task or team (S4).
pub(crate) async fn admission_mode<R: TeamReads + ?Sized>(
    reads: &R,
    task: &TaskFacts,
) -> Result<&'static str, TeamError> {
    let overlap = || refuse(Code::TeamOverlap, "task scope overlaps a live team");
    if any_live_team(reads, &reads.ancestor_ids(&task.id).await?).await? {
        return overlap();
    }
    if task.task_type != EPIC_TASK_TYPE {
        return Ok(SINGLE_MODE);
    }
    let below: Vec<String> = reads
        .open_descendants(&task.id)
        .await?
        .into_iter()
        .map(|task| task.id)
        .collect();
    if any_live_team(reads, &below).await? {
        return overlap();
    }
    Ok(EPIC_MODE)
}

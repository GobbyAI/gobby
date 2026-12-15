//! A team's tree: epic and leaf naming, and the checkout effects admission drives through owners.

use serde_json::json;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use super::admission::{AdmissionRecords, Caller};
use super::records::{
    EPIC_MODE, SINGLE_MODE, TREELESS, TaskFacts, TeamBinding, binding_from_record, binding_record,
    recorded_team, team_binding,
};
use super::scope::{admission_mode, required_task};
use super::{BoxFut, TeamError, TeamReadFailure, TeamRefusalCode as Code, refuse};

const ENDED_EXECUTIONS: [&str; 3] = ["completed", "failed", "cancelled"];

/// A worktree row's fields admission reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeFacts {
    pub id: String,
    pub project_id: String,
    pub task_id: Option<String>,
    pub branch_name: String,
    pub base_branch: Option<String>,
    pub worktree_path: String,
    /// Python's `tree_is_live`: status active, or merged while its open task's team keeps
    /// working, and the directory exists.
    pub live: bool,
}

/// The main checkout's attached path and branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutTarget {
    pub path: String,
    pub branch: String,
}

/// A checkout effect's failure. Its text is internal and never reaches a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEffectFailure {
    pub internal: String,
}

/// Why an adopted tree could not be repaired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepairFailure {
    /// The epic branch has no head to base a markerless tree on.
    NoBaseHead,
    Failed(TreeEffectFailure),
}

/// What a new team tree is cut from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeCreate {
    pub task_id: String,
    pub branch: String,
    pub base_branch: String,
    pub project_id: String,
    pub main_path: String,
    pub provider: String,
    pub parent_session_id: String,
    /// The epic or leaf directory; None lets the owner name a single team's tree.
    pub directory: Option<String>,
}

/// The tree the owner created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedTree {
    pub worktree_id: Option<String>,
    pub branch: String,
    pub path: String,
}

/// The checkout effects admission runs. Owners: B0-CLOSE (target), AG-4 (create, adopt, repair),
/// RULE-N1 (branch read), the code index gateway (pin).
pub trait TeamTreeEffects: Send + Sync {
    /// The main checkout's attached path and branch; None when it is detached.
    fn main_checkout_target<'a>(
        &'a self,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<CheckoutTarget>, TreeEffectFailure>>;

    /// The branch a tree for `task` takes: `explicit` sanitized, else the task-titled branch.
    fn branch_name(&self, task: &TaskFacts, explicit: Option<&str>) -> String;

    /// Cut the branch and worktree; the owner cleans up after its own failure.
    fn create_tree<'a>(
        &'a self,
        request: &'a TreeCreate,
    ) -> BoxFut<'a, Result<CreatedTree, TreeEffectFailure>>;

    /// Why a pod cannot adopt `tree` on `leaf_branch` from `base_branch`, or None when it can.
    fn adoption_refusal<'a>(
        &'a self,
        tree: &'a TreeFacts,
        base_branch: &'a str,
        leaf_branch: &'a str,
        main_path: &'a str,
    ) -> BoxFut<'a, Option<String>>;

    /// Give an adopted tree its isolation marker, keeping a marker's valid base.
    fn repair_adopted_tree<'a>(
        &'a self,
        main_path: &'a str,
        tree: &'a TreeFacts,
        parent: &'a TeamBinding,
        provider: &'a str,
    ) -> BoxFut<'a, Result<(), RepairFailure>>;

    /// The branch checked out at `path`, or None when Git cannot say.
    fn current_branch<'a>(&'a self, path: &'a str) -> BoxFut<'a, Option<String>>;

    fn dir_exists<'a>(&'a self, path: &'a str) -> BoxFut<'a, bool>;

    /// Pin the tree's code index, best effort.
    fn pin_index<'a>(&'a self, path: &'a str) -> BoxFut<'a, ()>;
}

/// The title slug team trees share: lowercase hyphenated letters and numbers, 40 at most.
///
/// Python's `str.isalnum` keeps letters and numbers, read here from the Unicode general
/// categories L* and N*. Empty when the title has no slug characters.
pub fn title_slug(title: &str) -> String {
    let kept: String = title
        .to_lowercase()
        .chars()
        .map(|c| if c == ' ' { '-' } else { c })
        .filter(|c| {
            *c == '-'
                || matches!(
                    c.general_category_group(),
                    GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
                )
        })
        .collect();
    let joined = kept
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let cut: String = joined.chars().take(40).collect();
    cut.trim_end_matches('-').to_owned()
}

/// `prefix`, then `-slug` when the title has one.
fn directory(prefix: String, title: &str) -> String {
    match title_slug(title) {
        slug if slug.is_empty() => prefix,
        slug => format!("{prefix}-{slug}"),
    }
}

/// An epic team's branch and worktree directory.
pub fn epic_names(epic_seq: i64, epic_title: &str) -> (String, String) {
    (
        format!("epic/{epic_seq}/main"),
        directory(format!("wt-epic-{epic_seq}"), epic_title),
    )
}

/// A leaf pod's branch and worktree directory under its admitted epic.
pub fn leaf_names(epic_seq: i64, leaf_seq: i64, leaf_title: &str) -> (String, String) {
    (
        format!("epic/{epic_seq}/{leaf_seq}"),
        directory(format!("wt-epic-{epic_seq}-{leaf_seq}"), leaf_title),
    )
}

/// A task's sequence number; admission refuses a task without one before any tree work.
fn seq_of(task: &TaskFacts) -> Result<i64, TeamReadFailure> {
    task.seq_num.ok_or(TeamReadFailure)
}

/// The main checkout's attached target. An owner failure keeps its text internal (S4).
async fn main_target<P: TeamTreeEffects + ?Sized>(
    ports: &P,
    project_id: &str,
) -> Result<CheckoutTarget, TeamError> {
    match ports.main_checkout_target(project_id).await {
        Ok(Some(target)) => Ok(target),
        Ok(None) => refuse(Code::MainCheckoutUnavailable, "main checkout is detached"),
        Err(_) => refuse(
            Code::MainCheckoutUnavailable,
            "main checkout is unavailable",
        ),
    }
}

/// Record a new team for `task`, then cut its branch and tree.
///
/// The intent is recorded before the tree is created, so a re-run after a crash adopts it. A
/// pod adopts its leaf's live pre-pod tree when no team still holds it.
pub(crate) async fn create_team_tree<P: AdmissionRecords + TeamTreeEffects + ?Sized>(
    ports: &P,
    caller: &Caller,
    task: &TaskFacts,
    reviewer: Option<&str>,
    tab_title: Option<&str>,
    parent: Option<&TeamBinding>,
) -> Result<TeamBinding, TeamError> {
    let existing = ports.tree_by_task(&task.id).await?.filter(|tree| tree.live);
    if parent.is_none()
        && let Some(tree) = &existing
    {
        return refuse(
            Code::TeamExists,
            format!(
                "task {} already has team tree {}",
                task.id, tree.worktree_path
            ),
        );
    }
    let mode = match parent {
        Some(_) => SINGLE_MODE,
        None => admission_mode(ports, task).await?,
    };
    let target = main_target(ports, &caller.project_id).await?;
    let mut base_branch = target.branch.clone();
    let mut names = (mode == EPIC_MODE)
        .then(|| seq_of(task).map(|seq| epic_names(seq, &task.title)))
        .transpose()?;
    if let Some(parent) = parent {
        verify_tree(ports, parent).await?;
        base_branch = parent.branch.clone();
        let epic = required_task(ports, &parent.task_id).await?;
        names = Some(leaf_names(seq_of(&epic)?, seq_of(task)?, &task.title));
    }
    let (explicit, directory) = names.unzip();
    let branch = ports.branch_name(task, explicit.as_deref());
    if let (Some(parent), Some(tree)) = (parent, existing) {
        let pod = TeamBinding {
            team_id: caller.execution_id.clone(),
            task_id: task.id.clone(),
            project_id: caller.project_id.clone(),
            branch,
            base_branch: parent.branch.clone(),
            worktree_id: Some(tree.id.clone()),
            worktree_path: Some(tree.worktree_path.clone()),
            reviewers: reviewer.into_iter().map(str::to_owned).collect(),
            mode: SINGLE_MODE.to_owned(),
            tab_title: tab_title.map(str::to_owned),
            parent_team_id: Some(parent.team_id.clone()),
        };
        return adopt_leaf_tree(ports, caller, &tree, parent, pod, &target.path).await;
    }
    let taken = ports.tree_by_branch(&caller.project_id, &branch).await?;
    if taken.is_some_and(|tree| tree.live) {
        return refuse(
            Code::TeamBranchTaken,
            format!("branch {branch} already has a tree"),
        );
    }
    let reviewers: Vec<&str> = reviewer.into_iter().collect();
    let intent = json!({
        "team_id": caller.execution_id,
        "task_id": task.id,
        "project_id": caller.project_id,
        "branch": branch,
        "base_branch": base_branch,
        "reviewers": reviewers,
        "mode": mode,
        "tab_title": tab_title,
        "parent_team_id": parent.map(|parent| &parent.team_id),
    });
    ports
        .merge_admission_output(&caller.step.id, intent)
        .await?;
    let request = TreeCreate {
        task_id: task.id.clone(),
        branch: branch.clone(),
        base_branch: base_branch.clone(),
        project_id: caller.project_id.clone(),
        main_path: target.path.clone(),
        provider: caller.session.source.clone(),
        parent_session_id: caller.session.id.clone(),
        directory,
    };
    let Ok(made) = ports.create_tree(&request).await else {
        return refuse(Code::TeamTreeFailed, "team tree could not be created");
    };
    let worktree_id = match made.worktree_id {
        Some(id) if made.branch == branch => id,
        other => {
            let id = other.as_deref().unwrap_or("None");
            return refuse(
                Code::TeamTreeFailed,
                format!("tree {id} is not on branch {branch}"),
            );
        }
    };
    let binding = TeamBinding {
        team_id: caller.execution_id.clone(),
        task_id: task.id.clone(),
        project_id: caller.project_id.clone(),
        branch,
        base_branch,
        worktree_id: Some(worktree_id),
        worktree_path: Some(made.path.clone()),
        reviewers: reviewers.into_iter().map(str::to_owned).collect(),
        mode: mode.to_owned(),
        tab_title: tab_title.map(str::to_owned),
        parent_team_id: parent.map(|parent| parent.team_id.clone()),
    };
    ports
        .merge_admission_output(&caller.step.id, binding_record(&binding))
        .await?;
    ports.pin_index(&made.path).await;
    Ok(binding)
}

/// Bind pod `binding` to its leaf's live tree when the tree is clean and no team still holds it.
async fn adopt_leaf_tree<P: AdmissionRecords + TeamTreeEffects + ?Sized>(
    ports: &P,
    caller: &Caller,
    tree: &TreeFacts,
    parent: &TeamBinding,
    binding: TeamBinding,
    main_path: &str,
) -> Result<TeamBinding, TeamError> {
    let mut refusal = ports
        .adoption_refusal(tree, &parent.branch, &binding.branch, main_path)
        .await;
    if refusal.is_none() && held_by_prior_team(ports, tree).await? {
        refusal = Some("a team admitted on it still holds it".to_owned());
    }
    if let Some(refusal) = refusal {
        return refuse(
            Code::TeamExists,
            format!(
                "task {} already has team tree {}: {refusal}",
                binding.task_id, tree.worktree_path
            ),
        );
    }
    verify_tree(ports, &binding).await?;
    match ports
        .repair_adopted_tree(main_path, tree, parent, &caller.session.source)
        .await
    {
        Ok(()) => {}
        Err(RepairFailure::NoBaseHead) => {
            return refuse(
                Code::TeamTreeFailed,
                format!(
                    "epic branch {} has no head to base the tree on",
                    parent.branch
                ),
            );
        }
        Err(RepairFailure::Failed(_)) => {
            return refuse(Code::TeamTreeFailed, "team tree could not be repaired");
        }
    }
    ports
        .merge_admission_output(&caller.step.id, binding_record(&binding))
        .await?;
    ports.pin_index(&tree.worktree_path).await;
    Ok(binding)
}

/// Whether a team admitted on `tree` still holds it: its execution has not ended, its binding is
/// incomplete, or a seat of it still works.
async fn held_by_prior_team<P: AdmissionRecords + ?Sized>(
    ports: &P,
    tree: &TreeFacts,
) -> Result<bool, TeamError> {
    for team_id in ports.prior_team_ids(&tree.id).await? {
        let execution = ports.execution(Some(&tree.project_id), &team_id).await?;
        if execution.is_none_or(|execution| !ENDED_EXECUTIONS.contains(&execution.status.as_str()))
        {
            return Ok(true);
        }
        match team_binding(ports, &team_id).await? {
            Some(prior) if !ports.team_seats_live(&prior).await? => {}
            _ => return Ok(true),
        }
    }
    Ok(false)
}

/// Record a treeless team for `task`: no branch or tree, its seats work in the main checkout.
pub(crate) async fn create_treeless_team<P: AdmissionRecords + TeamTreeEffects + ?Sized>(
    ports: &P,
    caller: &Caller,
    task: &TaskFacts,
    reviewer: Option<&str>,
    tab_title: Option<&str>,
) -> Result<TeamBinding, TeamError> {
    if let Some(tree) = ports.tree_by_task(&task.id).await?.filter(|tree| tree.live) {
        return refuse(
            Code::TeamExists,
            format!(
                "task {} already has team tree {}",
                task.id, tree.worktree_path
            ),
        );
    }
    let mode = admission_mode(ports, task).await?;
    if mode == EPIC_MODE {
        return refuse(
            Code::CheckoutModeEpic,
            format!(
                "epic {} needs a team tree; checkout_mode none is single",
                task.id
            ),
        );
    }
    let target = main_target(ports, &caller.project_id).await?;
    let binding = TeamBinding {
        team_id: caller.execution_id.clone(),
        task_id: task.id.clone(),
        project_id: caller.project_id.clone(),
        branch: target.branch.clone(),
        base_branch: target.branch,
        worktree_id: None,
        worktree_path: Some(target.path),
        reviewers: reviewer.into_iter().map(str::to_owned).collect(),
        mode: mode.to_owned(),
        tab_title: tab_title.map(str::to_owned),
        parent_team_id: None,
    };
    let mut record = binding_record(&binding);
    record["checkout_mode"] = json!(TREELESS);
    ports
        .merge_admission_output(&caller.step.id, record)
        .await?;
    Ok(binding)
}

/// The task's treeless team in `project_id` whose teardown has not run, or None.
pub(crate) async fn live_treeless_team<P: AdmissionRecords + ?Sized>(
    ports: &P,
    project_id: &str,
    task_id: &str,
) -> Result<Option<String>, TeamError> {
    for row in ports.treeless_admissions(task_id).await? {
        let record = recorded_team(Some(&row)).unwrap_or_default();
        if let Some(binding) = binding_from_record(&record)?
            && binding.project_id == project_id
        {
            return Ok(Some(binding.team_id));
        }
    }
    Ok(None)
}

/// The team's tree still exists, is live on its recorded branch, and Git reports that branch.
pub(crate) async fn verify_tree<P: AdmissionRecords + TeamTreeEffects + ?Sized>(
    ports: &P,
    binding: &TeamBinding,
) -> Result<(), TeamError> {
    let (Some(tree_id), Some(path)) = (&binding.worktree_id, &binding.worktree_path) else {
        return refuse(
            Code::TeamTreeMissing,
            format!("team {} has no tree", binding.team_id),
        );
    };
    let tree = ports.tree(tree_id).await?;
    if !tree.is_some_and(|tree| tree.live && tree.branch_name == binding.branch) {
        return refuse(
            Code::TeamTreeMissing,
            format!("team {} tree {tree_id} is gone", binding.team_id),
        );
    }
    let current = ports.current_branch(path).await;
    if current.as_deref().map(str::trim) != Some(binding.branch.as_str()) {
        return refuse(
            Code::TeamTreeMissing,
            format!(
                "team {} tree {path} is not on {}",
                binding.team_id, binding.branch
            ),
        );
    }
    Ok(())
}

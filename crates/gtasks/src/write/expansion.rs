//! Applying a compiled expansion run to the task tree (`tasks/expansion/_apply.py`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use gobby_core::postgres_pool::{LockTarget, Pool, Transaction};
use gobby_plans::expansion::{validate_applied_run, validate_compiled_spec};
use gobby_plans::expansion_runs::{self, ExpansionRun};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::annotations::{set_artifacts_in, set_source_files_in};
use super::create::{
    Extras, NewTask, TaskSeqAllocation, checked, create_in, lock_existing, rewrite_in,
};
use super::dependencies::{DependencyType, TaskDependencyMutation, add_in};
use super::labels::SECURITY_REVIEW;
use super::transitions::{lock_closed_ancestors, withdraw_memory_reviews};
use super::{WriteError, column};

mod deferrals;
mod output;
#[cfg(unix)]
mod qa;
mod reconcile;

pub use output::ResetOutput;
pub(crate) use output::{reset_in, reset_tx, wire_files};
#[cfg(unix)]
pub(crate) use qa::{QaRequest, qa_coverage};
use reconcile::{Adopted, Reconciliation, holders, reusable_phase};

const OUTPUT_EXISTS: &str = "Expansion output already exists for this task. \
                             Reset expansion output before applying a new run.";
const EPIC_CRITERIA: &str = "All expanded child tasks must be completed.";
const FILE_SOURCE: &str = "expansion";

/// `ExpansionApplyMutation`: one apply or reset of a parent at a time.
struct ExpansionApply(Uuid);

impl LockTarget for ExpansionApply {
    fn priority(&self) -> i32 {
        250
    }

    fn keys(&self) -> Vec<String> {
        vec![format!("expansion_apply:{}", self.0)]
    }
}

async fn project_of(tx: &Transaction<'_>, task: Uuid) -> Result<Uuid, WriteError> {
    let row = tx
        .query_opt("SELECT project_id FROM tasks WHERE id = $1", &[&task])
        .await?
        .ok_or_else(|| WriteError::NotFound(task.to_string()))?;
    column(&row, 0)
}

fn reference(id: Uuid, seq: Option<i32>) -> String {
    seq.filter(|seq| *seq != 0)
        .map_or_else(|| id.to_string(), |seq| format!("#{seq}"))
}

async fn set_artifact(
    tx: &Transaction<'_>,
    task: Uuid,
    field: &str,
    value: Value,
) -> Result<(), WriteError> {
    let fields = Map::from_iter([(field.to_owned(), value)]);
    set_artifacts_in(tx, &task.to_string(), &fields).await?;
    Ok(())
}

fn as_uuid(value: &Value) -> Option<Uuid> {
    Uuid::parse_str(value.as_str()?).ok()
}

fn uuids(value: Option<&Value>) -> Vec<Uuid> {
    let list = value.and_then(Value::as_array);
    list.into_iter().flatten().filter_map(as_uuid).collect()
}

fn id_map(value: Option<&Value>) -> BTreeMap<String, Uuid> {
    let map = value.and_then(Value::as_object);
    map.into_iter()
        .flatten()
        .filter_map(|(key, id)| Some((key.clone(), as_uuid(id)?)))
        .collect()
}

/// A string member that is not empty.
fn text<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item.get(key)?.as_str().filter(|text| !text.is_empty())
}

fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn texts(item: &Value, key: &str) -> Vec<String> {
    let texts = items(item, key).iter().filter_map(Value::as_str);
    texts.map(str::to_owned).collect()
}

fn owned(item: &Value, key: &str) -> Option<String> {
    text(item, key).map(str::to_owned)
}

/// True when a deferral's `task_ref` names no task yet.
fn is_placeholder(deferral: &Value) -> bool {
    let reference = text(deferral, "task_ref").unwrap_or_default().trim();
    let digits = reference.strip_prefix('#').unwrap_or(reference);
    digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit())
}

async fn lock_row(tx: &Transaction<'_>, task: Uuid) -> Result<(), WriteError> {
    tx.query_opt("SELECT 1 FROM tasks WHERE id = $1 FOR UPDATE", &[&task])
        .await?;
    Ok(())
}

/// Clears one row's closure and returns whether it was closed.
async fn clear_closure(tx: &Transaction<'_>, task: Uuid) -> Result<bool, WriteError> {
    let cleared = tx
        .execute(
            "UPDATE tasks SET closed_at = NULL, closed_reason = NULL,
                    closed_in_session_id = NULL, closed_commit_sha = NULL,
                    updated_at = clock_timestamp()
             WHERE id = $1 AND closed_at IS NOT NULL",
            &[&task],
        )
        .await?;
    Ok(cleared > 0)
}

/// What every task of one apply shares.
struct Apply<'a, 't> {
    tx: &'a Transaction<'t>,
    project: Uuid,
    parent: Uuid,
    session: Option<Uuid>,
    run_label: String,
    plan_block: String,
    target_branch: Option<String>,
}

impl Apply<'_, '_> {
    /// A task under `parent` with the defaults of `_create_task_in_transaction`.
    fn task(&self, title: String, parent: Uuid) -> NewTask {
        NewTask {
            project_id: self.project.to_string(),
            title,
            description: None,
            parent_task_id: Some(parent.to_string()),
            priority: 2,
            task_type: "task".to_owned(),
            labels: Some(vec![self.run_label.clone()]),
            category: None,
            validation_criteria: None,
            implementation_domain: None,
        }
    }

    async fn create(&self, task: &NewTask, extras: Extras) -> Result<Uuid, WriteError> {
        let extras = Extras {
            created_in_session_id: self.session.map(|session| session.to_string()),
            ..extras
        };
        let created = create_in(self.tx, task, &checked(task)?, &extras).await?;
        Uuid::parse_str(&created.id)
            .map_err(|_| WriteError::Invalid("a created task has no UUID".to_owned()))
    }

    async fn copy_branch(&self, task: Uuid) -> Result<(), WriteError> {
        match &self.target_branch {
            Some(branch) => set_artifact(self.tx, task, "target_branch", json!(branch)).await,
            None => Ok(()),
        }
    }

    /// The fields a spec entry gives its leaf, new or reused.
    fn leaf(&self, item: &Value, parent: Uuid) -> (NewTask, Extras) {
        let description = format!(
            "{}{}",
            self.plan_block,
            text(item, "description").unwrap_or_default()
        );
        let mut labels = texts(item, "labels");
        if let Some(group) = text(item, "execution_group") {
            labels.push(format!("parallel:{group}"));
        }
        labels.push(self.run_label.clone());
        let base = self.task(owned(item, "title").unwrap_or_default(), parent);
        let task = NewTask {
            description: Some(description).filter(|description| !description.is_empty()),
            priority: item.get("priority").and_then(Value::as_i64).unwrap_or(2),
            task_type: owned(item, "task_type").unwrap_or(base.task_type),
            labels: Some(labels),
            category: owned(item, "category"),
            validation_criteria: owned(item, "validation"),
            implementation_domain: owned(item, "implementation_domain"),
            ..base
        };
        let extras = Extras {
            assigned_agent: owned(item, "assigned_agent"),
            additional_skills: item
                .get("additional_skills")
                .filter(|skills| skills.is_array())
                .map(|_| texts(item, "additional_skills")),
            ..Extras::default()
        };
        (task, extras)
    }

    async fn create_leaf(&self, item: &Value, parent: Uuid) -> Result<Uuid, WriteError> {
        let (task, extras) = self.leaf(item, parent);
        let id = self.create(&task, extras).await?;
        self.copy_branch(id).await?;
        self.declare_files(item, id).await?;
        Ok(id)
    }

    /// Rewrites an open, unclaimed leaf from the amended section.
    async fn update_leaf(&self, item: &Value, id: Uuid, parent: Uuid) -> Result<(), WriteError> {
        let (mut task, extras) = self.leaf(item, parent);
        // An update trims the criteria; a create stores them as given.
        task.validation_criteria = task
            .validation_criteria
            .map(|criteria| criteria.trim().to_owned());
        let row = self
            .tx
            .query_one("SELECT labels::jsonb FROM tasks WHERE id = $1", &[&id])
            .await?;
        let review = json!(SECURITY_REVIEW);
        let reviewed = column::<Option<Value>>(&row, 0)?
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|labels| labels.contains(&review));
        if let Some(labels) = &mut task.labels
            && reviewed
            && !labels.iter().any(|label| label == SECURITY_REVIEW)
        {
            labels.push(SECURITY_REVIEW.to_owned());
        }
        rewrite_in(self.tx, &id.to_string(), &task, &checked(&task)?, &extras).await?;
        self.declare_files(item, id).await
    }

    async fn declare_files(&self, item: &Value, task: Uuid) -> Result<(), WriteError> {
        let files = texts(item, "affected_files");
        if !files.is_empty() {
            set_source_files_in(self.tx, &task.to_string(), &files, FILE_SOURCE).await?;
        }
        Ok(())
    }

    /// Resolves a plan-declared `#N`.
    async fn declared(&self, reference: &str) -> Result<Uuid, WriteError> {
        let missing = || {
            WriteError::Invalid(format!(
                "plan declares task {reference}, which does not exist in this project"
            ))
        };
        let seq: i32 = reference
            .strip_prefix('#')
            .unwrap_or(reference)
            .parse()
            .map_err(|_| missing())?;
        let row = self
            .tx
            .query_opt(
                "SELECT id FROM tasks WHERE project_id = $1 AND seq_num = $2",
                &[&self.project, &seq],
            )
            .await?
            .ok_or_else(missing)?;
        column(&row, 0)
    }

    /// Adds a `blocks` edge. As in Python, an edge that would close a cycle is left out.
    async fn block(&self, task: Uuid, on: Uuid) -> Result<(), WriteError> {
        let (task, on) = (task.to_string(), on.to_string());
        match add_in(self.tx, &task, &on, DependencyType::Blocks).await {
            Ok(_) | Err(WriteError::Cycle { .. } | WriteError::SelfDependency) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// The parent's integration branch, else its target branch.
async fn target_branch(tx: &Transaction<'_>, parent: Uuid) -> Result<Option<String>, WriteError> {
    let row = tx
        .query_opt(
            "SELECT COALESCE(NULLIF(integration_branch, ''), NULLIF(target_branch, ''))
             FROM task_artifacts WHERE task_id = $1",
            &[&parent],
        )
        .await?;
    row.map_or(Ok(None), |row| column(&row, 0))
}

/// Locks the declared roots that the walk from the parent to its ancestors does not reach.
async fn lock_roots(
    tx: &Transaction<'_>,
    parent: Uuid,
    roots: &BTreeMap<String, Uuid>,
) -> Result<(), WriteError> {
    if roots.is_empty() {
        return Ok(());
    }
    let row = tx
        .query_one(
            "WITH RECURSIVE up(id, parent_task_id, path) AS (
                 SELECT id, parent_task_id, ARRAY[id] FROM tasks WHERE id = $1
                 UNION ALL
                 SELECT t.id, t.parent_task_id, up.path || t.id
                 FROM up JOIN tasks t ON t.id = up.parent_task_id
                 WHERE NOT t.id = ANY(up.path)
             )
             SELECT array_agg(id) FROM up",
            &[&parent],
        )
        .await?;
    let chain: Vec<Uuid> = column::<Option<Vec<Uuid>>>(&row, 0)?.unwrap_or_default();
    let outside: BTreeSet<Uuid> = roots
        .values()
        .filter(|root| !chain.contains(root))
        .copied()
        .collect();
    for root in outside {
        lock_row(tx, root).await?;
    }
    Ok(())
}

/// The run and its compiled spec, checked before any lock is taken. Neither the spec nor the parent
/// can change afterwards: a spec is stored once, by a `running` run, and a run that has one never
/// runs again.
async fn load(pool: &Pool, run_id: Uuid) -> Result<(ExpansionRun, Value, Uuid), WriteError> {
    let (run, spec, project) = pool
        .transaction(None, async |tx| {
            let run = expansion_runs::get(tx, run_id)
                .await?
                .ok_or_else(|| WriteError::Invalid(format!("Expansion run {run_id} not found")))?;
            let spec = run
                .compiled_spec
                .clone()
                .filter(expansion_runs::json_truthy)
                .ok_or_else(|| {
                    WriteError::Invalid(format!("Expansion run {run_id} has no compiled spec"))
                })?;
            let project = project_of(tx, run.parent_task_id).await?;
            Ok::<_, WriteError>((run, spec, project))
        })
        .await?;
    let validation = validate_compiled_spec(&spec);
    if validation["valid"] != json!(true) {
        return Err(WriteError::Invalid(format!(
            "Cannot apply invalid compiled spec: {}",
            texts(&validation, "errors").join("; ")
        )));
    }
    Ok((run, spec, project))
}

/// Applies the compiled spec of `run_id` to the task tree in one fenced transaction.
pub async fn apply_run(
    pool: &Pool,
    run_id: Uuid,
    session_id: Option<Uuid>,
) -> Result<ExpansionRun, WriteError> {
    let (run, spec, project) = load(pool, run_id).await?;
    let project_key = project.to_string();
    let (applied, reopened) = pool
        .fenced_transaction(Some(&TaskSeqAllocation(&project_key)), async |tx| {
            apply_in(tx, &run, &spec, project, session_id).await
        })
        .await?;
    for task in reopened {
        withdraw_memory_reviews(pool, &task.to_string()).await;
    }
    Ok(applied)
}

/// The apply itself. Also returns the tasks it reopened, whose memory reviews are withdrawn after
/// the commit.
///
/// Row locks go leaves, holders, phase epics, declared roots, parent, ancestors: the order a close
/// takes them in.
async fn apply_in(
    tx: &Transaction<'_>,
    run: &ExpansionRun,
    spec: &Value,
    project: Uuid,
    session: Option<Uuid>,
) -> Result<(ExpansionRun, Vec<Uuid>), WriteError> {
    let parent = run.parent_task_id;
    tx.acquire_lock(&ExpansionApply(parent)).await?;
    let (phases, tasks) = (items(spec, "phases"), items(spec, "tasks"));
    let multi_phase = phases.len() > 1;

    let prior = output::blocking_output(tx, parent).await?;
    let mut plan = match &prior {
        Some(prior) => Some(
            Reconciliation::prepare(tx, prior, spec)
                .await?
                .ok_or_else(|| WriteError::Invalid(OUTPUT_EXISTS.to_owned()))?,
        ),
        None => None,
    };

    let mut adopted = HashMap::new();
    let mut prior_holders = BTreeMap::new();
    let mut reused_phases = HashMap::new();
    if let (Some(plan), Some(prior)) = (&mut plan, &prior) {
        lock_existing(tx, &plan.prior_leaves(tasks)).await?;
        for item in tasks {
            if let (Some(id), Some(leaf)) = (text(item, "id"), plan.adopt(tx, item).await?) {
                adopted.insert(id, leaf);
            }
        }
        prior_holders = holders(prior);
        for holder in prior_holders.values().copied().collect::<BTreeSet<_>>() {
            lock_row(tx, holder).await?;
        }
        for phase in phases {
            let id = text(phase, "id").unwrap_or_default();
            let Some(epic) = reusable_phase(tx, prior, id).await? else {
                continue;
            };
            if epic != parent {
                lock_row(tx, epic).await?;
            }
            reused_phases.insert(id, epic);
        }
    }

    let apply = Apply {
        tx,
        project,
        parent,
        session,
        run_label: format!("expansion-run:{}", run.id),
        plan_block: run
            .plan_file
            .as_deref()
            .filter(|plan| !plan.is_empty())
            .map(|plan| {
                format!(
                    "> **Plan reference:** `{plan}`\n> Your task description below is \
                     authoritative; the plan is supporting context only.\n\n"
                )
            })
            .unwrap_or_default(),
        target_branch: target_branch(tx, parent).await?,
    };
    // A single-phase plan creates no phase epic, so its declared root is unused.
    let mut roots = BTreeMap::new();
    if multi_phase {
        for reference in phases
            .iter()
            .filter_map(|phase| text(phase, "root_task_ref"))
        {
            if !roots.contains_key(reference) {
                roots.insert(reference.to_owned(), apply.declared(reference).await?);
            }
        }
    }
    lock_roots(tx, parent, &roots).await?;
    lock_row(tx, parent).await?;
    let closed_ancestors = lock_closed_ancestors(tx, &parent.to_string()).await?;

    // Decided under the run row's lock, before the first task write.
    if expansion_runs::mark_applying(tx, run.id).await?.is_none() {
        let row = tx
            .query_opt(
                "SELECT status FROM expansion_runs WHERE id = $1",
                &[&run.id],
            )
            .await?
            .ok_or_else(|| WriteError::Invalid(format!("Expansion run {} not found", run.id)))?;
        return Err(WriteError::Invalid(format!(
            "Expansion run {} is {}, not compiled",
            run.id,
            column::<String>(&row, 0)?
        )));
    }
    expansion_runs::append_log(tx, run.id, "info", "Applying compiled expansion", json!({}))
        .await?;

    // New children need an open parent: an apply to a task that closed with its last child resumes
    // the work.
    let mut reopened = Vec::new();
    if clear_closure(tx, parent).await? {
        reopened.push(parent);
    }
    for ancestor in closed_ancestors {
        clear_closure(tx, ancestor).await?;
    }

    let mut phase_parents = BTreeMap::new();
    for phase in phases {
        let id = text(phase, "id").unwrap_or_default();
        let epic = if !multi_phase {
            parent
        } else if let Some(epic) = reused_phases.get(id) {
            *epic
        } else {
            let root = text(phase, "root_task_ref").and_then(|reference| roots.get(reference));
            let title = owned(phase, "title").unwrap_or_default();
            let task = NewTask {
                task_type: "epic".to_owned(),
                category: Some("planning".to_owned()),
                validation_criteria: Some(EPIC_CRITERIA.to_owned()),
                description: owned(phase, "summary"),
                ..apply.task(title, root.copied().unwrap_or(parent))
            };
            let epic = apply.create(&task, Extras::default()).await?;
            apply.copy_branch(epic).await?;
            epic
        };
        phase_parents.insert(id, epic);
    }

    let mut leaves = HashMap::new();
    let mut leaf_order = Vec::new();
    let mut phase_children: HashMap<&str, Vec<Uuid>> = HashMap::new();
    let mut protected = HashSet::new();
    for phase in phases {
        let phase_id = text(phase, "id").unwrap_or_default();
        let epic = phase_parents[phase_id];
        for item in tasks {
            if text(item, "phase_id").unwrap_or_default() != phase_id {
                continue;
            }
            let id = text(item, "id").unwrap_or_default();
            let fate = adopted.get(id).copied();
            if plan.is_some()
                && !matches!(fate, Some(Adopted::Protected(_)))
                && clear_closure(tx, epic).await?
            {
                reopened.push(epic);
            }
            let (leaf, list) = match fate {
                Some(Adopted::Protected(leaf)) => {
                    protected.insert(leaf);
                    (leaf, None)
                }
                Some(Adopted::Update(leaf)) => {
                    apply.update_leaf(item, leaf, epic).await?;
                    (leaf, Some("reused"))
                }
                None => (apply.create_leaf(item, epic).await?, Some("created")),
            };
            if let (Some(plan), Some(list)) = (&mut plan, list) {
                plan.record_leaf(list, item, leaf);
            }
            leaves.insert(id, leaf);
            leaf_order.push(leaf);
            phase_children.entry(phase_id).or_default().push(leaf);
        }
    }

    tx.acquire_lock(&TaskDependencyMutation).await?;
    let mut blockers: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in items(spec, "dependencies") {
        if let (Some(task), Some(on)) = (text(edge, "task_id"), text(edge, "depends_on")) {
            blockers.entry(task).or_default().push(on);
        }
    }
    for item in tasks {
        let id = text(item, "id").unwrap_or_default();
        let leaf = leaves[id];
        let on = blockers.get(id).into_iter().flatten();
        for blocker in on.filter_map(|blocker| leaves.get(blocker)) {
            match &mut plan {
                Some(plan) if protected.contains(&leaf) => {
                    plan.record_skipped_edge(item, leaf, *blocker);
                }
                _ => apply.block(leaf, *blocker).await?,
            }
        }
        if protected.contains(&leaf) {
            continue;
        }
        for reference in texts(item, "external_blocked_by") {
            apply.block(leaf, apply.declared(&reference).await?).await?;
        }
    }
    for phase in phases {
        let id = text(phase, "id").unwrap_or_default();
        let epic = phase_parents[id];
        for child in phase_children.get(id).into_iter().flatten() {
            apply.block(epic, *child).await?;
        }
        if multi_phase {
            apply.block(parent, epic).await?;
            if let Some(root) =
                text(phase, "root_task_ref").and_then(|reference| roots.get(reference))
            {
                apply.block(*root, epic).await?;
            }
        }
    }

    let deferral_tasks = deferrals::create(&apply, spec, &leaves, &prior_holders).await?;

    let mut seen = HashSet::new();
    let created: Vec<Uuid> = phases
        .iter()
        .map(|phase| phase_parents[text(phase, "id").unwrap_or_default()])
        .filter(|epic| *epic != parent)
        .chain(leaf_order)
        .chain(deferral_tasks.values().copied())
        .filter(|id| seen.insert(*id))
        .collect();
    set_artifact(tx, parent, "expansion_run_id", json!(run.id)).await?;
    let task_id_map: Map<String, Value> = leaves
        .iter()
        .map(|(id, leaf)| ((*id).to_owned(), json!(leaf)))
        .collect();
    let mut checkpoints = json!({
        "phase_parent_map": phase_parents,
        "deferral_task_map": deferral_tasks,
        "apply_validation": validate_applied_run(tx, project, spec, &task_id_map).await?,
    });
    if let Some(plan) = &plan {
        checkpoints["reconciliation"] = plan.checkpoint();
    }
    let created_count = created.len();
    expansion_runs::save_apply_result(
        tx,
        run.id,
        &Value::Object(task_id_map),
        &json!(created),
        &checkpoints,
    )
    .await?
    .ok_or_else(|| {
        WriteError::Invalid(format!("Expansion run {} disappeared after apply", run.id))
    })?;
    expansion_runs::append_log(
        tx,
        run.id,
        "info",
        "Expansion apply completed",
        json!({"created_count": created_count, "multi_phase": multi_phase}),
    )
    .await?;
    let applied = expansion_runs::get(tx, run.id).await?.ok_or_else(|| {
        WriteError::Invalid(format!("Expansion run {} disappeared after apply", run.id))
    })?;
    Ok((applied, reopened))
}

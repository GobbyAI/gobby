//! Task update with its post-commit closure intent and the MCP caller's mutation policy
//! (src/gobby/storage/tasks/_update_facade.py:26-137, src/gobby/storage/tasks/_updates.py:32-386,
//! src/gobby/mcp_proxy/tools/tasks/_crud.py:494-603).

use std::collections::HashSet;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_templates::{FencedReadError, read_enabled_agent_definition_fenced};
use serde_json::{Value, json};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::annotations::replace_declared_in;
use super::claims::session_role;
use super::claims::{ClaimedTransition, require_claim_authority_locked};
use super::create::{
    TaskRowLock, task_rows_by_depth, validate_category, validate_domain, validate_task_type,
};
use super::crud::WriteWithCloseError;
use super::labels::{LabelActor, LabelRefusal, storage_rule, stored_labels, tool_rule};
use super::{WriteError, column, retry_task_graph};
use crate::close::{VacatedClose, close_vacated_parent};
use crate::closure::ClosureEvaluator;
use crate::targets::{TargetCheck, checkout, missing};

/// `MAX_TASK_HIERARCHY_DEPTH` (src/gobby/storage/tasks/_path_cache.py:14).
const MAX_DEPTH: i32 = 100;
const HIERARCHY_CHANGED: &str = "The task hierarchy changed during the update. Retry the update.";

/// The system definition an unseated operator terminal runs (`is_operator_session`).
pub(super) const OPERATOR_DEFINITION: &str = "default";

/// A typed partial update. `None` leaves a column alone; `Some(None)` writes NULL where
/// the column allows it. Wire presence is the shared S10 rule's and is decided before this
/// type is built.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub parent_task_id: Option<Option<String>>,
    pub priority: Option<Option<i64>>,
    /// Stripped before it is written (`_updates.py:161-167`).
    pub validation_criteria: Option<Option<String>>,
    pub category: Option<Option<String>>,
    /// `Some(None)` is refused: `task_type is required`.
    pub task_type: Option<Option<String>>,
    pub implementation_domain: Option<Option<String>>,
    pub start_date: Option<String>,
    pub due_date: Option<String>,
    pub assigned_agent: Option<String>,
    pub additional_skills: Option<Vec<String>>,
    /// Allowed on an escalated task only; its escalation time is kept.
    pub escalation_reason: Option<String>,
    /// The replacement declared file scope (`replace_declared_files`); empty clears it.
    pub affected_files: Option<Vec<String>>,
    /// The replacement labels; empty clears them. Removing `security-review` passes storage's
    /// removal rule ([`UpdateCheck::label_actor`]).
    pub labels: Option<Vec<String>>,
}

/// A committed update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Updated {
    pub task_id: String,
    /// The parent an open task left by moving to a different parent. The caller
    /// hands it to the closure walk after this commit; a closed task never
    /// yields one.
    pub closure_intent: Option<String>,
    /// The checked targets absent from the checkout, sorted; empty without a target check.
    pub targets_not_found: Vec<String>,
}

/// The caller's checks. The MCP mutation policy (`task_mutation_error`) judges `session`; HTTP
/// PATCH and a call with no caller session run no policy, as in Python.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateCheck {
    /// The calling session: the task and a new parent pass its mutation policy.
    pub session: Option<Uuid>,
    /// Python's refusal for a `parent_task_id` reference that resolved to no task, answered
    /// after the task's own policy and escalation checks, where `_crud.py` answers it.
    pub parent_refusal: Option<String>,
    /// The one project a confined HTTP caller reaches. A new parent outside it is neither
    /// locked nor read, and is refused as a parent that does not exist.
    pub confined_project: Option<String>,
    /// The MCP call's declared targets, judged after the parent checks, where `_crud.py:597-609`
    /// judges them.
    pub targets: Option<TargetCheck>,
    /// The MCP tool's label rules, run on this machine: with labels in the patch, the caller's
    /// claim authority and the live-session and security-review rules, after the parent checks
    /// and before the targets (`_crud.py:566-588`). HTTP PATCH runs neither, as in Python.
    pub label_tool: Option<Uuid>,
    /// The verified caller's own project, in which the label tool's claim authority judges the
    /// caller's claim grant; the task's project when the call has none.
    pub caller_project: Option<Uuid>,
    /// Who storage's security-review removal rule judges; [`LabelActor::Session`] of
    /// [`Self::session`] when none is given.
    pub label_actor: Option<LabelActor>,
}

/// Update the task, then evaluate the former parent when an open task moves out.
/// A walk failure leaves the update committed.
pub async fn update_task_with_close(
    pool: &Pool,
    task_id: &str,
    patch: &TaskPatch,
    evaluator: &dyn ClosureEvaluator,
) -> Result<Updated, WriteWithCloseError> {
    let check = UpdateCheck::default();
    let (updated, _) = update_checked_with_close(pool, task_id, patch, &check, evaluator).await?;
    Ok(updated)
}

/// [`update_task_with_close`] with the caller's checks applied inside the transaction, and what
/// the walk closed for the caller's plan archive.
pub async fn update_checked_with_close(
    pool: &Pool,
    task_id: &str,
    patch: &TaskPatch,
    check: &UpdateCheck,
    evaluator: &dyn ClosureEvaluator,
) -> Result<(Updated, Option<VacatedClose>), WriteWithCloseError> {
    let updated = update_checked(pool, task_id, patch, check)
        .await
        .map_err(WriteWithCloseError::Write)?;
    let vacated = match &updated.closure_intent {
        Some(parent_id) => close_vacated_parent(pool, parent_id, evaluator)
            .await
            .map_err(WriteWithCloseError::AfterCommit)?,
        None => None,
    };
    Ok((updated, vacated))
}

/// Apply `patch` to `task_id` in one fenced transaction, recomputing descendant
/// paths on a parent change.
pub async fn update_task(
    pool: &Pool,
    task_id: &str,
    patch: &TaskPatch,
) -> Result<Updated, WriteError> {
    update_checked(pool, task_id, patch, &UpdateCheck::default()).await
}

/// [`update_task`] under `check`. The task and a new parent are locked first, in id order, so
/// two sessions moving tasks under each other queue on one row and the second sees the first
/// move; every check then reads the locked rows.
pub async fn update_checked(
    pool: &Pool,
    task_id: &str,
    patch: &TaskPatch,
    check: &UpdateCheck,
) -> Result<Updated, WriteError> {
    retry_task_graph(
        pool,
        || update_attempt(pool, task_id, patch, check),
        |error| matches!(error, WriteError::Invalid(message) if message == HIERARCHY_CHANGED),
    )
    .await
}

async fn update_attempt(
    pool: &Pool,
    task_id: &str,
    patch: &TaskPatch,
    check: &UpdateCheck,
) -> Result<Updated, WriteError> {
    // HTTP passes the body's parent through unresolved; MCP passes a stored id.
    let given = patch.parent_task_id.clone().flatten();
    pool.transaction(None, async |tx| {
        // Labels run the claim authority check, whose transition lock comes before every other.
        if patch.labels.is_some() {
            tx.acquire_lock(&ClaimedTransition).await?;
        }
        let new_parent = match given.as_deref() {
            Some(given) => typed_parent(tx, given).await?,
            None => None,
        };
        let project = check.confined_project.as_deref();
        if patch.parent_task_id.is_some() {
            let before = move_rows(tx, task_id, new_parent.as_deref(), project).await?;
            let target = uuid(task_id)?;
            if !before.iter().any(|row| row.id == target) {
                return Err(WriteError::NotFound(task_id.to_owned()));
            }
            let ids: Vec<_> = before.iter().map(|row| row.id.to_string()).collect();
            let locked = task_rows_by_depth(tx, &ids, None, TaskRowLock::Update).await?;
            // A child inserted while a row lock was pending needs a fresh depth-ordered pass.
            if locked.len() != ids.len()
                || move_rows(tx, task_id, new_parent.as_deref(), project).await? != before
                || task_rows_by_depth(tx, &ids, None, TaskRowLock::Read).await? != locked
            {
                return Err(WriteError::Invalid(HIERARCHY_CHANGED.to_owned()));
            }
        } else if task_rows_by_depth(tx, &[task_id.to_owned()], project, TaskRowLock::Update)
            .await?
            .is_empty()
        {
            return Err(WriteError::NotFound(task_id.to_owned()));
        }
        let origin = tx
            .query_opt(
                "SELECT parent_task_id::text, closed_at IS NOT NULL, COALESCE(is_escalated, FALSE),
                        claimed_by_session_id::text, project_id::text, labels, seq_num
                 FROM tasks WHERE id = $1::text::uuid
                   AND ($2::text IS NULL OR project_id = $2::text::uuid)",
                &[&task_id, &check.confined_project],
            )
            .await?
            .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))?;
        let moved_from: Option<String> = column(&origin, 0)?;
        let closed: bool = column(&origin, 1)?;
        let escalated: bool = column(&origin, 2)?;
        let holder: Option<String> = column(&origin, 3)?;
        let project: String = column(&origin, 4)?;
        let previous_labels = stored_labels(column(&origin, 5)?);
        let seq: Option<i32> = column(&origin, 6)?;
        // _crud.py:524-556: the task's policy, the escalation rule, the parent reference, then
        // the new parent's policy.
        if let Some(session) = check.session {
            mutation_policy(tx, session, task_id).await?;
        }
        if patch.escalation_reason.is_some() && !escalated {
            return Err(WriteError::Invalid(
                "Cannot update escalation_reason for a task that is not escalated.".to_owned(),
            ));
        }
        if let Some(refusal) = &check.parent_refusal {
            return Err(WriteError::Invalid(refusal.clone()));
        }
        if let (Some(session), Some(parent)) = (check.session, new_parent.as_deref())
            && parent_exists(tx, parent).await?
        {
            mutation_policy(tx, session, parent).await?;
        }
        if let (Some(labels), Some(current_machine)) = (&patch.labels, check.label_tool) {
            let task_ref = seq.map_or_else(|| task_id.to_owned(), |seq| format!("#{seq}"));
            // The claim grant is judged in the caller's own project, as Python's
            // `is_operator_coordinator` judges it; the task's stands in only without one.
            let project = match check.caller_project {
                Some(project) => project,
                None => uuid(&project)?,
            };
            let task = uuid(task_id)?;
            require_claim_authority_locked(tx, project, task, check.session, current_machine)
                .await?
                .map_err(|refusal| WriteError::Label(LabelRefusal::claim(refusal, task_ref)))?;
            if let Some(refusal) = tool_rule(tx, check.session, &previous_labels, labels).await? {
                return Err(WriteError::Label(refusal));
            }
        }
        // _crud.py:597-609: the declared targets, judged in the checkout of the locked task's
        // claim holder, else of the caller, read only now that the task's own checks passed.
        let targets_not_found = match &check.targets {
            None => Vec::new(),
            Some(TargetCheck {
                targets,
                current_machine,
            }) => {
                let session = holder.or_else(|| check.session.map(|id| id.to_string()));
                match checkout(tx, &project, session.as_deref(), *current_machine).await? {
                    Ok(root) => missing(&root, targets),
                    Err(refusal) => return Err(WriteError::Checkout(refusal)),
                }
            }
        };
        // _updates.py:122-196 and :263: the fields, the label removal rule, then the parent,
        // then the write.
        let fields = validated(patch)?;
        if let Some(labels) = &patch.labels {
            let actor = check
                .label_actor
                .unwrap_or(LabelActor::Session(check.session));
            if let Some(message) =
                storage_rule(tx, uuid(&project)?, actor, &previous_labels, labels).await?
            {
                return Err(WriteError::Label(LabelRefusal::Storage(message)));
            }
        }
        // A parent that is no UUID fails its cast here, where Python's storage read fails it.
        if let (Some(given), None) = (given.as_deref(), new_parent.as_deref()) {
            tx.query_one("SELECT $1::text::uuid", &[&given]).await?;
        }
        if let (Some(project), Some(given), Some(parent)) = (
            &check.confined_project,
            given.as_deref(),
            new_parent.as_deref(),
        ) && !in_project(tx, parent, project).await?
        {
            return Err(WriteError::Invalid(format!("Task {given} not found")));
        }
        if let (Some(given), Some(parent)) = (given.as_deref(), new_parent.as_deref()) {
            validate_parent(tx, task_id, parent, given).await?;
        }
        // The parent column takes the converted id, or NULL when the patch clears it.
        let parent_column = patch.parent_task_id.as_ref().map(|_| new_parent.as_deref());
        let written = write_columns(tx, task_id, patch, parent_column, &fields).await?;
        if let Some(labels) = &patch.labels {
            let labels = json!(labels).to_string();
            tx.execute(
                "UPDATE tasks SET labels = $2::text::jsonb, updated_at = now()
                 WHERE id = $1::text::uuid",
                &[&task_id, &labels],
            )
            .await?;
        }
        if let Some(files) = &patch.affected_files {
            replace_declared_in(tx, task_id, files).await?;
        }
        let mut closure_intent = None;
        if let Some(parent) = written
            && patch.parent_task_id.is_some()
        {
            update_descendant_paths(tx, task_id).await?;
            // _update_facade.py:104-112: only an open origin that changed parent vacates one.
            if !closed && moved_from != parent {
                closure_intent = moved_from;
            }
        }
        Ok(Updated {
            task_id: task_id.to_owned(),
            closure_intent,
            targets_not_found,
        })
    })
    .await
}

#[derive(PartialEq)]
struct MoveRow {
    id: Uuid,
    parent: Option<Uuid>,
    path: Option<String>,
}

async fn move_rows(
    tx: &Transaction<'_>,
    task: &str,
    parent: Option<&str>,
    project: Option<&str>,
) -> Result<Vec<MoveRow>, WriteError> {
    tx.query(
        "WITH RECURSIVE subtree(id) AS (
             SELECT id FROM tasks WHERE id = $1::text::uuid
               AND ($3::text IS NULL OR project_id = $3::text::uuid)
             UNION
             SELECT child.id FROM tasks child JOIN subtree ON child.parent_task_id = subtree.id
         )
         SELECT id, parent_task_id, path_cache FROM tasks
         WHERE id IN (SELECT id FROM subtree)
            OR (id = $2::text::uuid AND ($3::text IS NULL OR project_id = $3::text::uuid))
         ORDER BY id",
        &[&task, &parent, &project],
    )
    .await?
    .iter()
    .map(|row| {
        Ok(MoveRow {
            id: column(row, 0)?,
            parent: column(row, 1)?,
            path: column(row, 2)?,
        })
    })
    .collect()
}

fn uuid(text: &str) -> Result<Uuid, WriteError> {
    Uuid::parse_str(text).map_err(|error| WriteError::Invalid(error.to_string()))
}

/// The parent named by `given`, converted once by PostgreSQL: its canonical text when `given` is
/// a UUID in any spelling PostgreSQL accepts, else `None`. The probe comes first so a bad spelling
/// fails nothing here; a single `CASE` would not do, because the planner folds the cast of a bound
/// value before the guard runs.
async fn typed_parent(tx: &Transaction<'_>, given: &str) -> Result<Option<String>, WriteError> {
    let valid: bool = column(
        &tx.query_one("SELECT pg_input_is_valid($1, 'uuid')", &[&given])
            .await?,
        0,
    )?;
    if !valid {
        return Ok(None);
    }
    let row = tx
        .query_one("SELECT $1::text::uuid::text", &[&given])
        .await?;
    Ok(Some(column(&row, 0)?))
}

async fn in_project(tx: &Transaction<'_>, task: &str, project: &str) -> Result<bool, WriteError> {
    Ok(tx
        .query_opt(
            "SELECT 1 FROM tasks WHERE id = $1::text::uuid AND project_id = $2::text::uuid",
            &[&task, &project],
        )
        .await?
        .is_some())
}

async fn parent_exists(tx: &Transaction<'_>, parent: &str) -> Result<bool, WriteError> {
    Ok(tx
        .query_opt("SELECT 1 FROM tasks WHERE id = $1::text::uuid", &[&parent])
        .await?
        .is_some())
}

/// A patch's validated enum fields.
pub(crate) struct Fields {
    task_type: Option<String>,
    category: Option<Option<String>>,
    domain: Option<Option<String>>,
}

/// Validate `patch`'s enum fields in `_updates.py`'s order (task type, category, domain), each
/// refusal Python's `ValueError` text.
pub(crate) fn validated(patch: &TaskPatch) -> Result<Fields, WriteError> {
    let task_type = match &patch.task_type {
        None => None,
        Some(None) => return Err(WriteError::Invalid("task_type is required".to_owned())),
        Some(Some(task_type)) => Some(validate_task_type(task_type)?),
    };
    Ok(Fields {
        task_type,
        category: normalized(&patch.category, validate_category)?,
        domain: normalized(&patch.implementation_domain, validate_domain)?,
    })
}

/// The column writes of `patch` (`_updates.py:75-285`). `None` when no column changes, which
/// writes nothing, `updated_at` included; otherwise the task's parent after the write. `parent` is
/// the converted parent column value, standing in for the patch's raw one.
async fn write_columns(
    tx: &Transaction<'_>,
    task_id: &str,
    patch: &TaskPatch,
    parent: Option<Option<&str>>,
    fields: &Fields,
) -> Result<Option<Option<String>>, WriteError> {
    let Fields {
        task_type,
        category,
        domain,
    } = fields;
    let criteria = patch
        .validation_criteria
        .as_ref()
        .map(|criteria| criteria.as_deref().map(str::trim));
    let skills: Option<Value> = patch.additional_skills.as_ref().map(|skills| json!(skills));

    let mut sets: Vec<String> = Vec::new();
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&task_id];
    macro_rules! assign {
        ($column:literal, $cast:literal, $value:expr) => {
            if let Some(value) = $value {
                params.push(value);
                sets.push(format!(concat!($column, " = ${}", $cast), params.len()));
            }
        };
    }
    assign!("title", "", &patch.title);
    assign!("description", "", &patch.description);
    assign!("priority", "::bigint", &patch.priority);
    assign!("validation_criteria", "", &criteria);
    assign!("parent_task_id", "::text::uuid", &parent);
    assign!("category", "", category);
    assign!("task_type", "", task_type);
    assign!("start_date", "::text::date", &patch.start_date);
    assign!("due_date", "::text::date", &patch.due_date);
    assign!("assigned_agent", "", &patch.assigned_agent);
    assign!("implementation_domain", "", domain);
    assign!("additional_skills", "::jsonb", &skills);
    assign!("escalation_reason", "", &patch.escalation_reason);
    if sets.is_empty() {
        return Ok(None);
    }
    let row = tx
        .query_one(
            &format!(
                "UPDATE tasks SET {}, updated_at = now() WHERE id = $1::text::uuid
                 RETURNING parent_task_id::text",
                sets.join(", ")
            ),
            &params,
        )
        .await?;
    Ok(Some(column(&row, 0)?))
}

/// A nullable enum field, validated when it names a value.
fn normalized(
    value: &Option<Option<String>>,
    validate: fn(&str) -> Result<String, WriteError>,
) -> Result<Option<Option<String>>, WriteError> {
    value
        .as_ref()
        .map(|value| value.as_deref().map(validate).transpose())
        .transpose()
}

/// `task_mutation_error` (src/gobby/mcp_proxy/tools/tasks/_authorization.py:132-155) for the
/// calling `session` on `task_id`, read inside the update transaction. A definition read that
/// meets a write in flight fails closed.
async fn mutation_policy(
    tx: &Transaction<'_>,
    session: Uuid,
    task_id: &str,
) -> Result<(), WriteError> {
    let Some(row) = tx
        .query_opt(
            "SELECT project_id, machine_id::text, agent_run_id::text, COALESCE(agent_depth, 0)
             FROM sessions WHERE id = $1 FOR SHARE",
            &[&session],
        )
        .await?
    else {
        return Err(WriteError::Invalid(
            "Task mutation requires an active session.".to_owned(),
        ));
    };
    let project: Option<Uuid> = column(&row, 0)?;
    let machine: Option<String> = column(&row, 1)?;
    let run: Option<String> = column(&row, 2)?;
    let depth: i32 = column(&row, 3)?;
    let role = session_role(tx, session)
        .await
        .map_err(|_| WriteError::DefinitionUnavailable)?
        .filter(|role| !role.is_empty());
    // is_operator_session: an unspawned, unseated terminal answers to no definition.
    if run.as_deref().is_none_or(str::is_empty)
        && depth == 0
        && role
            .as_deref()
            .is_none_or(|role| role == OPERATOR_DEFINITION)
    {
        return Ok(());
    }
    let definition = match (role.as_deref(), project) {
        (Some(role), Some(project)) => {
            match read_enabled_agent_definition_fenced(tx, role, Some(project)).await {
                Ok(definition) => definition,
                Err(FencedReadError::Invalid) => None,
                Err(_) => return Err(WriteError::DefinitionUnavailable),
            }
        }
        _ => None,
    };
    let Some(definition) = definition else {
        return Err(WriteError::Invalid(
            "Task mutation requires an enabled, valid active definition.".to_owned(),
        ));
    };
    if definition.body.normalized()["respect_task_protections"] != true {
        return Ok(());
    }
    let machine = machine.unwrap_or_default();
    match crate::policy::refusal_in(tx, task_id, &session.to_string(), &machine).await? {
        Some(refusal) => Err(WriteError::Protection(refusal)),
        None => Ok(()),
    }
}

/// `_validate_parent_task_id_update` (src/gobby/storage/tasks/_updates.py:32-72). `task_id` is a
/// stored id's text and `parent` the database's canonical text of the new parent, so the self and
/// descendant checks compare database identities. Refusals name the parent as `given`.
async fn validate_parent(
    tx: &Transaction<'_>,
    task_id: &str,
    parent: &str,
    given: &str,
) -> Result<(), WriteError> {
    if parent == task_id {
        return Err(WriteError::Invalid(
            "Cannot set a task as its own parent".to_owned(),
        ));
    }
    let row = tx
        .query_opt(
            "SELECT seq_num, closed_at IS NOT NULL FROM tasks
             WHERE id = $1::text::uuid FOR UPDATE",
            &[&parent],
        )
        .await?
        .ok_or_else(|| WriteError::Invalid(format!("Task {given} not found")))?;
    if column::<bool>(&row, 1)? {
        let reference = column::<Option<i32>>(&row, 0)?
            .filter(|seq| *seq != 0)
            .map_or_else(|| given.to_owned(), |seq| format!("#{seq}"));
        return Err(WriteError::Invalid(format!(
            "Parent task {reference} is closed. Reopen it, or choose an open parent, before attaching work to it."
        )));
    }
    let mut visited = HashSet::new();
    let mut ancestor = Some(parent.to_owned());
    while let Some(id) = ancestor {
        if id == task_id {
            return Err(WriteError::Invalid(
                "Cannot set a task parent to one of its descendants".to_owned(),
            ));
        }
        if !visited.insert(id.clone()) {
            return Err(WriteError::Invalid(
                "Cannot set task parent because the parent hierarchy has a cycle".to_owned(),
            ));
        }
        let row = tx
            .query_opt(
                "SELECT parent_task_id::text FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
                &[&id],
            )
            .await?
            .ok_or_else(|| WriteError::Invalid(format!("Task {id} not found")))?;
        ancestor = column(&row, 0)?;
    }
    Ok(())
}

/// `compute_path_cache` (src/gobby/storage/tasks/_path_cache.py:17-70): the dotted
/// seq chain from the root, or `None` when any link lacks a seq, is missing, cycles
/// or runs past the depth bound.
async fn path_cache(tx: &Transaction<'_>, task_id: &str) -> Result<Option<String>, WriteError> {
    let mut parts = Vec::new();
    let mut visited = HashSet::new();
    let mut current = Some(task_id.to_owned());
    while let Some(id) = current {
        if parts.len() >= MAX_DEPTH as usize || !visited.insert(id.clone()) {
            return Ok(None);
        }
        let Some(row) = tx
            .query_opt(
                "SELECT seq_num, parent_task_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&id],
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(seq) = column::<Option<i32>>(&row, 0)? else {
            return Ok(None);
        };
        parts.push(seq.to_string());
        current = column(&row, 1)?;
    }
    parts.reverse();
    Ok(Some(parts.join(".")))
}

/// `update_descendant_paths` (src/gobby/storage/tasks/_path_cache.py:93-161).
async fn update_descendant_paths(tx: &Transaction<'_>, task_id: &str) -> Result<(), WriteError> {
    let root = path_cache(tx, task_id).await?;
    let row = tx
        .query_one(
            "WITH RECURSIVE subtree(id, path_cache, depth, traversal_path, cycle) AS (
                 SELECT id, $1::text, 0, ARRAY[id], FALSE
                 FROM tasks WHERE id = $2::text::uuid
                 UNION ALL
                 SELECT child.id,
                        CASE
                            WHEN parent.path_cache IS NULL OR child.seq_num IS NULL THEN NULL
                            ELSE parent.path_cache || '.' || child.seq_num::text
                        END,
                        parent.depth + 1,
                        parent.traversal_path || child.id,
                        child.id = ANY(parent.traversal_path)
                 FROM tasks child
                 JOIN subtree parent ON child.parent_task_id = parent.id
                 WHERE NOT parent.cycle AND parent.depth < $3
             ),
             updated AS (
                 UPDATE tasks SET path_cache = subtree.path_cache, updated_at = now()
                 FROM subtree
                 WHERE tasks.id = subtree.id
                   AND subtree.path_cache IS NOT NULL
                   AND NOT subtree.cycle
                   AND subtree.depth < $3
                 RETURNING tasks.id
             )
             SELECT COALESCE(BOOL_OR(cycle), FALSE), COALESCE(BOOL_OR(depth >= $3), FALSE)
             FROM subtree",
            &[&root, &task_id, &MAX_DEPTH],
        )
        .await?;
    if column::<bool>(&row, 0)? {
        return Err(WriteError::Invalid(format!(
            "Cycle detected while updating descendant paths at task {task_id}"
        )));
    }
    if column::<bool>(&row, 1)? {
        return Err(WriteError::Invalid(format!(
            "Task hierarchy exceeded max depth ({MAX_DEPTH}) while updating descendants of {task_id}"
        )));
    }
    Ok(())
}

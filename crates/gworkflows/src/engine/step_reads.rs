//! The stored state the step tool check is judged on, read in the caller's transaction.

use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use gobby_sessions::model::isoformat;
use gobby_sessions::step_instances::{StoredStepPolicy, step_policy, stored_step_policy};
use gobby_tasks::refs::{ScopedRefResolution, resolve_task_reference_with};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::denial_count::CountedRun;
use super::driver::DriverError;
use super::lifecycle::read_error;
use super::step_tools::{ActiveStep, BoundTask, StepRules, ToolList};

/// A step workflow as the agent definition model normalizes it.
#[derive(Deserialize)]
pub(super) struct Workflow {
    pub(super) variables: Map<String, Value>,
    pub(super) steps: Vec<Step>,
    pub(super) exit_condition: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Step {
    pub(super) name: String,
    pub(super) status_message: Option<String>,
    idle: bool,
    allowed_tools: Tools,
    blocked_tools: Vec<String>,
    allowed_mcp_tools: Tools,
    blocked_mcp_tools: Vec<String>,
    on_mcp_before: Vec<Map<String, Value>>,
    pub(super) on_mcp_success: Vec<Map<String, Value>>,
    pub(super) on_mcp_error: Vec<Map<String, Value>>,
    pub(super) transitions: Vec<Transition>,
}

#[derive(Deserialize)]
pub(super) struct Transition {
    pub(super) to: String,
    pub(super) when: String,
}

#[derive(Deserialize)]
enum All {
    #[serde(rename = "all")]
    All,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Tools {
    All(All),
    Only(Vec<String>),
}

impl From<Tools> for ToolList {
    fn from(tools: Tools) -> Self {
        match tools {
            Tools::All(All::All) => Self::All,
            Tools::Only(names) => Self::Only(names),
        }
    }
}

impl From<Step> for StepRules {
    fn from(step: Step) -> Self {
        Self {
            name: step.name,
            idle: step.idle,
            allowed_tools: step.allowed_tools.into(),
            blocked_tools: step.blocked_tools,
            allowed_mcp_tools: step.allowed_mcp_tools.into(),
            blocked_mcp_tools: step.blocked_mcp_tools,
            on_mcp_before: step.on_mcp_before,
            on_mcp_success: step.on_mcp_success,
            transitions: step.transitions.into_iter().map(|to| to.when).collect(),
        }
    }
}

/// The step the session's enabled instance is on (`enforcement_checks.py:360-376`). `None` when
/// the session has no enabled instance, or its instance is on no step. A stored snapshot that
/// does not validate is `InputUnavailable`, so the caller keeps the seat restricted.
pub async fn active_step(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<ActiveStep>, DriverError> {
    let Some(stored) = stored_step_policy(txn, session_id)
        .await
        .map_err(read_error)?
    else {
        return Ok(None);
    };
    let workflow = workflow(&stored, session_id)?;
    let Some(name) = stored
        .current_step
        .as_deref()
        .filter(|name| !name.is_empty())
    else {
        return Ok(None);
    };
    let rules = workflow
        .steps
        .into_iter()
        .find(|step| step.name == name)
        .map_or_else(|| StepRules::removed(name), StepRules::from);
    Ok(Some(ActiveStep {
        agent_name: stored.agent_name,
        rules,
        variables: workflow.variables,
    }))
}

pub(super) fn workflow(
    stored: &StoredStepPolicy,
    session_id: Uuid,
) -> Result<Workflow, DriverError> {
    let (snapshot, installed) = stored
        .validated_workflows(session_id)
        .ok_or(DriverError::InputUnavailable)?;
    let has_installed = installed.is_some();
    let mut workflow = Workflow::deserialize(installed.unwrap_or(snapshot))
        .map_err(|_| DriverError::InputUnavailable)?;
    // A snapshot's defaults were copied at creation. Only installed defaults are live.
    if !has_installed {
        workflow.variables.clear();
    }
    workflow.variables.extend(stored.variables.clone());
    Ok(workflow)
}

/// Reads the operator's step inspection projection, including a disabled instance's snapshot.
pub async fn inspect_step_instance(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Value, TransactionError> {
    let missing = || json!({"session_id": session_id, "has_instance": false});
    let Some(stored) = step_policy(txn, session_id, true).await? else {
        return Ok(missing());
    };
    let Ok(workflow) = workflow(&stored, session_id) else {
        return Ok(missing());
    };
    let steps: Vec<_> = workflow.steps.into_iter().map(|step| step.name).collect();
    Ok(json!({
        "session_id": session_id,
        "has_instance": true,
        "agent_name": stored.agent_name,
        "current_step": stored.current_step,
        "steps": steps,
        "exit_condition": workflow.exit_condition,
        "variables": workflow.variables,
    }))
}

/// The task of the newest queued, pending or running agent run that names the session as its
/// child (`src/gobby/storage/agents/_queries.py:529-537`).
pub async fn bound_task(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<BoundTask>, DriverError> {
    newest_run_task(txn, session_id).await.map_err(read_error)
}

/// The run whose denials are counted: the newest queued, pending or running agent run that names
/// the session as its child, with the step its instance is on. `None` without a run or without a
/// step, and when the instance's stored snapshot does not validate
/// (`enforcement_checks.py:233-243`, `step_instances.py:164-178`).
pub async fn counted_run(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<CountedRun>, DriverError> {
    let Some((run_id, interactive)) = newest_run(txn, session_id).await.map_err(read_error)? else {
        return Ok(None);
    };
    let stored = stored_step_policy(txn, session_id)
        .await
        .map_err(read_error)?;
    let Some(stored) = stored.filter(|stored| stored.validated_workflows(session_id).is_some())
    else {
        return Ok(None);
    };
    let Some(step_name) = stored.current_step.filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(CountedRun {
        run_id,
        interactive,
        instance_id: stored.id.to_string(),
        agent_name: stored.agent_name,
        step_name,
        step_entered_at: stored.step_entered_at.as_ref().map(isoformat),
        total_action_count: stored.total_action_count.into(),
    }))
}

/// The ID of the task a short reference names in a live project, which is given by ID or by name.
/// `None` when the project or the task is missing
/// (`src/gobby/workflows/engine/step_tool_input.py:50-63`).
pub async fn task_id(
    txn: &Transaction<'_>,
    reference: &str,
    project: &str,
) -> Result<Option<String>, DriverError> {
    live_project_task(txn, reference, project)
        .await
        .map_err(read_error)
}

async fn live_project_task(
    txn: &Transaction<'_>,
    reference: &str,
    project: &str,
) -> Result<Option<String>, TransactionError> {
    // A project that has the ID comes before one that has it as a name (`projects.py:614-619`).
    let row = txn
        .query_opt(
            "SELECT id::text FROM projects
             WHERE deleted_at IS NULL AND (id = $1 OR name = $2)
             ORDER BY id = $1 DESC NULLS LAST LIMIT 1",
            &[&Uuid::parse_str(project).ok(), &project],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let project: String = row.try_get(0).map_err(RowError::from)?;
    let found = resolve_task_reference_with(
        txn,
        |txn, statement, params| Box::pin(txn.query(statement, params)),
        reference,
        &project,
    )
    .await?;
    Ok(match found {
        ScopedRefResolution::Found(id) => Some(id),
        _ => None,
    })
}

/// The newest active run's ID, and whether it is interactive. Its metadata is an object or the JSON
/// text of one (`src/gobby/agents/resume_metadata.py:87-99`).
async fn newest_run(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<(String, bool)>, TransactionError> {
    let row = txn
        .query_opt(
            "SELECT id::text, resume_metadata_json FROM agent_runs
             WHERE child_session_id = $1 AND status IN ('queued', 'pending', 'running')
             ORDER BY created_at DESC LIMIT 1",
            &[&session_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let metadata = match row.try_get(1).map_err(RowError::from)? {
        Some(Value::String(text)) => serde_json::from_str(&text).ok(),
        metadata => metadata,
    };
    let interactive = metadata.is_some_and(|metadata: Value| {
        metadata.get("execution_mode").and_then(Value::as_str) == Some("interactive")
    });
    Ok(Some((row.try_get(0).map_err(RowError::from)?, interactive)))
}

async fn newest_run_task(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<BoundTask>, TransactionError> {
    // The run is picked before the join: a newest run without a task has no bound task.
    let row = txn
        .query_opt(
            "SELECT t.id::text, t.project_id::text, p.name, t.seq_num::bigint, t.path_cache,
                    t.closed_at IS NOT NULL, t.claimed_by_session_id::text
             FROM (SELECT task_id FROM agent_runs
                   WHERE child_session_id = $1 AND status IN ('queued', 'pending', 'running')
                   ORDER BY created_at DESC LIMIT 1) run
             JOIN tasks t ON t.id = run.task_id
             LEFT JOIN projects p ON p.id = t.project_id AND p.deleted_at IS NULL",
            &[&session_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(BoundTask {
        id: row.try_get(0).map_err(RowError::from)?,
        project_id: row.try_get(1).map_err(RowError::from)?,
        project_name: row.try_get(2).map_err(RowError::from)?,
        seq_num: row.try_get(3).map_err(RowError::from)?,
        path: row.try_get(4).map_err(RowError::from)?,
        closed: row.try_get(5).map_err(RowError::from)?,
        claimed_by: row.try_get(6).map_err(RowError::from)?,
    }))
}

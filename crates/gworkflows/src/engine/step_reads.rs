//! The stored state the step tool check is judged on, read in the caller's transaction.

use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use gobby_sessions::step_instances::stored_step_policy;
use gobby_tasks::refs::{ScopedRefResolution, resolve_task_reference_with};
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::driver::DriverError;
use super::lifecycle::read_error;
use super::step_tools::{ActiveStep, BoundTask, StepRules, ToolList};

/// A step workflow as the agent definition model normalizes it.
#[derive(Deserialize)]
struct Workflow {
    variables: Map<String, Value>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    idle: bool,
    allowed_tools: Tools,
    blocked_tools: Vec<String>,
    allowed_mcp_tools: Tools,
    blocked_mcp_tools: Vec<String>,
    on_mcp_before: Vec<Map<String, Value>>,
    on_mcp_success: Vec<Map<String, Value>>,
    transitions: Vec<Transition>,
}

#[derive(Deserialize)]
struct Transition {
    when: String,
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

/// The step workflow of a definition that is valid as a whole.
fn validated(definition: Value) -> Option<Workflow> {
    let body = AgentDefinitionBody::validate(definition, InputMode::IgnoreExtras).ok()?;
    Workflow::deserialize(&body.normalized()["step_workflow"]).ok()
}

/// A snapshot is stored without its definition, so a minimal one holds it. Like the
/// gobby-sessions reads, this also takes a snapshot stored as JSON text.
fn snapshot_workflow(stored: Value) -> Option<Workflow> {
    let stored = match stored {
        Value::String(text) => serde_json::from_str(&text).ok()?,
        stored => stored,
    };
    validated(json!({
        "name": "stored",
        "prompts": {"agent": "stored"},
        "workflows": {"rule_selectors": {}},
        "step_workflow": stored,
    }))
}

/// The installed workflow under the definition that holds it (`agent_resolver.py:89-150`). The
/// body's own step fields and an empty `skills` map are dropped first, as Python does when it
/// reads the row (`src/gobby/storage/definitions/agents.py:124-138`, `:258-268`).
fn installed_workflow(
    agent_name: &str,
    definition: Option<Value>,
    workflow: Value,
) -> Option<Workflow> {
    let Some(Value::Object(mut body)) = definition else {
        return None;
    };
    // The model ignores this key, so it is refused here.
    if body.contains_key("terminal_backend") {
        return None;
    }
    for field in ["steps", "step_variables", "exit_condition"] {
        body.remove(field);
    }
    if body.get("skills") == Some(&json!({})) {
        body.remove("skills");
    }
    body.entry("name").or_insert_with(|| agent_name.into());
    body.insert("step_workflow".to_owned(), workflow);
    validated(Value::Object(body))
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
    let snapshot = snapshot_workflow(stored.snapshot).ok_or(DriverError::InputUnavailable)?;
    let Some(name) = stored.current_step.filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let installed = stored.installed.and_then(|workflow| {
        let workflow = installed_workflow(&stored.agent_name, stored.definition, workflow);
        if workflow.is_none() {
            tracing::warn!(%session_id, "Ignoring invalid installed agent definition");
        }
        workflow
    });
    // Only an installed workflow's variables are defaults: the instance took the snapshot's when
    // it was created.
    let (steps, mut variables) = match installed {
        Some(workflow) => (workflow.steps, workflow.variables),
        None => (snapshot.steps, Map::new()),
    };
    variables.extend(stored.variables);
    let rules = steps
        .into_iter()
        .find(|step| step.name == name)
        .map_or_else(|| StepRules::removed(&name), StepRules::from);
    Ok(Some(ActiveStep {
        agent_name: stored.agent_name,
        rules,
        variables,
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

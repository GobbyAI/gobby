//! Stored state for a session's bound step workflow.

use std::borrow::Cow;
use std::fmt;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_postgres::Row;
use tokio_postgres::types::Json;
use uuid::Uuid;

const BOUND_TASK: &str = "assigned_task_id";

/// The step metadata consumed by hook variables and status reporting.
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct StepMetadata {
    pub name: String,
    pub description: Option<String>,
    pub status_message: Option<String>,
    #[serde(default)]
    pub idle: bool,
}

/// The portion of a workflow definition needed to read step state.
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct StepWorkflowMetadata {
    #[serde(default)]
    pub steps: Vec<StepMetadata>,
    pub exit_condition: Option<String>,
}

/// An enabled instance and the installed definition that can override its snapshot.
#[derive(Debug, PartialEq, Eq)]
pub struct ActiveStepInstance {
    pub agent_name: String,
    pub current_step: Option<String>,
    pub snapshot: StepWorkflowMetadata,
    pub installed: Option<StepWorkflowMetadata>,
}

/// An enabled instance with its workflows as stored.
#[derive(PartialEq, Eq)]
pub struct StoredStepPolicy {
    pub id: Uuid,
    pub updated_at: DateTime<Utc>,
    pub agent_name: String,
    pub current_step: Option<String>,
    pub step_entered_at: Option<DateTime<Utc>>,
    pub total_action_count: i32,
    pub variables: Map<String, Value>,
    pub snapshot: Value,
    pub installed: Option<Value>,
    /// The body of the installed agent definition, without its step workflow.
    pub definition: Option<Value>,
}

/// Omits the definition: its body can hold a plaintext `api_token`.
impl fmt::Debug for StoredStepPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredStepPolicy")
            .field("id", &self.id)
            .field("agent_name", &self.agent_name)
            .field("current_step", &self.current_step)
            .field("step_entered_at", &self.step_entered_at)
            .field("total_action_count", &self.total_action_count)
            .field("variables", &self.variables)
            .field("snapshot", &self.snapshot)
            .field("installed", &self.installed)
            .finish_non_exhaustive()
    }
}

impl StoredStepPolicy {
    /// Whether the current workflow step needs a successful Gobby MCP call to progress.
    /// An invalid snapshot or unresolved current step cannot authorize that shortcut.
    pub fn watchdog_requires_gobby_mcp(&self) -> Option<bool> {
        let workflow = snapshot_workflow(&self.snapshot)?;
        let current = self.current_step.as_deref()?;
        let step = workflow["steps"]
            .as_array()?
            .iter()
            .find(|step| step["name"].as_str() == Some(current))?;
        let nonempty = |field: &str| {
            step[field]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        };
        let proxy_only = step["allowed_tools"].as_array().is_some_and(|tools| {
            !tools.is_empty()
                && tools.iter().all(|tool| {
                    tool.as_str()
                        .is_some_and(|tool| tool.starts_with("mcp__gobby__"))
                })
        });
        let mcp_only = nonempty("on_mcp_success")
            && !nonempty("transitions")
            && step["exit_when"].as_str().is_none_or(str::is_empty);
        Some(proxy_only || mcp_only)
    }

    /// The snapshot and the installed workflow as the agent definition model normalizes them
    /// (`src/gobby/workflows/step_instances.py:149-163`, `:209-234`). `None` when the snapshot is
    /// refused. A refused installed workflow is left out, so the snapshot decides.
    pub fn validated_workflows(&self, session_id: Uuid) -> Option<(Value, Option<Value>)> {
        let Some(snapshot) = snapshot_workflow(&self.snapshot) else {
            tracing::warn!(%session_id, "Ignoring invalid step instance snapshot");
            return None;
        };
        let installed = self.installed.as_ref().and_then(|workflow| {
            let workflow = installed_workflow(&self.agent_name, self.definition.as_ref(), workflow);
            if workflow.is_none() {
                tracing::warn!(%session_id, "Ignoring invalid installed agent definition");
            }
            workflow
        });
        Some((snapshot, installed))
    }
}

/// The step workflow of a definition that is valid as a whole.
fn validated(definition: Value) -> Option<Value> {
    let body = AgentDefinitionBody::validate(definition, InputMode::IgnoreExtras).ok()?;
    // The model admits a null workflow, which is none.
    Some(&body.normalized()["step_workflow"])
        .filter(|workflow| workflow.is_object())
        .cloned()
}

/// A snapshot is stored without its definition, so a minimal one holds it. A snapshot stored as
/// JSON text is read too.
pub(crate) fn snapshot_workflow(stored: &Value) -> Option<Value> {
    let stored = match stored {
        Value::String(text) => serde_json::from_str(text).ok()?,
        stored => stored.clone(),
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
    definition: Option<&Value>,
    workflow: &Value,
) -> Option<Value> {
    let mut body = definition?.as_object()?.clone();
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
    body.insert("step_workflow".to_owned(), workflow.clone());
    validated(Value::Object(body))
}

/// Whether the session's projected claims can establish that the binding still holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingCheck {
    Projected,
    Authoritative,
}

#[derive(Deserialize)]
struct StepDefinition {
    #[serde(flatten)]
    metadata: StepMetadata,
    #[serde(default)]
    on_mcp_success: Vec<Value>,
}

impl StepDefinition {
    fn binds_task(&self) -> bool {
        self.on_mcp_success.iter().any(|handler| {
            handler.get("server").and_then(Value::as_str) == Some("gobby-tasks")
                && handler.get("tool").and_then(Value::as_str) == Some("claim_task")
                && handler.get("variable").and_then(Value::as_str) == Some(BOUND_TASK)
        })
    }
}

#[derive(Deserialize)]
struct WorkflowDefinition {
    #[serde(default)]
    steps: Vec<StepDefinition>,
    #[serde(default)]
    variables: Map<String, Value>,
    exit_condition: Option<String>,
}

impl WorkflowDefinition {
    fn metadata(self) -> StepWorkflowMetadata {
        StepWorkflowMetadata {
            steps: self.steps.into_iter().map(|step| step.metadata).collect(),
            exit_condition: self.exit_condition,
        }
    }

    fn rewind_step(&self, current: &str) -> Option<&str> {
        let current = self
            .steps
            .iter()
            .position(|step| step.metadata.name == current)?;
        let binding = self.steps.iter().position(StepDefinition::binds_task)?;
        (current > binding).then(|| self.steps[binding].metadata.name.as_str())
    }
}

struct StoredStepInstance {
    id: Uuid,
    updated_at: DateTime<Utc>,
    agent_name: String,
    current_step: Option<String>,
    variables: Map<String, Value>,
    snapshot: WorkflowDefinition,
    installed: Option<WorkflowDefinition>,
}

/// Rewind a lost task binding. The caller must hold the session's `StepInstanceMutation`
/// lock in `txn`. Returns whether the instance was updated.
pub async fn release_lost_binding(
    txn: &Transaction<'_>,
    session_id: Uuid,
    session_variables: &Map<String, Value>,
    check: BindingCheck,
) -> Result<bool, TransactionError> {
    let Some(instance) = load_step_instance(txn, session_id).await? else {
        return Ok(false);
    };
    let workflow = instance.installed.as_ref().unwrap_or(&instance.snapshot);
    let Some(binding_step) = instance
        .current_step
        .as_deref()
        .filter(|step| !step.is_empty())
        .and_then(|step| workflow.rewind_step(step))
    else {
        return Ok(false);
    };
    let Some(bound) = instance
        .variables
        .get(BOUND_TASK)
        .or_else(|| instance.installed.as_ref()?.variables.get(BOUND_TASK))
        .or_else(|| session_variables.get(BOUND_TASK))
        .filter(|bound| truthy(bound))
    else {
        return Ok(false);
    };

    let raw_bound = reference_text(bound);
    let claims = session_variables
        .get("claimed_tasks")
        .and_then(Value::as_object);
    let active = active_replacement(session_variables, claims, &raw_bound);
    let switching = match active {
        Some(active) => task_is_owned(txn, session_id, active).await?,
        None => false,
    };
    if !switching {
        let projected = check == BindingCheck::Projected
            && claims.is_some_and(|claims| {
                bound
                    .as_str()
                    .is_some_and(|bound| claims.contains_key(bound))
                    || claims.values().any(|reference| reference == bound)
            });
        if projected || task_is_owned(txn, session_id, &raw_bound).await? {
            return Ok(false);
        }
    }

    let mut variables = instance.variables;
    variables.extend(workflow.variables.clone());
    let now = Utc::now();
    let updated = txn
        .execute(
            "UPDATE agent_step_instances
         SET current_step = $1, variables = $2, step_action_count = 0,
             step_entered_at = $3, updated_at = $3
         WHERE id = $4 AND updated_at = $5 AND enabled",
            &[
                &binding_step,
                &Value::Object(variables),
                &now,
                &instance.id,
                &instance.updated_at,
            ],
        )
        .await?;
    Ok(updated != 0)
}

/// Load an enabled step instance and its resolved step metadata in one transaction.
pub async fn active_step_instance(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<ActiveStepInstance>, TransactionError> {
    Ok(load_step_instance(txn, session_id)
        .await?
        .map(|instance| ActiveStepInstance {
            agent_name: instance.agent_name,
            current_step: instance.current_step,
            snapshot: instance.snapshot.metadata(),
            installed: instance.installed.map(WorkflowDefinition::metadata),
        }))
}

/// Read the enabled instance without validating its workflows, so a refused one is returned.
pub async fn stored_step_policy(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<StoredStepPolicy>, TransactionError> {
    step_policy(txn, session_id, false).await
}

/// Replace the variables of the session's instance. The caller must hold the session's
/// `StepInstanceMutation` lock in `txn` from before it read them until this save. Returns whether
/// the session has an instance.
pub async fn save_step_variables(
    txn: &Transaction<'_>,
    session_id: Uuid,
    variables: &Map<String, Value>,
) -> Result<bool, TransactionError> {
    let updated = txn
        .execute(
            "UPDATE agent_step_instances SET variables = $1, updated_at = $2 WHERE session_id = $3",
            &[&Json(variables), &Utc::now(), &session_id],
        )
        .await?;
    Ok(updated != 0)
}

/// Saves completion changes while the caller holds the session's `StepInstanceMutation` lock.
/// A false result means the evaluated instance is no longer current.
pub async fn compare_and_update_step(
    txn: &Transaction<'_>,
    session_id: Uuid,
    expected: &StoredStepPolicy,
    step: Option<&str>,
    variables: &Map<String, Value>,
) -> Result<bool, TransactionError> {
    let updated = txn
        .execute(
            "UPDATE agent_step_instances
             SET variables = $1, updated_at = GREATEST($2, updated_at + INTERVAL '1 microsecond'),
                 current_step = COALESCE($3::text, current_step),
                 step_action_count = CASE WHEN $3 IS NULL THEN step_action_count ELSE 0 END,
                 step_entered_at = CASE WHEN $3 IS NULL THEN step_entered_at ELSE $2 END
             WHERE session_id = $4 AND id = $5 AND updated_at = $6 AND enabled",
            &[
                &Json(variables),
                &Utc::now(),
                &step,
                &session_id,
                &expected.id,
                &expected.updated_at,
            ],
        )
        .await?;
    Ok(updated != 0)
}

/// The stored policy of the session's instance. A disabled one has no installed workflow, because
/// Python does not resolve its definition (`src/gobby/workflows/step_instances.py:214-216`).
pub async fn step_policy(
    txn: &Transaction<'_>,
    session_id: Uuid,
    include_disabled: bool,
) -> Result<Option<StoredStepPolicy>, TransactionError> {
    let Some(row) = step_instance_row(txn, session_id, include_disabled).await? else {
        return Ok(None);
    };
    Ok(Some(row_policy(&row, session_id)?))
}

fn row_policy(row: &Row, session_id: Uuid) -> Result<StoredStepPolicy, RowError> {
    Ok(StoredStepPolicy {
        id: row.try_get("id")?,
        updated_at: row.try_get("updated_at")?,
        agent_name: row.try_get("agent_name")?,
        current_step: row.try_get("current_step")?,
        step_entered_at: row.try_get("step_entered_at")?,
        total_action_count: row.try_get("total_action_count")?,
        variables: instance_variables(row, session_id)?,
        snapshot: row.try_get("snapshot")?,
        installed: row.try_get("installed")?,
        definition: row.try_get("definition")?,
    })
}

async fn step_instance_row(
    txn: &Transaction<'_>,
    session_id: Uuid,
    include_disabled: bool,
) -> Result<Option<Row>, TransactionError> {
    txn.query_opt(
        "SELECT i.id, i.agent_name, i.current_step, i.variables, i.updated_at,
                    i.step_entered_at, i.total_action_count,
                    i.snapshot_json AS snapshot, definition.definition_json AS definition,
                    CASE WHEN i.enabled AND w.id IS NOT NULL THEN jsonb_build_object(
                        'steps', w.steps_json, 'variables', w.variables_json,
                        'exit_condition', w.exit_condition
                    ) END AS installed
             FROM agent_step_instances i
             JOIN sessions s ON s.id = i.session_id
             LEFT JOIN LATERAL (
                 SELECT d.id, d.definition_json FROM agent_definitions d
                 WHERE d.name = i.agent_name AND d.deleted_at IS NULL
                   AND (d.project_id = s.project_id OR d.project_id IS NULL)
                 ORDER BY d.project_id IS NULL LIMIT 1
             ) definition ON true
             LEFT JOIN agent_step_workflows w ON w.agent_definition_id = definition.id
             WHERE i.session_id = $1 AND (i.enabled OR $2)",
        &[&session_id, &include_disabled],
    )
    .await
}

async fn load_step_instance(
    txn: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<StoredStepInstance>, TransactionError> {
    let Some(row) = step_instance_row(txn, session_id, false).await? else {
        return Ok(None);
    };
    let policy = row_policy(&row, session_id)?;
    let Some((snapshot, installed)) = policy.validated_workflows(session_id) else {
        return Ok(None);
    };
    // A workflow the model normalized always decodes.
    let decode = |workflow| serde_json::from_value::<WorkflowDefinition>(workflow).ok();
    let Some(snapshot) = decode(snapshot) else {
        return Ok(None);
    };
    Ok(Some(StoredStepInstance {
        id: policy.id,
        updated_at: row.try_get("updated_at").map_err(RowError::from)?,
        agent_name: policy.agent_name,
        current_step: policy.current_step,
        variables: policy.variables,
        snapshot,
        installed: installed.and_then(decode),
    }))
}

fn instance_variables(row: &Row, session_id: Uuid) -> Result<Map<String, Value>, RowError> {
    let variables = match row.try_get("variables")? {
        Value::Object(variables) => Some(variables),
        Value::String(variables) => serde_json::from_str(&variables).ok(),
        _ => None,
    };
    Ok(variables.unwrap_or_else(|| {
        tracing::warn!(%session_id, "Ignoring malformed step instance variables");
        Map::new()
    }))
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(value) => !value.is_empty(),
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn reference_text(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => Cow::Borrowed(text),
        Value::Number(number) => Cow::Owned(number.to_string()),
        Value::Bool(true) => Cow::Borrowed("True"),
        Value::Bool(false) => Cow::Borrowed("False"),
        Value::Null => Cow::Borrowed("None"),
        value => Cow::Owned(value.to_string()),
    }
}

fn active_replacement<'a>(
    session_variables: &'a Map<String, Value>,
    claims: Option<&Map<String, Value>>,
    bound: &str,
) -> Option<&'a str> {
    let claims = claims?;
    let active = session_variables.get("active_task_id")?.as_str()?;
    if !claims.contains_key(active) || active == bound {
        return None;
    }
    // Exact task IDs and keys with tracked files take precedence over display aliases.
    let edited_files = session_variables
        .get("task_edited_files")
        .and_then(Value::as_object);
    let is_key = claims.contains_key(bound)
        || edited_files
            .and_then(|files| files.get(bound))
            .is_some_and(Value::is_array);
    if !is_key {
        let digits = bound.bytes().all(|byte| byte.is_ascii_digit());
        let alias = claims.iter().find_map(|(task_id, reference)| {
            let reference = reference_text(reference);
            (reference == bound || (digits && reference.strip_prefix('#') == Some(bound)))
                .then_some(task_id.as_str())
        });
        if alias == Some(active) {
            return None;
        }
    }
    Some(active)
}

async fn task_is_owned(
    txn: &Transaction<'_>,
    session_id: Uuid,
    task_ref: &str,
) -> Result<bool, TransactionError> {
    // Without a project, display and numeric task references have no database identity.
    if task_ref.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(false);
    }
    let Ok(task_id) = Uuid::parse_str(task_ref) else {
        return Ok(false);
    };
    let row = txn
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM tasks
                        WHERE id = $1 AND claimed_by_session_id = $2 AND closed_at IS NULL)",
            &[&task_id, &session_id],
        )
        .await?;
    Ok(row.try_get(0).map_err(RowError::from)?)
}

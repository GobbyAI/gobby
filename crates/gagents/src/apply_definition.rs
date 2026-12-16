//! Session definition activation.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use gobby_sessions::variables::{
    RESERVED, RESERVED_PREFIXES, StepInstanceMutation, full_layered_variables,
};
use gobby_templates::{
    AgentDefinitionIdentity, AgentDefinitionPin, AgentRegistryRevision, Definition,
    DefinitionReadError, FencedReadError, current_session_definition_choices, resolve_definition,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::activation::{
    ActivationCommit, ActivationError, ActivationOutcome, ExplicitBindingScope, WorkspaceChange,
    commit_activation_with_binding, lock_activation_session, upsert_session_definition_binding,
    verify_explicit_binding,
};
use crate::activation_reads::{ActivationReadError, read_activation_rows};
use crate::definition_changes::{
    DefinitionChangesError, DefinitionInputs, build_definition_changes, definition_pin,
    resolved_body,
};
use crate::definitions::{
    ActivationDecision, ActivationPolicy, activation_decision, activation_receipt,
    colliding_variable_error, workspace_unavailable_receipt,
};
use crate::step_instances::{StepInstanceError, StepInstanceState, step_instance_state};
use crate::step_recovery::{StepRecovery, StepRecoveryError, recover_step_instance};
use crate::workspaces::definition_binding::{DefinitionBindingRequest, DefinitionWorkspaceBinding};

pub enum ActivationTask<'a> {
    None,
    Resolved { reference: &'a str },
    Refused,
}

pub struct ApplyDefinitionInput<'a> {
    pub session_id: Uuid,
    pub agent: &'a str,
    pub variables: Option<&'a Map<String, Value>>,
    pub cli_source: Option<&'a str>,
    pub relaunch: bool,
    pub configured_base: Option<&'a str>,
    pub task: ActivationTask<'a>,
}

pub struct ApplyDefinitionAnswer {
    pub answer: Value,
    pub invalid_definition: Option<String>,
    pub step_recovery: Option<Result<StepRecovery, StepRecoveryError>>,
    pub step_read_error: Option<StepInstanceError>,
    pub cleared_panes: Vec<Uuid>,
}

impl ApplyDefinitionAnswer {
    fn new(answer: Value) -> Self {
        Self {
            answer,
            invalid_definition: None,
            step_recovery: None,
            step_read_error: None,
            cleared_panes: Vec::new(),
        }
    }
}

pub enum ApplyDefinitionError {
    Transaction(TransactionError),
    Variables(SessionVariableError),
    Definition(DefinitionReadError),
    Rows(ActivationReadError),
    Pin,
    Commit(ActivationError),
}

impl fmt::Debug for ApplyDefinitionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The inner errors can contain database details or a private workspace reason.
        formatter
            .debug_tuple("ApplyDefinitionError")
            .field(&self.to_string())
            .finish()
    }
}

impl fmt::Display for ApplyDefinitionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transaction(error) => error.fmt(formatter),
            Self::Variables(error) => error.fmt(formatter),
            Self::Definition(error) => error.fmt(formatter),
            Self::Rows(ActivationReadError::MalformedSkillRow { .. }) => {
                formatter.write_str("A skill has malformed metadata")
            }
            Self::Rows(error) => error.fmt(formatter),
            Self::Pin => formatter.write_str("could not compute agent definition pin"),
            Self::Commit(error) => error.fmt(formatter),
        }
    }
}

impl Error for ApplyDefinitionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Transaction(error) => Some(error),
            Self::Variables(error) => Some(error),
            Self::Definition(error) => Some(error),
            Self::Rows(ActivationReadError::MalformedSkillRow { .. }) | Self::Pin => None,
            Self::Rows(error) => Some(error),
            Self::Commit(error) => Some(error),
        }
    }
}

impl From<TransactionError> for ApplyDefinitionError {
    fn from(error: TransactionError) -> Self {
        Self::Transaction(error)
    }
}

enum PreparedActivation {
    Answer(ApplyDefinitionAnswer),
    Unchanged {
        project_id: Option<Uuid>,
        definition: AgentDefinitionPin,
        persistent: bool,
    },
    Apply(ActivationPlan),
}

struct ActivationPlan {
    project_id: Option<Uuid>,
    definition: AgentDefinitionPin,
    persistent: bool,
    expected_agent_type: Option<String>,
    changes: Map<String, Value>,
    overlays: Map<String, Value>,
    definition_variable_names: BTreeSet<String>,
    rules_count: usize,
    skills_count: usize,
    blocked_tools_count: usize,
}

pub async fn apply_agent_definition<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    binding: &B,
    input: ApplyDefinitionInput<'_>,
) -> Result<ApplyDefinitionAnswer, ApplyDefinitionError> {
    let policy = ActivationPolicy {
        configured_base: input.configured_base,
        relaunch: input.relaunch,
        same_pin_noop: true,
    };
    match pool
        .read_snapshot(async |tx| prepare_activation(tx, &input, policy).await)
        .await?
    {
        PreparedActivation::Answer(answer) => Ok(answer),
        PreparedActivation::Unchanged {
            project_id,
            definition,
            persistent,
        } => {
            let scope = ExplicitBindingScope {
                project_id,
                cli_source: input.cli_source,
            };
            let answer = match bind_unchanged(
                pool,
                binding,
                input.session_id,
                definition,
                persistent,
                scope,
            )
            .await
            {
                Ok(true) => activation_receipt("unchanged", Some(input.agent), input.agent),
                Ok(false) => activation_receipt("superseded", None, input.agent),
                Err(ApplyDefinitionError::Commit(ActivationError::Workspace(_))) => {
                    workspace_unavailable_receipt()
                }
                Err(ApplyDefinitionError::Commit(ActivationError::Definition(
                    FencedReadError::Busy,
                ))) => definition_busy_receipt(),
                Err(error) => return Err(error),
            };
            Ok(ApplyDefinitionAnswer::new(answer))
        }
        PreparedActivation::Apply(plan) => {
            apply_prepared(pool, binding, input, policy, &plan).await
        }
    }
}

async fn prepare_activation(
    tx: &Transaction<'_>,
    input: &ApplyDefinitionInput<'_>,
    policy: ActivationPolicy<'_>,
) -> Result<PreparedActivation, ApplyDefinitionError> {
    let agent = input.agent;
    let stored = full_layered_variables(tx, input.session_id)
        .await
        .map_err(ApplyDefinitionError::Variables)?;
    let session = tx
        .query_opt(
            "SELECT source, project_id, agent_run_id, agent_depth FROM sessions WHERE id = $1",
            &[&input.session_id],
        )
        .await?;
    if stored.get("is_spawned_agent") == Some(&Value::Bool(true))
        || session.as_ref().is_some_and(|row| {
            row.get::<_, Option<Uuid>>("agent_run_id").is_some()
                || row.get::<_, Option<i32>>("agent_depth").unwrap_or_default() != 0
        })
    {
        return Ok(refuse(
            "spawned_session_definition_fixed",
            "Spawned session definition is fixed",
        ));
    }
    let project_id = session.as_ref().map(|row| row.get("project_id"));
    let definition = match resolve_definition(tx, agent, project_id).await {
        Ok(Definition::Found(definition)) => definition,
        Ok(other) => {
            let mut answer = definition_refusal(
                tx,
                project_id,
                "unknown_agent_definition",
                &format!("Agent definition '{agent}' not found"),
            )
            .await?;
            if matches!(other, Definition::Invalid) {
                answer.invalid_definition = Some(agent.to_owned());
            }
            return Ok(PreparedActivation::Answer(answer));
        }
        Err(DefinitionReadError::RetiredTerminalBackend) => {
            let answer = definition_refusal(
                tx,
                project_id,
                "agent_definition_invalid",
                &format!("Agent definition '{agent}' is not valid"),
            )
            .await?;
            return Ok(PreparedActivation::Answer(answer));
        }
        Err(error) => return Err(ApplyDefinitionError::Definition(error)),
    };
    let body = definition.body.normalized();
    let refusal = if !definition.enabled || body["enabled"] != true {
        Some((
            "agent_definition_disabled",
            format!("Agent definition '{agent}' is disabled"),
        ))
    } else if !body["surfaces"]
        .as_array()
        .is_some_and(|surfaces| surfaces.iter().any(|surface| surface == "persona"))
    {
        Some((
            "persona_surface_missing",
            format!("Agent '{agent}' lacks the persona surface"),
        ))
    } else if body["workflows"]["pipeline"]
        .as_str()
        .is_some_and(|pipeline| !pipeline.is_empty())
    {
        Some((
            "pipeline_requires_spawn",
            format!("Agent '{agent}' requires a pipeline spawn"),
        ))
    } else {
        None
    };
    if let Some((code, error)) = refusal {
        let answer = definition_refusal(tx, project_id, code, &error).await?;
        return Ok(PreparedActivation::Answer(answer));
    }

    let source = input
        .cli_source
        .filter(|source| !source.is_empty())
        .or_else(|| session.as_ref().map(|row| row.get("source")));
    let body = resolved_body(body, source);
    let hash = definition_pin(&body).map_err(|_| ApplyDefinitionError::Pin)?;
    let persistent = body["persistent_workspace"] == true;
    let current = stored.get("_agent_type").and_then(Value::as_str);
    match activation_decision(&stored, agent, &hash, policy) {
        ActivationDecision::Unchanged => {
            return Ok(PreparedActivation::Unchanged {
                project_id,
                definition: read_pin(tx, definition.identity, hash).await?,
                persistent,
            });
        }
        ActivationDecision::RoleChangeRequiresRelaunch => {
            return Ok(PreparedActivation::Answer(ApplyDefinitionAnswer::new(
                activation_receipt("role_change_requires_relaunch", current, agent),
            )));
        }
        ActivationDecision::Apply => {}
    }
    if matches!(input.task, ActivationTask::Refused) {
        return Ok(refuse(
            "task_unresolved",
            "The activation task could not be resolved",
        ));
    }

    let rows = match read_activation_rows(tx, input.session_id).await {
        Ok(rows) => rows,
        Err(ActivationReadError::MalformedSkillRow { .. }) => return Ok(malformed_skill()),
        Err(error) => return Err(ApplyDefinitionError::Rows(error)),
    };
    let skills = rows.skills();
    let changes = match build_definition_changes(&DefinitionInputs {
        body: &body,
        rules: &rows.rules(),
        skills: &skills,
        variables: &rows.variables(),
        defaults: &rows.defaults,
        spawned: false,
    }) {
        Ok(changes) => changes,
        Err(DefinitionChangesError::SkillMetadata(_)) => {
            return Ok(malformed_skill());
        }
        Err(DefinitionChangesError::Pin(_)) => return Err(ApplyDefinitionError::Pin),
    };
    let mut overlays = Map::from_iter([
        (
            "_clear_identity_reset".into(),
            json!(body["name"] == "default"),
        ),
        ("_persona_name".into(), Value::Null),
        ("_agent_context_injected".into(), Value::Bool(false)),
        ("_agent_identity_reinject".into(), Value::Bool(true)),
    ]);
    if let ActivationTask::Resolved { reference } = input.task {
        overlays.insert("assigned_task_id".into(), json!(reference));
    }
    if let Some(error) = colliding_variable_error(
        input.variables,
        &changes.changes,
        &overlays,
        is_reserved_activation_variable,
    ) {
        return Ok(refuse("variable_collision", &error));
    }
    if let Some(caller_variables) = input.variables {
        overlays.extend(caller_variables.clone());
    }
    let definition_variable_names = body["workflows"]["variables"]
        .as_object()
        .into_iter()
        .flat_map(|variables| variables.keys().cloned())
        .collect();
    Ok(PreparedActivation::Apply(ActivationPlan {
        project_id,
        definition: read_pin(tx, definition.identity, hash).await?,
        persistent,
        expected_agent_type: current.map(str::to_owned),
        changes: changes.changes,
        overlays,
        definition_variable_names,
        rules_count: changes.active_rules.len(),
        skills_count: changes
            .active_skills
            .as_ref()
            .map_or(skills.len(), BTreeSet::len),
        blocked_tools_count: ["blocked_tools", "blocked_mcp_tools"]
            .iter()
            .filter_map(|field| body[*field].as_array())
            .map(Vec::len)
            .sum(),
    }))
}

pub(crate) fn is_reserved_activation_variable(key: &str) -> bool {
    RESERVED.contains(&key)
        || RESERVED_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

fn refusal(code: &str, error: &str) -> Value {
    json!({"success": false, "error_code": code, "error": error})
}

fn definition_busy_receipt() -> Value {
    refusal("definition_busy", "Agent definitions are busy")
}

fn refuse(code: &str, error: &str) -> PreparedActivation {
    PreparedActivation::Answer(ApplyDefinitionAnswer::new(refusal(code, error)))
}

fn malformed_skill() -> PreparedActivation {
    PreparedActivation::Answer(ApplyDefinitionAnswer::new(refusal(
        "skill_metadata_invalid",
        "A skill has malformed metadata",
    )))
}

async fn definition_refusal(
    tx: &Transaction<'_>,
    project_id: Option<Uuid>,
    code: &str,
    error: &str,
) -> Result<ApplyDefinitionAnswer, ApplyDefinitionError> {
    let choices = current_session_definition_choices(tx, project_id)
        .await
        .map_err(ApplyDefinitionError::Definition)?;
    let mut answer = refusal(code, error);
    answer["choices"] = json!(choices);
    Ok(ApplyDefinitionAnswer::new(answer))
}

async fn read_pin(
    tx: &Transaction<'_>,
    identity: AgentDefinitionIdentity,
    definition_hash: String,
) -> Result<AgentDefinitionPin, ApplyDefinitionError> {
    let row = tx
        .query_one(
            "SELECT
                COALESCE((SELECT revision FROM definition_revisions WHERE domain = 'agents'), 0),
                COALESCE((SELECT revision FROM definition_revisions WHERE domain = 'agent_step_workflows'), 0)",
            &[],
        )
        .await?;
    Ok(AgentDefinitionPin {
        identity,
        revision: AgentRegistryRevision {
            agents: row.get(0),
            agent_step_workflows: row.get(1),
        },
        definition_hash,
    })
}

async fn bind_unchanged<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    binding: &B,
    session_id: Uuid,
    definition: AgentDefinitionPin,
    persistent: bool,
    scope: ExplicitBindingScope<'_>,
) -> Result<bool, ApplyDefinitionError> {
    pool.transaction(Some(&StepInstanceMutation::new(session_id)), async |tx| {
        let Some(session) = lock_activation_session(tx, session_id).await? else {
            return Ok(false);
        };
        let agent = definition.identity.name.clone();
        let stored = full_layered_variables(tx, session_id)
            .await
            .map_err(ApplyDefinitionError::Variables)?;
        if stored.get("_agent_type").and_then(Value::as_str) != Some(agent.as_str())
            || stored.get("_agent_definition_hash").and_then(Value::as_str)
                != Some(definition.definition_hash.as_str())
            || stored.get("is_spawned_agent") == Some(&Value::Bool(true))
        {
            return Ok(false);
        }
        let Some(definition_id) = verify_explicit_binding(tx, &session, scope, &definition)
            .await
            .map_err(ApplyDefinitionError::Commit)?
        else {
            return Ok(false);
        };
        upsert_session_definition_binding(tx, session_id, scope.project_id, definition_id).await?;
        let Some((project_id, seq_num)) = session.workspace_location() else {
            return Ok(true);
        };
        let persistent = persistent && agent != "default";
        let request = DefinitionBindingRequest {
            session_id: session_id.to_string(),
            project_id: project_id.to_string(),
            seq_num,
            definition: Some(definition),
            persistent,
        };
        let dir = binding
            .bind_unchanged(tx, &request)
            .await
            .map_err(|error| ApplyDefinitionError::Commit(ActivationError::Workspace(error)))?;
        const WORKSPACE_KEYS: &[&str] = &[
            "_agent_workspace_dir",
            "_agent_workspace_definition",
            "_agent_workspace_persistent",
            "_agent_workspace_injected",
            "_agent_workspace_epic_dir",
        ];
        mutate_in(tx, session_id, WORKSPACE_KEYS, false, |current| {
            let dir = Value::String(dir);
            let mut delta = Map::new();
            if current.get("_agent_workspace_dir") != Some(&dir) {
                delta.insert("_agent_workspace_injected".into(), Value::Bool(false));
            }
            if agent == "default" {
                delta.insert("_agent_workspace_epic_dir".into(), Value::Null);
            }
            delta.insert("_agent_workspace_dir".into(), dir);
            delta.insert("_agent_workspace_definition".into(), Value::String(agent));
            delta.insert(
                "_agent_workspace_persistent".into(),
                Value::Bool(persistent),
            );
            let changed = delta
                .iter()
                .any(|(key, value)| current.get(key).unwrap_or(&Value::Null) != value);
            if changed {
                current.extend(delta);
            }
            ((), changed)
        })
        .await
        .map_err(ApplyDefinitionError::Variables)?;
        Ok(true)
    })
    .await
}

async fn apply_prepared<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    binding: &B,
    input: ApplyDefinitionInput<'_>,
    policy: ActivationPolicy<'_>,
    plan: &ActivationPlan,
) -> Result<ApplyDefinitionAnswer, ApplyDefinitionError> {
    let session_id = input.session_id;
    let agent = input.agent;
    let outcome = commit_activation_with_binding(
        pool,
        ActivationCommit {
            session_id,
            definition: &plan.definition,
            changes: &plan.changes,
            definition_variable_names: &plan.definition_variable_names,
            overlays: &plan.overlays,
            expected_agent_type: plan.expected_agent_type.as_deref(),
            policy,
            workspace: Some(WorkspaceChange {
                binding,
                persistent: plan.persistent,
            }),
            reset_pane_label: true,
        },
        Some(ExplicitBindingScope {
            project_id: plan.project_id,
            cli_source: input.cli_source,
        }),
    )
    .await;
    let (variables, cleared_panes) = match outcome {
        Ok(ActivationOutcome::Applied {
            variables,
            cleared_panes,
        }) => (variables, cleared_panes),
        Ok(ActivationOutcome::Held { status, current }) => {
            return Ok(ApplyDefinitionAnswer::new(activation_receipt(
                status,
                current.as_deref(),
                agent,
            )));
        }
        Err(ActivationError::Workspace(_)) => {
            return Ok(ApplyDefinitionAnswer::new(workspace_unavailable_receipt()));
        }
        Err(ActivationError::Definition(FencedReadError::Busy)) => {
            return Ok(ApplyDefinitionAnswer::new(definition_busy_receipt()));
        }
        Err(error) => return Err(ApplyDefinitionError::Commit(error)),
    };

    let mut answer = ApplyDefinitionAnswer::new(json!({
        "success": true,
        "status": "applied",
        "agent": agent,
        "definition_hash": plan.definition.definition_hash,
        "rules_count": plan.rules_count,
        "skills_count": plan.skills_count,
        "blocked_tools_count": plan.blocked_tools_count,
        "step_workflow": null,
    }));
    answer.cleared_panes = cleared_panes;
    let recovery = recover_step_instance(pool, session_id, plan.project_id, &variables).await;
    if recovery.is_ok() {
        match pool
            .read_snapshot(async |tx| {
                Ok::<_, TransactionError>(step_instance_state(tx, session_id).await)
            })
            .await
            .unwrap_or(Err(StepInstanceError::Database))
        {
            Ok(StepInstanceState::Present {
                agent_name,
                current_step,
            }) => {
                answer.answer["step_workflow"] = json!({
                    "agent_name": agent_name,
                    "current_step": current_step,
                });
            }
            Ok(StepInstanceState::Absent | StepInstanceState::Corrupt) => {}
            Err(error) => answer.step_read_error = Some(error),
        }
    }
    if recovery.is_err() || answer.step_read_error.is_some() {
        answer.answer["step_workflow_pending"] = Value::Bool(true);
    }
    answer.step_recovery = Some(recovery);
    Ok(answer)
}

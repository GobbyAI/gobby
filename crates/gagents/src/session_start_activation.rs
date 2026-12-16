//! The Agents owner entry for activation after a locally admitted SessionStart.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::variables::{StepInstanceMutation, full_layered_variables};
use gobby_templates::{FencedReadError, read_enabled_agent_definition_fenced};
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::activation::{
    ActivationCommit, ActivationError, ActivationOutcome, WorkspaceChange, finish_workspace,
    lock_activation_session, read_pin, write_activation,
};
use crate::activation_reads::read_activation_rows;
use crate::definition_changes::{DefinitionInputs, build_definition_changes, resolved_body};
use crate::definitions::ActivationPolicy;
use crate::workspaces::definition_binding::DefinitionWorkspaceBinding;

/// Local hook admission supplies these values independently of event payload fields.
#[derive(Clone, Copy, Debug)]
pub struct VerifiedSessionStartActivation {
    pub session_id: Uuid,
    pub project_id: Option<Uuid>,
    pub machine_id: Uuid,
    pub source: SessionSource,
}

/// Reconcile the definition of the admitted session. `None` permits the unbound fallback.
pub async fn reconcile_session_start_activation<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    binding: &B,
    input: VerifiedSessionStartActivation,
) -> Result<Option<ActivationOutcome>, ActivationError> {
    let mut receipt = None;
    let result = pool
        .transaction(
            Some(&StepInstanceMutation::new(input.session_id)),
            async |tx| {
                // Project defaults and workspace routing depend on this locked row.
                let session = lock_activation_session(tx, input.session_id).await?;
                let Some(session) = session.filter(|session| {
                    session.project_id == input.project_id
                        && session.machine_id == input.machine_id
                        && session.source == input.source.as_str()
                }) else {
                    return Ok(Some(held("session_context_mismatch", None)));
                };
                let current = full_layered_variables(tx, input.session_id).await?;
                let current_agent = current.get("_agent_type").and_then(Value::as_str);
                let spawned =
                    session.spawned || current.get("is_spawned_agent") == Some(&Value::Bool(true));
                let agent = if spawned {
                    let Some(run_id) = session.agent_run_id else {
                        return Ok(Some(held("spawned_identity_unavailable", current_agent)));
                    };
                    let Some(agent) = spawned_identity(tx, &input, run_id).await? else {
                        return Ok(Some(held("spawned_identity_unavailable", current_agent)));
                    };
                    agent
                } else if current.get("_clear_identity_reset") == Some(&Value::Bool(true)) {
                    "default".to_owned()
                } else if let Some(name) =
                    current_agent.filter(|name| !name.is_empty() && *name != "default")
                {
                    name.to_owned()
                } else {
                    let default = configured_default(tx).await?;
                    if default == "none" {
                        return Ok(None);
                    }
                    default
                };

                let definition = match read_enabled_agent_definition_fenced(
                    tx,
                    &agent,
                    session.project_id,
                )
                .await
                {
                    Ok(Some(definition))
                        if !definition.hydrated.contains_key("terminal_backend") =>
                    {
                        definition
                    }
                    Ok(_) | Err(FencedReadError::Invalid) => {
                        return Ok(Some(held("definition_unavailable", Some(&agent))));
                    }
                    Err(error) => return Err(ActivationError::Definition(error)),
                };
                let Ok(definition_id) = Uuid::parse_str(&definition.identity.id) else {
                    return Ok(Some(held("definition_unavailable", Some(&agent))));
                };
                let body = resolved_body(definition.body.normalized(), Some(&session.source));
                let rows = read_activation_rows(tx, input.session_id)
                    .await
                    .map_err(ActivationError::Rows)?;
                let changes = build_definition_changes(&DefinitionInputs {
                    body: &body,
                    rules: &rows.rules(),
                    skills: &rows.skills(),
                    variables: &rows.variables(),
                    defaults: &rows.defaults,
                    spawned,
                })
                .map_err(ActivationError::Changes)?;
                let definition = read_pin(tx, definition.identity, changes.definition_hash).await?;
                let definition_variable_names = body["workflows"]["variables"]
                    .as_object()
                    .into_iter()
                    .flat_map(|variables| variables.keys().cloned())
                    .collect();
                let commit = ActivationCommit {
                    session_id: input.session_id,
                    definition: &definition,
                    changes: &changes.changes,
                    definition_variable_names: &definition_variable_names,
                    overlays: &Map::new(),
                    expected_agent_type: current_agent,
                    policy: ActivationPolicy {
                        configured_base: None,
                        relaunch: false,
                        same_pin_noop: false,
                    },
                    workspace: Some(WorkspaceChange {
                        binding,
                        persistent: body["persistent_workspace"] == true,
                    }),
                    reset_pane_label: false,
                };
                let transition = commit.transition(&current, spawned);
                write_activation(
                    tx,
                    &commit,
                    &current,
                    Some(&session),
                    transition,
                    Some((session.project_id, definition_id)),
                    &mut receipt,
                )
                .await
                .map(Some)
            },
        )
        .await;
    finish_workspace(result, Some(binding), receipt).await
}

fn held(status: &'static str, current: Option<&str>) -> ActivationOutcome {
    ActivationOutcome::Held {
        status,
        current: current.map(str::to_owned),
    }
}

async fn configured_default(tx: &Transaction<'_>) -> Result<String, ActivationError> {
    let row = tx
        .query_opt(
            "SELECT value FROM config_store WHERE key = 'default_agent'",
            &[],
        )
        .await?;
    let default = row
        .map(|row| serde_json::from_str::<Option<String>>(row.get(0)))
        .transpose()
        .map_err(ActivationError::DefinitionConfig)?
        .flatten();
    Ok(default
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "default".to_owned()))
}

async fn spawned_identity(
    tx: &Transaction<'_>,
    input: &VerifiedSessionStartActivation,
    run_id: Uuid,
) -> Result<Option<String>, ActivationError> {
    let row = tx
        .query_opt(
            "SELECT agent_name FROM agent_runs
             WHERE id = $1 AND machine_id = $2 AND child_session_id = $3
             FOR SHARE NOWAIT",
            &[&run_id, &input.machine_id, &input.session_id],
        )
        .await?;
    Ok(row
        .and_then(|row| row.get::<_, Option<String>>(0))
        .filter(|name| !name.is_empty()))
}

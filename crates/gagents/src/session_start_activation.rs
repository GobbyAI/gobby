//! The Agents owner entry for activation after a locally admitted SessionStart.

use gobby_core::{
    postgres_pool::{Pool, Transaction},
    session_variables::mutate_in,
};
use gobby_sessions::variables::{StepInstanceMutation, full_layered_variables};
use gobby_templates::{FencedReadError, read_enabled_agent_definition_fenced};
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value};
use tokio::time::Instant;
use uuid::Uuid;

use crate::activation::{
    ActivationCommit, ActivationError, ActivationOutcome, WorkspaceChange, finish_workspace,
    lock_activation_session, read_pin, write_activation,
};
use crate::activation_reads::read_activation_rows;
use crate::definition_changes::{DefinitionInputs, build_definition_changes, resolved_body};
use crate::definitions::ActivationPolicy;
use crate::workspaces::definition_binding::{DefinitionBindingRequest, DefinitionWorkspaceBinding};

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
    reconcile(pool, binding, input, None, None, true).await
}

/// [`reconcile_session_start_activation`] bounded by `deadline`: its step-lock transaction is
/// [`Pool::transaction_until`], so its lock and statement waits end by `deadline` on the server
/// and, dropped before it settles, it closes its connection instead of returning one still
/// queued on the lock. It repairs a session read before, so one that ended since is held.
///
/// A refused workspace folder alone does not cost the session its definition's limits: Python
/// commits them before it binds the folder (agents.py:203-227). The refused transaction is rolled
/// back whole, and a second one within the same deadline stores the definition with no folder.
pub async fn reconcile_session_start_activation_until<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    binding: &B,
    input: VerifiedSessionStartActivation,
    deadline: Instant,
) -> Result<Option<ActivationOutcome>, ActivationError> {
    match reconcile(pool, binding, input, None, Some(deadline), true).await {
        Err(ActivationError::Workspace(_)) => {
            tracing::warn!(session_id = %input.session_id, "Agent workspace refused; activating without a folder");
            reconcile(pool, binding, input, None, Some(deadline), false).await
        }
        result => result,
    }
}

/// Reconcile after lifecycle settlement only while the bound terminal or chat row still matches.
pub async fn reconcile_bound_session_start_activation<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    binding: &B,
    input: VerifiedSessionStartActivation,
    external_id: &str,
    session_type: &str,
) -> Result<Option<ActivationOutcome>, ActivationError> {
    let settled = SettledIdentity {
        external_id,
        session_type,
        status: "active",
    };
    reconcile(pool, binding, input, Some(settled), None, true).await
}

/// [`reconcile_bound_session_start_activation`] for the start's own row that SessionStart
/// materialization accepted already expired. The locked row must still be `expired`, and the
/// activation writes no status, as Python's `activate_materialized_session` does not.
pub async fn reconcile_expired_session_start_activation<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    binding: &B,
    input: VerifiedSessionStartActivation,
    external_id: &str,
    session_type: &str,
) -> Result<Option<ActivationOutcome>, ActivationError> {
    let settled = SettledIdentity {
        external_id,
        session_type,
        status: "expired",
    };
    reconcile(pool, binding, input, Some(settled), None, true).await
}

/// The settled row a bound activation must still find under the step lock.
#[derive(Clone, Copy)]
struct SettledIdentity<'a> {
    external_id: &'a str,
    session_type: &'a str,
    status: &'static str,
}

async fn reconcile<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    binding: &B,
    input: VerifiedSessionStartActivation,
    settled_identity: Option<SettledIdentity<'_>>,
    deadline: Option<Instant>,
    bind_folder: bool,
) -> Result<Option<ActivationOutcome>, ActivationError> {
    let mut receipt = None;
    let lock = StepInstanceMutation::new(input.session_id);
    let result = match deadline {
        None => {
            pool.transaction(Some(&lock), async |tx| {
                activate_in(
                    tx,
                    binding,
                    input,
                    settled_identity,
                    false,
                    bind_folder,
                    &mut receipt,
                )
                .await
            })
            .await
        }
        Some(deadline) => {
            pool.transaction_until(deadline, Some(&lock), async |tx| {
                activate_in(
                    tx,
                    binding,
                    input,
                    settled_identity,
                    true,
                    bind_folder,
                    &mut receipt,
                )
                .await
            })
            .await
        }
    };
    finish_workspace(result, Some(binding), receipt).await
}

/// The activation itself, in the transaction that holds the session's step lock. With `live_only`
/// a locked row that has ended is held. Without `bind_folder` the definition is stored with its
/// workspace variables empty, as for a session that has no number to name a folder.
async fn activate_in<B: DefinitionWorkspaceBinding>(
    tx: &Transaction<'_>,
    binding: &B,
    input: VerifiedSessionStartActivation,
    settled_identity: Option<SettledIdentity<'_>>,
    live_only: bool,
    bind_folder: bool,
    receipt: &mut Option<B::Receipt>,
) -> Result<Option<ActivationOutcome>, ActivationError> {
    // Project defaults and workspace routing depend on this locked row.
    let session = lock_activation_session(tx, input.session_id).await?;
    let Some(session) = session.filter(|session| {
        session.project_id == input.project_id
            && session.machine_id == input.machine_id
            && session.source == input.source.as_str()
            && !(live_only && session.ended)
    }) else {
        return Ok(Some(held("session_context_mismatch", None)));
    };
    if let Some(settled) = settled_identity {
        let matches: bool = tx
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM sessions
                         WHERE id = $1 AND external_id = $2 AND session_type = $3 AND status = $4)",
                &[
                    &input.session_id,
                    &settled.external_id,
                    &settled.session_type,
                    &settled.status,
                ],
            )
            .await?
            .get(0);
        if !matches {
            return Ok(Some(held("session_context_mismatch", None)));
        }
    }
    let current = full_layered_variables(tx, input.session_id).await?;
    let current_agent = current.get("_agent_type").and_then(Value::as_str);
    let spawned = session.spawned || current.get("is_spawned_agent") == Some(&Value::Bool(true));
    let agent = if spawned {
        let Some(run_id) = session.agent_run_id else {
            return Ok(Some(held("spawned_identity_unavailable", current_agent)));
        };
        let Some(agent) = spawned_identity(tx, &input, run_id, current_agent).await? else {
            return Ok(Some(held("spawned_identity_unavailable", current_agent)));
        };
        agent
    } else if current.get("_clear_identity_reset") == Some(&Value::Bool(true)) {
        "default".to_owned()
    } else if let Some(name) = current_agent.filter(|name| !name.is_empty() && *name != "default") {
        name.to_owned()
    } else {
        let default = configured_default(tx).await?;
        if default == "none" {
            if settled_identity.is_some()
                && current_agent.is_none_or(str::is_empty)
                && let Some((project, seq_num)) = session.workspace_location()
            {
                bind_default_workspace_only(
                    tx,
                    binding,
                    input.session_id,
                    session.machine_id,
                    project,
                    seq_num,
                )
                .await?;
            }
            return Ok(None);
        }
        default
    };

    let definition = match read_enabled_agent_definition_fenced(tx, &agent, session.project_id)
        .await
    {
        Ok(Some(definition)) if !definition.hydrated.contains_key("terminal_backend") => definition,
        Ok(_) | Err(FencedReadError::Invalid) => {
            if settled_identity.is_some() {
                tracing::warn!(session_id = %input.session_id, "SessionStart definition unavailable for workspace binding");
            }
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
            persistent: bind_folder && body["persistent_workspace"] == true,
            preserve_injection_on_same_directory: settled_identity.is_some(),
            // workspace_bindings.py:103 writes the empty folder for `default` only.
            omit_unset_epic_dir: agent != "default",
        }),
        reset_pane_label: false,
    };
    let transition = commit.transition(&current, spawned);
    write_activation(
        tx,
        &commit,
        &current,
        bind_folder.then_some(&session),
        transition,
        Some((session.project_id, definition_id)),
        receipt,
    )
    .await
    .map(Some)
}

async fn bind_default_workspace_only<B: DefinitionWorkspaceBinding>(
    tx: &Transaction<'_>,
    binding: &B,
    session_id: Uuid,
    machine_id: Uuid,
    project_id: Uuid,
    seq_num: i32,
) -> Result<(), ActivationError> {
    const DIR: &str = "_agent_workspace_dir";
    const DEFINITION: &str = "_agent_workspace_definition";
    const PERSISTENT: &str = "_agent_workspace_persistent";
    const EPIC: &str = "_agent_workspace_epic_dir";
    const INJECTED: &str = "_agent_workspace_injected";
    let request = DefinitionBindingRequest {
        session_id: session_id.to_string(),
        machine_id: machine_id.to_string(),
        project_id: project_id.to_string(),
        seq_num,
        definition: None,
        persistent: false,
    };
    let dir = binding
        .bind_unchanged(tx, &request)
        .await
        .map_err(ActivationError::Workspace)?;
    mutate_in(
        tx,
        session_id,
        &[DIR, DEFINITION, PERSISTENT, EPIC, INJECTED],
        true,
        move |vars| {
            let mut delta = Map::from_iter([
                (DIR.to_owned(), Value::String(dir)),
                (DEFINITION.to_owned(), Value::String("default".into())),
                (PERSISTENT.to_owned(), Value::Bool(false)),
                (EPIC.to_owned(), Value::Null),
            ]);
            if vars.get(DIR) != delta.get(DIR) {
                delta.insert(INJECTED.to_owned(), Value::Bool(false));
            }
            let changed = delta
                .iter()
                .any(|(key, value)| vars.get(key).unwrap_or(&Value::Null) != value);
            if changed {
                vars.extend(delta);
            }
            ((), changed)
        },
    )
    .await?;
    Ok(())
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

/// The agent a spawned session runs as: the name its own run stores, or for a run stored without
/// one the agent the session names. Without that run, or with neither name, there is none.
async fn spawned_identity(
    tx: &Transaction<'_>,
    input: &VerifiedSessionStartActivation,
    run_id: Uuid,
    session_agent: Option<&str>,
) -> Result<Option<String>, ActivationError> {
    let row = tx
        .query_opt(
            "SELECT agent_name FROM agent_runs
             WHERE id = $1 AND machine_id = $2 AND child_session_id = $3
             FOR SHARE NOWAIT",
            &[&run_id, &input.machine_id, &input.session_id],
        )
        .await?;
    Ok(row.and_then(|row| {
        row.get::<_, Option<String>>(0)
            .filter(|name| !name.is_empty())
            .or_else(|| {
                session_agent
                    .filter(|name| !name.is_empty() && *name != "default")
                    .map(str::to_owned)
            })
    }))
}

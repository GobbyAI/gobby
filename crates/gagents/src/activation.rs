//! Dormant transactional definition activation seam.

use std::collections::BTreeSet;
use std::{error::Error, fmt};

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use gobby_sessions::lineage::TERMINAL_STATUSES;
use gobby_sessions::variables::{StepInstanceMutation, full_layered_variables};
use gobby_templates::{
    AgentDefinitionIdentity, AgentDefinitionPin, AgentRegistryRevision, FencedReadError,
    read_enabled_agent_definition_fenced,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::activation_reads::ActivationReadError;
use crate::definition_changes::{DefinitionChangesError, definition_pin, resolved_body};
use crate::definitions::{
    ActivationChange, ActivationPolicy, ActivationTransition, activation_transition,
};
use crate::step_instances::delete_step_instances;
use crate::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceUnavailable,
};

/// Resolved definition and caller intent for the locked commit.
pub struct ActivationCommit<'a, B> {
    pub session_id: Uuid,
    pub definition: &'a AgentDefinitionPin,
    pub changes: &'a Map<String, Value>,
    pub definition_variable_names: &'a BTreeSet<String>,
    pub overlays: &'a Map<String, Value>,
    pub expected_agent_type: Option<&'a str>,
    pub policy: ActivationPolicy<'a>,
    pub workspace: Option<WorkspaceChange<'a, B>>,
    pub reset_pane_label: bool,
}

/// The variable naming the epic folder of a session's workspace.
const EPIC_DIR: &str = "_agent_workspace_epic_dir";

/// Optional workspace transition requested alongside activation.
pub struct WorkspaceChange<'a, B> {
    pub binding: &'a B,
    pub persistent: bool,
    pub preserve_injection_on_same_directory: bool,
    /// Write no empty epic folder where the session has none. One it has is still cleared.
    pub omit_unset_epic_dir: bool,
}

/// The project and optional source override used to prepare an explicit activation.
#[derive(Clone, Copy)]
pub(crate) struct ExplicitBindingScope<'a> {
    pub project_id: Option<Uuid>,
    pub cli_source: Option<&'a str>,
}

pub(crate) struct ActivationSession {
    pub(crate) project_id: Option<Uuid>,
    seq_num: Option<i32>,
    pub(crate) source: String,
    pub(crate) machine_id: Uuid,
    pub(crate) agent_run_id: Option<Uuid>,
    pub spawned: bool,
    /// The stored status is terminal.
    pub(crate) ended: bool,
}

impl ActivationSession {
    pub(crate) fn workspace_location(&self) -> Option<(Uuid, i32)> {
        self.project_id.zip(self.seq_num)
    }
}

pub(crate) async fn lock_activation_session(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<ActivationSession>, TransactionError> {
    // Match the status writer's lock order before taking the session row lock.
    tx.acquire_lock(&SessionVariableMutation { session_id })
        .await?;
    let row = tx
        .query_opt(
            "SELECT project_id, seq_num, source, machine_id, agent_run_id, agent_depth, status
             FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
            &[&session_id],
        )
        .await?;
    Ok(row.map(|row| ActivationSession {
        project_id: row.get("project_id"),
        seq_num: row.get("seq_num"),
        source: row.get("source"),
        machine_id: row.get("machine_id"),
        agent_run_id: row.get("agent_run_id"),
        spawned: row.get::<_, Option<Uuid>>("agent_run_id").is_some()
            || row.get::<_, Option<i32>>("agent_depth").unwrap_or_default() != 0,
        ended: row
            .get::<_, Option<&str>>("status")
            .is_some_and(|status| TERMINAL_STATUSES.contains(&status)),
    }))
}

/// The state reported after a definition activation attempt.
#[derive(Debug, PartialEq, Eq)]
pub enum ActivationOutcome {
    Held {
        status: &'static str,
        current: Option<String>,
    },
    Applied {
        variables: Map<String, Value>,
        cleared_panes: Vec<Uuid>,
    },
}

/// An activation failed before its changes could be acknowledged.
#[derive(Debug)]
pub enum ActivationError {
    Variables(SessionVariableError),
    Definition(FencedReadError),
    DefinitionPin(serde_json::Error),
    DefinitionConfig(serde_json::Error),
    Rows(ActivationReadError),
    Changes(DefinitionChangesError),
    Workspace(WorkspaceUnavailable),
    WorkspaceRollback {
        cause: Box<ActivationError>,
        rollback: WorkspaceUnavailable,
    },
}

impl fmt::Display for ActivationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Variables(error) => error.fmt(formatter),
            Self::Definition(error) => error.fmt(formatter),
            Self::DefinitionPin(_) => formatter.write_str("could not compute agent definition pin"),
            Self::DefinitionConfig(_) => formatter.write_str("invalid default agent configuration"),
            Self::Rows(error) => error.fmt(formatter),
            Self::Changes(error) => error.fmt(formatter),
            Self::Workspace(_) | Self::WorkspaceRollback { .. } => {
                formatter.write_str("Agent workspace is unavailable")
            }
        }
    }
}

impl Error for ActivationError {}

impl From<SessionVariableError> for ActivationError {
    fn from(error: SessionVariableError) -> Self {
        Self::Variables(error)
    }
}

impl From<TransactionError> for ActivationError {
    fn from(error: TransactionError) -> Self {
        SessionVariableError::from(error).into()
    }
}

/// Recheck the session's identity under the step lock and apply one variable mutation.
pub async fn commit_activation<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    commit: ActivationCommit<'_, B>,
) -> Result<ActivationOutcome, ActivationError> {
    commit_activation_with_binding(pool, commit, None).await
}

pub(crate) async fn commit_activation_with_binding<B: DefinitionWorkspaceBinding>(
    pool: &Pool,
    commit: ActivationCommit<'_, B>,
    scope: Option<ExplicitBindingScope<'_>>,
) -> Result<ActivationOutcome, ActivationError> {
    let session_id = commit.session_id;
    let mut receipt = None;
    let result = pool
        .transaction(Some(&StepInstanceMutation::new(session_id)), async |tx| {
            let session = lock_activation_session(tx, session_id).await?;
            let mut current = full_layered_variables(tx, session_id).await?;
            current.retain(|key, _| {
                commit.changes.contains_key(key)
                    || matches!(
                        key.as_str(),
                        "_agent_type"
                            | "_agent_definition_hash"
                            | "_agent_definition_keys"
                            | "is_spawned_agent"
                            | "_persona_name"
                    )
            });
            let spawned = current.get("is_spawned_agent") == Some(&Value::Bool(true))
                || session.as_ref().is_some_and(|session| session.spawned);
            let transition = commit.transition(&current, spawned);
            let binding = if let Some(scope) = scope
                && matches!(
                    &transition,
                    ActivationTransition::Apply { .. } | ActivationTransition::Unchanged { .. }
                ) {
                let definition_id = match session.as_ref().filter(|_| !spawned) {
                    Some(session) => {
                        verify_explicit_binding(tx, session, scope, commit.definition).await?
                    }
                    None => None,
                };
                let Some(definition_id) = definition_id else {
                    return Ok(ActivationOutcome::Held {
                        status: "superseded",
                        current: current
                            .get("_agent_type")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    });
                };
                Some((scope.project_id, definition_id))
            } else {
                None
            };
            write_activation(
                tx,
                &commit,
                &current,
                session.as_ref(),
                transition,
                binding,
                &mut receipt,
            )
            .await
        })
        .await;
    finish_workspace(
        result,
        commit.workspace.as_ref().map(|workspace| workspace.binding),
        receipt,
    )
    .await
}

impl<B> ActivationCommit<'_, B> {
    pub(crate) fn transition(
        &self,
        current: &Map<String, Value>,
        spawned: bool,
    ) -> ActivationTransition {
        activation_transition(
            current,
            ActivationChange {
                agent: &self.definition.identity.name,
                changes: self.changes,
                definition_variable_names: self.definition_variable_names,
                overlays: self.overlays,
                expected_agent_type: self.expected_agent_type,
                spawned,
            },
            self.policy,
        )
    }
}

pub(crate) async fn write_activation<B: DefinitionWorkspaceBinding>(
    tx: &Transaction<'_>,
    commit: &ActivationCommit<'_, B>,
    current: &Map<String, Value>,
    session: Option<&ActivationSession>,
    transition: ActivationTransition,
    binding: Option<(Option<Uuid>, Uuid)>,
    receipt: &mut Option<B::Receipt>,
) -> Result<ActivationOutcome, ActivationError> {
    let session_id = commit.session_id;
    let agent = commit.definition.identity.name.as_str();
    let (mut delta, identity_change) = match transition {
        ActivationTransition::Apply {
            delta,
            identity_change,
        } => (delta, identity_change),
        ActivationTransition::Superseded { current } => {
            return Ok(ActivationOutcome::Held {
                status: "superseded",
                current,
            });
        }
        ActivationTransition::Unchanged { current } => {
            if let Some((project_id, definition_id)) = binding {
                upsert_session_definition_binding(tx, session_id, project_id, definition_id)
                    .await?;
            }
            return Ok(ActivationOutcome::Held {
                status: "unchanged",
                current,
            });
        }
        ActivationTransition::RoleChangeRequiresRelaunch { current } => {
            return Ok(ActivationOutcome::Held {
                status: "role_change_requires_relaunch",
                current,
            });
        }
    };
    if identity_change {
        delete_step_instances(tx, session_id).await?;
    }
    if let Some(workspace) = &commit.workspace {
        *receipt = rebind_workspace(
            tx,
            session_id,
            commit.definition,
            workspace,
            session,
            &mut delta,
        )
        .await?;
        if workspace.preserve_injection_on_same_directory
            && current.get("_agent_workspace_dir").unwrap_or(&Value::Null)
                == delta.get("_agent_workspace_dir").unwrap_or(&Value::Null)
        {
            delta.remove("_agent_workspace_injected");
        }
    }

    let keys: Vec<_> = delta.keys().cloned().collect();
    let keys: Vec<_> = keys.iter().map(String::as_str).collect();
    let omit_unset_epic_dir = commit
        .workspace
        .as_ref()
        .is_some_and(|workspace| workspace.omit_unset_epic_dir)
        && current.get(EPIC_DIR).is_none_or(Value::is_null);
    mutate_in(tx, session_id, &keys, false, |variables| {
        // Decided on the row as the lock holds it, not on the earlier read alone.
        if omit_unset_epic_dir && !variables.contains_key(EPIC_DIR) {
            delta.remove(EPIC_DIR);
        }
        variables.extend(delta);
        ((), true)
    })
    .await?;
    let previous_agent = current
        .get("_agent_type")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("default");
    let cleared_panes = if commit.reset_pane_label && previous_agent != agent {
        clear_session_pane_labels(tx, session_id).await?
    } else {
        Vec::new()
    };
    if let Some((project_id, definition_id)) = binding {
        upsert_session_definition_binding(tx, session_id, project_id, definition_id).await?;
    }
    let mut variables = full_layered_variables(tx, session_id).await?;
    variables.retain(|key, _| matches!(key.as_str(), "_agent_type" | "_active_skill_names"));
    Ok(ActivationOutcome::Applied {
        variables,
        cleared_panes,
    })
}

pub(crate) async fn finish_workspace<B: DefinitionWorkspaceBinding, T>(
    result: Result<T, ActivationError>,
    workspace: Option<&B>,
    receipt: Option<B::Receipt>,
) -> Result<T, ActivationError> {
    match (result, workspace, receipt) {
        (
            Err(
                error @ ActivationError::Variables(SessionVariableError::Transaction(
                    TransactionError::IndeterminateCommit(_),
                )),
            ),
            _,
            _,
        ) => Err(error),
        (Err(cause), Some(workspace), Some(receipt)) => match workspace.rollback(receipt).await {
            Ok(()) => Err(cause),
            Err(rollback) => Err(ActivationError::WorkspaceRollback {
                cause: Box::new(cause),
                rollback,
            }),
        },
        (result, _, _) => result,
    }
}

pub(crate) async fn read_pin(
    tx: &Transaction<'_>,
    identity: AgentDefinitionIdentity,
    definition_hash: String,
) -> Result<AgentDefinitionPin, TransactionError> {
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

/// Recheck the prepared explicit pin under the caller's step mutation lock.
pub(crate) async fn verify_explicit_binding(
    tx: &Transaction<'_>,
    session: &ActivationSession,
    scope: ExplicitBindingScope<'_>,
    pin: &AgentDefinitionPin,
) -> Result<Option<Uuid>, ActivationError> {
    if session.project_id != scope.project_id || session.spawned {
        return Ok(None);
    }
    let definition = match read_enabled_agent_definition_fenced(
        tx,
        &pin.identity.name,
        session.project_id,
    )
    .await
    {
        Ok(Some(definition)) => definition,
        Ok(None) | Err(FencedReadError::Invalid) => return Ok(None),
        Err(error) => return Err(ActivationError::Definition(error)),
    };
    if definition.identity != pin.identity || definition.hydrated.contains_key("terminal_backend") {
        return Ok(None);
    }
    let source = scope
        .cli_source
        .filter(|source| !source.is_empty())
        .unwrap_or(&session.source);
    let body = resolved_body(definition.body.normalized(), Some(source));
    let hash = definition_pin(&body).map_err(ActivationError::DefinitionPin)?;
    if hash != pin.definition_hash {
        return Ok(None);
    }
    Ok(Uuid::parse_str(&definition.identity.id).ok())
}

/// Persist a verified activation in its caller's locked transaction.
pub(crate) async fn upsert_session_definition_binding(
    tx: &Transaction<'_>,
    session_id: Uuid,
    session_project_id: Option<Uuid>,
    definition_id: Uuid,
) -> Result<(), TransactionError> {
    tx.execute(
        "INSERT INTO public.session_agent_definition_bindings AS binding
             (session_id, session_project_id, definition_id)
         VALUES ($1, $2, $3)
         ON CONFLICT (session_id) DO UPDATE
         SET session_project_id = EXCLUDED.session_project_id,
             definition_id = EXCLUDED.definition_id
         WHERE (binding.session_project_id, binding.definition_id)
             IS DISTINCT FROM (EXCLUDED.session_project_id, EXCLUDED.definition_id)",
        &[&session_id, &session_project_id, &definition_id],
    )
    .await?;
    Ok(())
}

async fn rebind_workspace<B: DefinitionWorkspaceBinding>(
    tx: &Transaction<'_>,
    session_id: Uuid,
    definition: &AgentDefinitionPin,
    workspace: &WorkspaceChange<'_, B>,
    session: Option<&ActivationSession>,
    delta: &mut Map<String, Value>,
) -> Result<Option<B::Receipt>, ActivationError> {
    let agent = definition.identity.name.as_str();
    let persistent = workspace.persistent && agent != "default";
    let location = session.and_then(|session| {
        session
            .workspace_location()
            .map(|(project_id, seq_num)| (project_id, seq_num, session.machine_id))
    });
    let (dir, receipt) = if let Some((project_id, seq_num, machine_id)) = location {
        let request = DefinitionBindingRequest {
            session_id: session_id.to_string(),
            machine_id: machine_id.to_string(),
            project_id: project_id.to_string(),
            seq_num,
            definition: Some(definition.clone()),
            persistent,
        };
        let rebound = workspace
            .binding
            .rebind(tx, &request)
            .await
            .map_err(ActivationError::Workspace)?;
        (Some(rebound.dir), Some(rebound.receipt))
    } else {
        (None, None)
    };
    delta.insert(
        "_agent_workspace_definition".into(),
        json!(dir.as_ref().map(|_| agent)),
    );
    delta.insert("_agent_workspace_dir".into(), json!(dir));
    delta.insert(EPIC_DIR.into(), Value::Null);
    delta.insert(
        "_agent_workspace_persistent".into(),
        Value::Bool(persistent),
    );
    delta.insert("_agent_workspace_injected".into(), Value::Bool(false));
    Ok(receipt)
}

async fn clear_session_pane_labels(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Vec<Uuid>, TransactionError> {
    let terminals = tx
        .query(
            "SELECT t.id FROM terminals t JOIN workspace_panes p ON p.terminal_id = t.id
             WHERE t.session_id = $1 AND t.state IN ('pending', 'live') AND p.label IS NOT NULL
             ORDER BY t.id FOR UPDATE OF t",
            &[&session_id],
        )
        .await?;
    let mut cleared = Vec::with_capacity(terminals.len());
    for terminal in terminals {
        let terminal_id: Uuid = terminal.get(0);
        if let Some(pane) = tx
            .query_opt(
                "UPDATE workspace_panes SET label = NULL, updated_at = now()
                 WHERE terminal_id = $1 AND label IS NOT NULL RETURNING id",
                &[&terminal_id],
            )
            .await?
        {
            cleared.push(pane.get(0));
        }
    }
    Ok(cleared)
}

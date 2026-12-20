//! Dormant native owner of the operator identity reset after SessionEnd clear.

use std::{collections::BTreeSet, error::Error, fmt};

use gobby_core::{
    postgres_pool::{Pool, TransactionError},
    session_variables::{SessionVariableError, load_defaults, merge_variables_in},
};
use gobby_sessions::variables::{RESERVED, StepInstanceMutation, stored_variables};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{activation::lock_activation_session, step_instances::delete_step_instances};

const TASK_RUNTIME_KEYS: &[&str] = &[
    "task_edited_files",
    "task_edited_file_times",
    "task_edited_checkout_times",
    "task_edited_checkout_hashes",
    "task_live_edit_starts",
    "task_edited_file_checkouts",
    "task_edited_file_checkouts_history",
    "task_edited_file_checkouts_history_started_at",
    "task_claimed",
    "claimed_tasks",
    "active_task_id",
];

/// The verified session, project, and machine from hook admission.
#[derive(Debug, Clone, Copy)]
pub struct OperatorIdentityResetScope {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub machine_id: Uuid,
}

#[derive(Debug)]
pub enum OperatorIdentityResetError {
    IneligibleSession,
    Variables(SessionVariableError),
}

impl fmt::Display for OperatorIdentityResetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IneligibleSession => {
                formatter.write_str("session is ineligible for operator identity reset")
            }
            Self::Variables(error) => error.fmt(formatter),
        }
    }
}

impl Error for OperatorIdentityResetError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::IneligibleSession => None,
            Self::Variables(error) => Some(error),
        }
    }
}

impl From<SessionVariableError> for OperatorIdentityResetError {
    fn from(error: SessionVariableError) -> Self {
        Self::Variables(error)
    }
}

impl From<TransactionError> for OperatorIdentityResetError {
    fn from(error: TransactionError) -> Self {
        Self::Variables(error.into())
    }
}

/// Reset definition-owned state for an admitted operator session.
pub async fn reset_operator_identity(
    pool: &Pool,
    scope: OperatorIdentityResetScope,
) -> Result<(), OperatorIdentityResetError> {
    let session_id = scope.session_id;
    pool.transaction(Some(&StepInstanceMutation::new(session_id)), async |tx| {
        let Some(session) = lock_activation_session(tx, session_id).await? else {
            return Err(OperatorIdentityResetError::IneligibleSession);
        };
        if session.machine_id != scope.machine_id
            || session.project_id != Some(scope.project_id)
            || session.spawned
        {
            return Err(OperatorIdentityResetError::IneligibleSession);
        }
        // A legacy spawner marker can survive without a run or depth.
        let has_spawner: bool = tx
            .query_one(
                "SELECT COALESCE(spawned_by_agent_id <> '', false) FROM sessions WHERE id = $1",
                &[&session_id],
            )
            .await?
            .get(0);
        if has_spawner {
            return Err(OperatorIdentityResetError::IneligibleSession);
        }

        let defaults = load_defaults(tx, session_id).await?;
        let stored = stored_variables(tx, session_id).await?;
        let updates = reset_updates(&defaults, &stored);
        delete_step_instances(tx, session_id).await?;
        merge_variables_in(tx, session_id, &updates).await?;
        Ok(())
    })
    .await
}

fn reset_updates(defaults: &Map<String, Value>, stored: &Map<String, Value>) -> Map<String, Value> {
    let effective = |key| stored.get(key).or_else(|| defaults.get(key));
    let explicit: BTreeSet<_> =
        definition_keys(effective("_agent_definition_explicit_keys")).collect();
    let owned = definition_keys(effective("_agent_definition_keys")).filter(|key| {
        (explicit.contains(key) || !defaults.contains_key(*key))
            && !TASK_RUNTIME_KEYS.contains(key)
            && !RESERVED.contains(key)
    });
    let identity = stored
        .keys()
        .chain(defaults.keys())
        .map(String::as_str)
        .filter(|key| {
            ["_persona_", "_agent_definition_", "_agent_workspace_"]
                .iter()
                .any(|prefix| key.starts_with(prefix))
        });
    let mut updates: Map<_, _> = owned
        .chain(identity)
        .map(|key| {
            (
                key.to_owned(),
                defaults.get(key).cloned().unwrap_or(Value::Null),
            )
        })
        .collect();
    updates.extend(
        [
            ("_agent_type", json!("default")),
            ("_agent_definition_keys", json!([])),
            ("_agent_definition_hash", Value::Null),
            ("_active_rule_names", json!([])),
            ("_active_skill_names", Value::Null),
            ("_skill_format", Value::Null),
            ("_agent_blocked_tools", json!([])),
            ("_agent_blocked_mcp_tools", json!([])),
            ("_agent_context_injected", json!(false)),
            ("_standing_directives_injected", json!(false)),
            ("_agent_identity_reinject", json!(true)),
            ("is_spawned_agent", json!(false)),
            ("step_workflow_complete", Value::Null),
            ("_current_user_prompt", Value::Null),
            ("_found_work_deferred_tasks", Value::Null),
            ("_clear_identity_reset", json!(true)),
        ]
        .map(|(key, value)| (key.to_owned(), value)),
    );
    updates
}

fn definition_keys(value: Option<&Value>) -> impl Iterator<Item = &str> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

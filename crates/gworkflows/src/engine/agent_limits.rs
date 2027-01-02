//! Refuse a tool call while the limits of the session's agent are not known.
//!
//! A definition's block lists reach the session's variables when it is activated, and an
//! activated session stores both, the empty ones too. Until then no check can read them, so the
//! call is refused and may be sent again.

use gobby_core::postgres_pool::Pool;
use serde_json::Value;

use crate::condition::HelperError;
use crate::matching::selectors::binds_named_definition;

use super::driver::{DriverError, PassProject};
use super::lifecycle::EnforcementInput;
use super::native_driver::DefinitionReads;

const BLOCK_LISTS: [&str; 2] = ["_agent_blocked_tools", "_agent_blocked_mcp_tools"];

/// The event metadata key of a call whose session could not be set up just before its rule pass.
/// Only the gateway writes it. It makes this check stricter and nothing else.
pub const SETUP_FAILED: &str = "_session_setup_failed";

/// Answers [`DriverError::AgentLimitsUnknown`] for a spawned session, or one bound to a named
/// definition, that stores no block lists or whose setup failed for this call. An ordinary
/// session has none to wait for.
pub(super) async fn known(
    pool: &Pool,
    definitions: &DefinitionReads,
    input: EnforcementInput<'_>,
) -> Result<(), DriverError> {
    let Some(session_id) = input.session_id else {
        return Ok(());
    };
    let stored = |name: &str| {
        input
            .variables
            .get(name)
            .is_some_and(|value| !value.is_null())
    };
    let setup_failed = input.event.metadata.get(SETUP_FAILED) == Some(&Value::Bool(true));
    if !setup_failed && BLOCK_LISTS.into_iter().all(stored) {
        return Ok(());
    }
    let row = pool
        .transaction(None, async |txn| {
            txn.query_opt(
                "SELECT source = 'pipeline' AS pipeline,
                        agent_run_id IS NOT NULL OR COALESCE(agent_depth, 0) <> 0 AS spawned
                   FROM sessions WHERE id = $1",
                &[&session_id],
            )
            .await
        })
        .await?;
    let (pipeline, spawned) = row.map_or((false, false), |row| {
        (row.get::<_, bool>("pipeline"), row.get("spawned"))
    });
    // A pipeline's own session names its kind of agent and is never activated.
    if pipeline {
        return Ok(());
    }
    if spawned || input.variables.get("is_spawned_agent") == Some(&Value::Bool(true)) {
        return Err(DriverError::AgentLimitsUnknown);
    }
    let Some(name) = input
        .variables
        .get("_agent_type")
        .and_then(Value::as_str)
        .filter(|name| binds_named_definition(Some(name)))
    else {
        return Ok(());
    };
    // No activation takes a definition with a `terminal_backend`, so for a session no agent
    // spawned the wait would never end. Python's rules run there (session_activation.py:112-128).
    let project = match input.project {
        PassProject::GlobalOnly => None,
        PassProject::Project(id) => Some(id.to_string()),
    };
    match definitions()
        .named_definition(name, project.as_deref())
        .await
    {
        Ok(Some(Ok(record))) if record.terminal_backend => Ok(()),
        Ok(_) => Err(DriverError::AgentLimitsUnknown),
        Err(HelperError::Deadline | HelperError::Cancelled) => Err(DriverError::DeadlineExceeded),
        Err(_) => Err(DriverError::SeamUnavailable),
    }
}

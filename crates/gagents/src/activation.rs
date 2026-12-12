//! Dormant transactional definition activation seam.

use std::collections::BTreeSet;
use std::{error::Error, fmt};

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_templates::AgentDefinitionPin;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::definitions::ActivationPolicy;
use crate::workspaces::definition_binding::{DefinitionWorkspaceBinding, WorkspaceUnavailable};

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

/// Optional workspace transition requested alongside activation.
pub struct WorkspaceChange<'a, B> {
    pub binding: &'a B,
    pub persistent: bool,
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

/// Dormant red seam. Does not open a transaction or call the workspace port.
pub async fn commit_activation<B: DefinitionWorkspaceBinding>(
    _pool: &Pool,
    _commit: ActivationCommit<'_, B>,
) -> Result<ActivationOutcome, ActivationError> {
    Ok(ActivationOutcome::Held {
        status: "unchanged",
        current: None,
    })
}

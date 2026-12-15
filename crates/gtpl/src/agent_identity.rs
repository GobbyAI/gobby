//! Inert definition identity and revision data. These declarations do not
//! establish trust, currency, admission, or authority.

use serde::{Deserialize, Serialize};

/// Opaque identifiers supplied by the caller of the data interface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDefinitionIdentity {
    pub id: String,
    pub name: String,
    pub project_id: Option<String>,
    pub step_workflow_id: Option<String>,
}

/// Supplied revision numbers; no revision is read or verified here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRegistryRevision {
    pub agents: i64,
    pub agent_step_workflows: i64,
}

/// A data-only record of identity, revision and an opaque supplied hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDefinitionPin {
    pub identity: AgentDefinitionIdentity,
    pub revision: AgentRegistryRevision,
    pub definition_hash: String,
}

/// Declared selector data, without computing or interpreting either list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRuleSelectorData {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

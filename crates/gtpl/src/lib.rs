//! Bundled content and definition registries.

pub mod agent_descriptors;
mod agent_identity;
pub mod agent_model;
mod agent_store;
mod definition_reads;
mod definition_request;
mod definition_store;
mod definition_writes;
pub mod http;
pub mod prompt_loader;
mod python_json;
pub mod retention;
pub mod rule_digest;
mod rule_disposition;
pub mod rule_normalization;
pub mod sync;
mod yaml;

pub use agent_identity::{
    AgentDefinitionIdentity, AgentDefinitionPin, AgentRegistryRevision, AgentRuleSelectorData,
};
pub use definition_store::{
    EffectiveAgentDefinition, ReadFailed as AgentDefinitionReadError,
    read_effective_agent_definition,
};

/// Family key shared by routing and native work admission.
pub const ROUTE_FAMILY: &str = "templates";

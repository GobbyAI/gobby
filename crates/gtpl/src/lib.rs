//! Bundled content and definition registries.

pub mod agent_descriptors;
mod agent_identity;
pub mod agent_model;
mod agent_store;
mod auto_export;
mod definition_reads;
mod definition_request;
mod definition_resolution;
mod definition_store;
mod definition_writes;
pub mod http;
pub mod landed_import;
pub mod mcp;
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
pub use auto_export::in_source_tree;
pub use definition_resolution::{
    Definition, DefinitionReadError, ResolvedDefinition, current_session_definition_choices,
    resolve_definition,
};
pub use definition_store::fenced::{
    FencedAgentDefinition, FencedReadError, read_enabled_agent_definition_fenced,
};
pub use definition_store::{
    DefinitionUnread, EffectiveAgentDefinition, ReadFailed as AgentDefinitionReadError,
    enabled_definition, enabled_definition_in, list_effective_agent_definitions,
    read_effective_agent_definition, read_named_agent_definition, read_named_agent_definition_in,
};

/// Decode definition YAML into JSON, resolving YAML map merges.
pub fn decode_definition_yaml(text: &str) -> Result<serde_json::Value, String> {
    yaml::decode(text)
}

/// Decode a definition after checking expanded node and UTF-8 string costs.
pub fn decode_definition_yaml_bounded(
    text: &str,
    max_decoded_bytes: usize,
) -> Result<serde_json::Value, String> {
    yaml::decode_bounded(text, max_decoded_bytes)
}

/// Family key shared by routing and native work admission.
pub const ROUTE_FAMILY: &str = "templates";

/// The bundled skill files, keyed `skills/<folder>/<path>`.
pub fn bundled_skill_files() -> impl Iterator<Item = (&'static str, &'static [u8])> {
    gobby_assets::BUNDLED.under("skills")
}

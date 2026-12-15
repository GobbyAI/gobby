//! Bundled definition publishers.

pub mod agents;
pub mod detection;
mod detection_schema;
mod detection_toml;
pub mod mcp_templates;
mod pipeline_store;
pub mod pipelines;
pub mod prompts;
pub(crate) mod python_value;
pub(crate) mod revisions;
pub(crate) mod rule_store;
mod rule_sweep;
pub mod rules;
pub mod startup;
mod variable_store;
pub mod variables;

pub(crate) const BUNDLED_TAG: &str = "gobby";

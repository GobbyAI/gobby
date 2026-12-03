//! Bundled definition publishers.

pub mod agents;
mod pipeline_store;
pub mod pipelines;
mod python_value;
mod revisions;
mod rule_store;
mod rule_sweep;
pub mod rules;
mod variable_store;
pub mod variables;

const BUNDLED_TAG: &str = "gobby";

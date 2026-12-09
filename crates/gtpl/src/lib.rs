//! Bundled content and definition registries.

pub mod agent_descriptors;
pub mod agent_model;
mod agent_store;
pub mod http;
pub mod prompt_loader;
pub mod retention;
pub mod rule_digest;
mod rule_disposition;
pub mod rule_normalization;
pub mod sync;
mod yaml;

/// Family key shared by routing and native work admission.
pub const ROUTE_FAMILY: &str = "templates";

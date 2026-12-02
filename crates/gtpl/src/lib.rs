//! Bundled content and definition registries.

pub mod agent_model;
pub mod rule_digest;
pub mod rule_normalization;
pub mod sync;

/// Family key shared by routing and native work admission.
pub const ROUTE_FAMILY: &str = "templates";

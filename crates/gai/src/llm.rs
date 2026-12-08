//! The local LLM: readiness of the embedding provider and the startup check.

pub mod readiness;
pub mod startup;
pub(crate) mod embed_transport;
pub(crate) mod status;

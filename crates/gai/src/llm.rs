//! The local LLM: readiness of the embedding provider and the startup check.

pub(crate) mod embed;
pub(crate) mod embed_cache;
pub(crate) mod embed_transport;
pub mod readiness;
pub mod startup;
pub(crate) mod status;

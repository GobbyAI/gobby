//! Tool result offload: the configuration, decision and storage helpers of Python's
//! `gobby.mcp_proxy.services.result_offload`, shared by the gateway's completion step.

pub mod config;
pub mod envelope;
#[cfg(all(feature = "postgres-pool", feature = "search"))]
pub mod store;

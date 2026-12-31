//! Local setup and release handling for standalone nodes.

pub mod binaries;
pub mod config;
#[cfg(unix)]
pub mod operator_paths;
pub mod readiness;
pub mod release;
pub mod service;

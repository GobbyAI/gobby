//! The deployment identity Python derives from the resolved Gobby data root
//! (`src/gobby/deployment.py:10-30`), byte for byte, and the keys the successor fence uses.

use std::path::Path;

/// The advisory-key purpose of the agent-terminal transition fence (`runner_gate.py:44`).
pub const TERMINAL_FENCE_PURPOSE: &str = "agent-terminal-transition";

/// The first 16 hex characters of the SHA-256 of the resolved home's text.
pub fn deployment_token(_home: &Path) -> String {
    String::new()
}

/// The signed PostgreSQL advisory-lock key for one deployment purpose.
pub fn deployment_advisory_key(_purpose: &str, _token: &str) -> i64 {
    0
}

/// The deployment's agent-terminal transition fence key.
pub fn terminal_fence_key(_token: &str) -> i64 {
    0
}

/// The `application_name` prefix of the deployment's hub connections (`runner_gate.py:153`).
pub fn hub_application_prefix(_token: &str) -> String {
    String::new()
}

#[cfg(test)]
#[path = "deployment/tests.rs"]
mod tests;

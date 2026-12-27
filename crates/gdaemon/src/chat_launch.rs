//! Launch inputs shared by chat preparation and the Claude history retry.

use gobby_chat::hosts::launch::{LaunchHistory, SandboxSnapshot};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::postgres_pool::Pool;
use serde_json::Value;

/// Read history for a prepared target. The storage reader is not wired yet.
pub async fn load_launch_history(
    _pool: &Pool,
    _target: &TurnIdentity,
    _source_session_id: Option<&str>,
) -> LaunchHistory {
    LaunchHistory::Unreadable
}

/// Resolve the stored sandbox policy. Refuse launch until the resolver is wired.
pub fn resolve_sandbox_snapshot(
    _policy_hash: &str,
    _stored: Result<Option<&Value>, &str>,
) -> Result<SandboxSnapshot, &'static str> {
    Err("Chat sandbox policy is unavailable")
}

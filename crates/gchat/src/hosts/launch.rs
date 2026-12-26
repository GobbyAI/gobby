//! Inputs resolved by the chat router before it starts a provider.
use std::path::PathBuf;

use serde_json::Value;

use crate::wire::HistoryMessage;
use crate::ws_config::ChatMode;

pub struct ProviderLaunch {
    pub cwd: PathBuf,
    pub workspace_generation: u64,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub permission_mode: ChatMode,
    pub sandbox: SandboxSnapshot,
    pub daemon_port: u16,
    pub websocket_port: u16,
    pub provider_resume_id: Option<String>,
    pub session_ref: Option<String>,
    pub source_session_id: Option<String>,
    pub history: LaunchHistory,
    pub system_prompt_override: Option<String>,
    pub agy_hook_proof: Option<AgyHookProof>,
}

/// The policy pinned when the chat session was created.
pub struct SandboxSnapshot {
    pub policy_hash: String,
    pub policy: SandboxPolicy,
}

pub enum SandboxPolicy {
    Disabled,
    Enabled(Value),
}

pub enum LaunchHistory {
    None,
    Loaded(Vec<HistoryMessage>),
    /// The host still owes history on a later attempt.
    Unreadable,
}

/// AGY launch authority is unavailable until the daemon launch owner can issue it.
#[non_exhaustive]
pub enum AgyHookProof {}

//! Effects the Claude host needs beyond the shared launch value.
use std::path::{Path, PathBuf};

use gobby_core::acp::{ChildEnvironment, SandboxPrepare};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use crate::hosts::launch::{LaunchHistory, ProviderLaunch};
use crate::ws_turn::TurnIdentity;

/// Inputs for one Claude process. It holds prompt text and an environment, so it has no
/// `Debug` implementation.
pub struct ClaudeProcess {
    pub cli_path: PathBuf,
    /// Prepares every process of a chat whose pinned policy is enabled. Without it such a
    /// chat does not start.
    pub sandbox_prepare: Option<SandboxPrepare>,
    pub parent_env: ChildEnvironment,
    pub env_overrides: ChildEnvironment,
    pub required_env: ChildEnvironment,
    /// The one settings file the CLI loads. The host refuses it when it holds a hook or
    /// anything that allows a tool.
    pub settings: Option<PathBuf>,
    /// The lists a sandbox in the settings file must hold.
    pub sandbox_lists: Option<SandboxLists>,
    pub mcp_servers: Value,
    pub system_prompt: String,
    pub current_branch: Option<String>,
    pub worktree_path: Option<String>,
}

/// What Gobby resolved for the sandbox of one launch, as its renderer writes it to the
/// settings file. The host refuses empty deny lists, so they always name the protected paths.
#[derive(Clone)]
pub struct SandboxLists {
    pub deny_read: Vec<String>,
    pub deny_write: Vec<String>,
    pub allow_write: Vec<String>,
    pub allowed_domains: Vec<String>,
}

/// The context queue as first read, and what is left of it after the latest answer.
#[derive(Clone)]
pub struct StagedContext {
    pub stored: Vec<Value>,
    pub rest: Vec<Value>,
}

pub trait ClaudePort: Send + Sync {
    fn process<'a>(
        &'a self,
        target: &'a TurnIdentity,
        launch: &'a ProviderLaunch,
    ) -> BoxFut<'a, Result<ClaudeProcess, String>>;

    /// Read history again after the launch value could not hold it.
    fn history<'a>(
        &'a self,
        target: &'a TurnIdentity,
        source_session_id: Option<&'a str>,
    ) -> BoxFut<'a, LaunchHistory>;

    /// Fit queued context, then `owed`, then `parts` to one answer. Reads the stored queue
    /// only without `staged`, and never writes it. An unpaged entry that is already queued is
    /// not queued again.
    fn page<'a>(
        &'a self,
        target: &'a TurnIdentity,
        staged: Option<&'a StagedContext>,
        owed: &'a [Value],
        parts: Vec<String>,
    ) -> BoxFut<'a, Result<(Option<String>, StagedContext), String>>;

    /// Store the rest. An entry that was added since the queue was read survives.
    fn commit<'a>(
        &'a self,
        target: &'a TurnIdentity,
        staged: &'a StagedContext,
    ) -> BoxFut<'a, Result<(), String>>;

    fn transcript<'a>(
        &'a self,
        target: &'a TurnIdentity,
        path: &'a Path,
    ) -> BoxFut<'a, Result<(), String>>;

    /// Whether a running process can change from one model to the other.
    fn same_endpoint(&self, from: Option<&str>, to: &str) -> bool;

    fn context_window(&self, model: &str) -> Option<u64>;
}

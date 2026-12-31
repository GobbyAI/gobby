//! Effects the Claude host needs beyond the shared launch value.
use std::path::{Path, PathBuf};

use gobby_core::acp::{ChildEnvironment, SandboxPrepare, SupervisorCommand};
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use crate::hosts::launch::{LaunchHistory, ProviderLaunch};
use crate::ws_turn::TurnIdentity;

/// Inputs for one Claude process. It holds prompt text and an environment, so it has no
/// `Debug` implementation.
pub struct ClaudeProcess {
    pub cli_path: PathBuf,
    pub supervisor: SupervisorCommand,
    /// Without it the CLI chooses its own model.
    pub model: Option<PreparedModel>,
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

/// A model a chat can run on. It has no `Debug` implementation, so its endpoint's identity
/// stays out of logs.
#[derive(Clone, PartialEq, Eq)]
pub struct PreparedModel {
    /// The name the CLI is given, never an endpoint selector.
    pub name: String,
    /// `None` for a plain model.
    pub endpoint: Option<PreparedEndpoint>,
}

/// The generation endpoint that serves a model.
#[derive(Clone, PartialEq, Eq)]
pub struct PreparedEndpoint {
    /// Changes with the endpoint, its address, protocol or key. Never stored or logged.
    pub identity: u64,
    /// Whether the endpoint is a server on this machine, whose context limit can be observed.
    pub is_local: bool,
    /// The observed context limit.
    pub limit: Option<u64>,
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

/// One answer, and what waits after it.
pub struct Paged {
    pub text: Option<String>,
    pub context: StagedContext,
    /// How many entries of `context.rest` each given part left, in the order of the parts.
    pub waiting: Vec<usize>,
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

    /// Whether this text can reach Claude at all, in one answer or in pages. It depends on the
    /// text alone, so what is refused once is always refused.
    fn deliverable(&self, text: &str) -> bool;

    /// The daemon's write lease as it is now. An error when the daemon holds none.
    fn lease(&self) -> Result<FenceCapture, String>;

    /// Fit queued context, then `owed`, then `parts` to one answer. Reads the stored queue
    /// only without `staged`, and never writes it. An unpaged entry that is already queued is
    /// not queued again.
    fn page<'a>(
        &'a self,
        target: &'a TurnIdentity,
        staged: Option<&'a StagedContext>,
        owed: &'a [Value],
        parts: Vec<String>,
    ) -> BoxFut<'a, Result<Paged, String>>;

    /// Store the rest, but only under `lease`. An entry that was added since the queue was
    /// read survives.
    fn commit<'a>(
        &'a self,
        target: &'a TurnIdentity,
        lease: &'a FenceCapture,
        staged: &'a StagedContext,
    ) -> BoxFut<'a, Result<(), String>>;

    /// Store where the CLI keeps the transcript of its session `provider_session_id`.
    fn transcript<'a>(
        &'a self,
        target: &'a TurnIdentity,
        provider_session_id: &'a str,
        path: &'a Path,
    ) -> BoxFut<'a, Result<(), String>>;

    /// Make a model ready for the chat, or refuse it. A model server may load it first, which
    /// can take minutes. Dropping the call ends the wait.
    fn prepare<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<PreparedModel, String>>;

    /// The identity a preparation of the selected `model` would give its endpoint now. `None`
    /// when the endpoint was removed or is forbidden. It asks no server and opens no key.
    fn endpoint_identity(&self, model: &str) -> Option<u64>;

    fn context_window<'a>(&'a self, model: &'a PreparedModel) -> BoxFut<'a, Option<u64>>;
}

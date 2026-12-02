//! Long-lived provider clients and their process-edge contracts.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

pub type ChildEnvironment = BTreeMap<OsString, OsString>;
pub type CallbackFuture<T> = Pin<Box<dyn Future<Output = Result<T, CallbackError>> + Send>>;
pub type PreToolCallback =
    Arc<dyn Fn(PreToolRequest) -> CallbackFuture<Option<PreToolDecision>> + Send + Sync>;
pub type AfterProcessSpawned = Arc<dyn Fn() -> CallbackFuture<()> + Send + Sync>;
pub type SandboxPrepare =
    Arc<dyn Fn(SandboxRequest) -> CallbackFuture<SandboxLaunch> + Send + Sync>;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct CallbackError(pub String);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("provider launch failed: {0}")]
    Launch(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("protocol error {code}: {message}")]
    Protocol { code: i64, message: String },
    #[error("{0}")]
    Timeout(String),
    #[error("unsupported provider operation: {0}")]
    Unsupported(String),
    #[error("provider operation refused: {0}")]
    Refused(String),
    #[error("{0}")]
    UnexpectedEof(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionId(pub String);

pub struct PreToolRequest {
    pub tool_name: String,
    pub tool_input: Value,
    pub tool_use_id: Option<String>,
}

pub enum PreToolDecision {
    Allow { private_payload: Option<Value> },
    Deny { reason: Option<String> },
}

pub struct SandboxOptions {
    pub policy: Value,
    pub run_id: Option<String>,
}

pub struct SandboxRequest {
    pub options: SandboxOptions,
    pub provider: String,
    pub workspace: PathBuf,
    pub prompt_file: Option<PathBuf>,
    pub daemon_port: u16,
    pub websocket_port: u16,
    pub api_base: Option<String>,
    pub argv: Vec<OsString>,
    pub env: ChildEnvironment,
}

pub struct SandboxLaunch {
    pub argv: Vec<OsString>,
    pub environment_overlay: ChildEnvironment,
    pub cleanup: Box<dyn FnOnce() + Send>,
}

pub struct SupervisorCommand {
    pub executable: PathBuf,
    pub dispatch_arg: OsString,
}

pub struct AcpLaunchOptions {
    pub cli_name: String,
    pub display_name: String,
    pub cli_path: Option<PathBuf>,
    pub base_args: Vec<OsString>,
    pub extra_args: Vec<OsString>,
    pub base_env: ChildEnvironment,
    pub env_overrides: ChildEnvironment,
    pub required_env: ChildEnvironment,
    pub cwd: PathBuf,
    pub roots: Vec<PathBuf>,
    pub additional_directories: Vec<PathBuf>,
    pub session_id: Option<SessionId>,
    pub request_timeout: Duration,
    pub prompt_timeout: Option<Duration>,
    pub protocol_version: u32,
    pub auto_session: bool,
    pub supports_cached_auth: bool,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub purpose: String,
    pub sandbox: Option<SandboxOptions>,
    pub supervisor: SupervisorCommand,
}

#[derive(Default)]
pub struct AcpCallbacks {
    pub pre_tool: Option<PreToolCallback>,
    pub after_process_spawned: Option<AfterProcessSpawned>,
    pub sandbox_prepare: Option<SandboxPrepare>,
}

pub enum PromptInput {
    Text(String),
    Blocks(Vec<Value>),
}

#[derive(Debug, PartialEq)]
pub enum AcpEvent {
    Error { message: String, code: Option<i64> },
    Result { stats: Value },
    ToolCall(Value),
    ToolResult(Value),
    Provider { event_type: String, data: Value },
}

pub struct AcpClient;
pub struct AcpPrompt;

impl AcpClient {
    pub async fn start(
        _options: AcpLaunchOptions,
        _callbacks: AcpCallbacks,
    ) -> Result<Self, ClientError> {
        Err(ClientError::Launch("ACP client is unavailable".into()))
    }

    pub async fn create_session(&mut self, _cwd: Option<PathBuf>) -> Result<Value, ClientError> {
        Err(ClientError::Unsupported("session/new".into()))
    }

    pub async fn load_session(
        &mut self,
        _session_id: &SessionId,
        _cwd: Option<PathBuf>,
    ) -> Result<Value, ClientError> {
        Err(ClientError::Unsupported("session/load".into()))
    }

    pub async fn session_request(
        &mut self,
        method: &str,
        _params: Value,
    ) -> Result<Value, ClientError> {
        Err(ClientError::Unsupported(method.into()))
    }

    pub fn session_id(&self) -> Option<&SessionId> {
        None
    }

    pub fn session_capabilities(&self) -> Value {
        Value::Null
    }

    pub async fn send(
        &mut self,
        _input: PromptInput,
        _pre_tool: Option<PreToolCallback>,
    ) -> Result<AcpPrompt, ClientError> {
        Err(ClientError::Unsupported("session/prompt".into()))
    }

    pub async fn cancel(&mut self) -> Result<(), ClientError> {
        Err(ClientError::Unsupported("session/cancel".into()))
    }

    pub async fn stop(&mut self) {}
}

impl AcpPrompt {
    pub async fn next(&mut self) -> Option<Result<AcpEvent, ClientError>> {
        None
    }
}

/// Private host dispatch for the independent watchdog.
pub fn supervisor_main(_endpoint: &std::ffi::OsStr) -> Result<i32, ClientError> {
    Err(ClientError::Launch("ACP supervisor is unavailable".into()))
}

#[cfg(test)]
mod contracts;
#[cfg(test)]
mod diagnostics;

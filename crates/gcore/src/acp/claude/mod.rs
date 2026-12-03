//! Claude stream-json client contract.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

use super::{CallbackFuture, ChildEnvironment, ClientError, PromptInput, SandboxLaunch, SessionId};

#[derive(Default)]
pub struct ClaudeLaunchOptions {
    pub cli_path: Option<PathBuf>,
    pub cwd: PathBuf,
    pub prepared_launch: Option<SandboxLaunch>,
    pub parent_env: ChildEnvironment,
    pub env_overrides: ChildEnvironment,
    pub required_env: ChildEnvironment,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub system_prompt: Option<String>,
    pub allowed_tools: Vec<String>,
    pub permission_mode: Option<String>,
    pub mcp_servers: Option<Value>,
    pub settings: Option<PathBuf>,
    pub setting_sources: Vec<String>,
    pub hooks: Option<Value>,
    pub resume: Option<SessionId>,
    pub continue_conversation: bool,
    pub include_partial_messages: bool,
    pub max_buffer_size: Option<usize>,
}

#[derive(Debug, PartialEq)]
pub enum ClaudeControlRequest {
    Permission(Value),
    Hook(Value),
    Mcp(Value),
}

pub type ClaudeControlCallback =
    Arc<dyn Fn(ClaudeControlRequest) -> CallbackFuture<Value> + Send + Sync>;

#[derive(Default)]
pub struct ClaudeCallbacks {
    pub control: Option<ClaudeControlCallback>,
}

#[derive(Debug, PartialEq)]
pub enum ClaudeEvent {
    System(Value),
    Assistant(Value),
    User(Value),
    Partial(Value),
    Result(Value),
    Provider { kind: String, data: Value },
}

pub struct ClaudeClient;

impl ClaudeClient {
    pub async fn connect(
        _options: ClaudeLaunchOptions,
        _callbacks: ClaudeCallbacks,
    ) -> Result<Self, ClientError> {
        Err(unimplemented_client())
    }

    pub async fn query(&mut self, _prompt: PromptInput) -> Result<(), ClientError> {
        Err(unimplemented_client())
    }

    pub async fn receive(&self) -> Option<Result<ClaudeEvent, ClientError>> {
        None
    }

    pub async fn interrupt(&self) -> Result<(), ClientError> {
        Err(unimplemented_client())
    }

    pub async fn set_model(&self, _model: Option<&str>) -> Result<(), ClientError> {
        Err(unimplemented_client())
    }

    pub async fn set_permission_mode(&self, _mode: &str) -> Result<(), ClientError> {
        Err(unimplemented_client())
    }

    pub async fn disconnect(&self) -> Result<(), ClientError> {
        Err(unimplemented_client())
    }
}

fn unimplemented_client() -> ClientError {
    ClientError::Unsupported("Claude stream-json client".into())
}

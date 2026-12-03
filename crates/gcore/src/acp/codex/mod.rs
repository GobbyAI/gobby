//! Codex app-server JSON-RPC client.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

use super::{CallbackFuture, ChildEnvironment, ClientError, SessionId};

#[cfg(test)]
mod deadlines;

#[derive(Default)]
pub struct CodexLaunchOptions {
    pub command: PathBuf,
    pub global_args: Vec<OsString>,
    pub config_overrides: Vec<OsString>,
    pub enabled_features: Vec<OsString>,
    pub disabled_features: Vec<OsString>,
    pub parent_env: ChildEnvironment,
    pub env_overrides: ChildEnvironment,
    pub experimental_api: bool,
}

pub type CodexRequestCallback = Arc<dyn Fn(Value) -> CallbackFuture<Value> + Send + Sync>;
pub type CodexApprovalCallback = Arc<dyn Fn(String, Value) -> CallbackFuture<Value> + Send + Sync>;
pub type CodexNotificationCallback =
    Arc<dyn Fn(CodexNotification) -> CallbackFuture<()> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodexSubscription(u64);

#[derive(Default)]
pub struct CodexCallbacks {
    pub requests: BTreeMap<String, CodexRequestCallback>,
    pub approval: Option<CodexApprovalCallback>,
    pub notification: Option<CodexNotificationCallback>,
}

#[derive(Default)]
pub struct CodexThreadOptions {
    pub cwd: Option<PathBuf>,
    pub terminal_context: Option<Value>,
    pub model: Option<String>,
    pub approval_policy: Option<String>,
    pub sandbox: Option<String>,
    pub ephemeral: bool,
    pub dynamic_tools: Option<Vec<Value>>,
    pub experimental_raw_events: bool,
}

#[derive(Default)]
pub struct CodexTurnOptions {
    pub prompt: String,
    pub images: Vec<String>,
    pub context_prefix: Option<String>,
    pub effort: Option<String>,
    pub config_overrides: serde_json::Map<String, Value>,
}

#[derive(Debug, PartialEq)]
pub struct CodexThread {
    pub id: SessionId,
    pub preview: String,
    pub model_provider: String,
    pub created_at: i64,
    pub path: Option<String>,
    pub ephemeral: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Error,
}

#[derive(Debug, PartialEq)]
pub struct CodexTurn {
    pub id: String,
    pub thread_id: SessionId,
    pub status: String,
    pub items: Vec<Value>,
    pub error: Option<Value>,
}

#[derive(Debug, PartialEq)]
pub struct CodexNotification {
    pub method: String,
    pub params: Value,
}

pub struct CodexClient;
pub struct CodexRun {
    turn: CodexTurn,
}

impl CodexClient {
    pub async fn connect(
        _options: CodexLaunchOptions,
        _callbacks: CodexCallbacks,
    ) -> Result<Self, ClientError> {
        Err(unimplemented_client())
    }

    pub fn state(&self) -> CodexConnectionState {
        CodexConnectionState::Disconnected
    }

    pub fn add_notification_handler(
        &self,
        _method: &str,
        _handler: CodexNotificationCallback,
    ) -> CodexSubscription {
        CodexSubscription(0)
    }

    pub fn remove_notification_handler(&self, _subscription: CodexSubscription) {}

    pub fn register_approval_handler(&self, _handler: CodexApprovalCallback) {}

    pub fn register_request_handler(&self, _method: &str, _handler: CodexRequestCallback) {}

    pub fn remove_request_handler(&self, _method: &str) {}

    pub async fn start_thread(
        &self,
        _options: CodexThreadOptions,
    ) -> Result<CodexThread, ClientError> {
        Err(unimplemented_client())
    }

    pub async fn resume_thread(&self, _id: &SessionId) -> Result<CodexThread, ClientError> {
        Err(unimplemented_client())
    }

    pub async fn list_threads(
        &self,
        _cursor: Option<&str>,
        _limit: usize,
    ) -> Result<(Vec<CodexThread>, Option<String>), ClientError> {
        Err(unimplemented_client())
    }

    pub async fn archive_thread(&self, _id: &SessionId) -> Result<(), ClientError> {
        Err(unimplemented_client())
    }

    pub async fn list_models(
        &self,
        _limit: usize,
        _include_hidden: bool,
    ) -> Result<Vec<Value>, ClientError> {
        Err(unimplemented_client())
    }

    pub async fn run_turn(
        &self,
        _thread_id: &SessionId,
        _options: CodexTurnOptions,
    ) -> Result<CodexRun, ClientError> {
        Err(unimplemented_client())
    }

    pub async fn start_turn(
        &self,
        _thread_id: &SessionId,
        _options: CodexTurnOptions,
    ) -> Result<CodexTurn, ClientError> {
        Err(unimplemented_client())
    }

    pub async fn interrupt_turn(
        &self,
        _thread_id: &SessionId,
        _turn_id: &str,
    ) -> Result<(), ClientError> {
        Err(unimplemented_client())
    }

    pub async fn login_with_api_key(&self, _api_key: &str) -> Result<Value, ClientError> {
        Err(unimplemented_client())
    }

    pub async fn account_status(&self) -> Result<Value, ClientError> {
        Err(unimplemented_client())
    }

    pub async fn stop(&self) -> Result<(), ClientError> {
        Err(unimplemented_client())
    }
}

impl CodexRun {
    pub fn turn(&self) -> &CodexTurn {
        &self.turn
    }

    pub async fn next(&mut self) -> Option<Result<CodexNotification, ClientError>> {
        None
    }

    pub async fn cancel(&mut self) -> Result<(), ClientError> {
        Err(unimplemented_client())
    }
}

fn unimplemented_client() -> ClientError {
    ClientError::Unsupported("Codex app-server client".into())
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
enum CodexClock {
    Response,
    ForcedClose,
    CancelledTurn,
    EventPoll,
}

#[cfg(test)]
async fn wait_for<T>(
    _clock: CodexClock,
    pending_operation: impl Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    Ok(pending_operation.await)
}

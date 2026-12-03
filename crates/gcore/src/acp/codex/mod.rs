//! Codex app-server JSON-RPC client (`src/gobby/adapters/codex_impl/`).

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::process::Child;
use tokio::task::JoinHandle;

use super::claude::terminate;
use super::content::{py_str, truthy};
use super::diagnostics::{credential_values, diagnostic_excerpt, redact};
use super::launch::{AGENT_TOKEN, env_get, remove_key, resolve_executable, set_key};
use super::transport::{StderrDrain, Writer};
use super::{CallbackFuture, ChildEnvironment, ClientError, SessionId};
use rpc::{Shared, lock};

#[cfg(test)]
mod deadlines;
mod notifications;
mod rpc;
mod run;

pub use run::CodexRun;

/// `SubprocessStderrDrain.wait_finished` and `compact_stderr` (`subprocess_stderr.py:17,119`).
const STDERR_GRACE: Duration = Duration::from_millis(100);
const STDERR_TAIL: usize = 300;

#[derive(Default)]
pub struct CodexLaunchOptions {
    /// The Codex executable; empty means `codex` on the child's `PATH`.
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

#[derive(Clone, Debug, PartialEq)]
pub struct CodexNotification {
    pub method: String,
    pub params: Value,
}

/// A connected `codex app-server`.
pub struct CodexClient {
    shared: Arc<Shared>,
    child: tokio::sync::Mutex<Child>,
    stderr: StderrDrain,
    reader: Mutex<Option<JoinHandle<()>>>,
    stopped: tokio::sync::OnceCell<()>,
}

impl CodexClient {
    /// Spawn `codex app-server` and complete the `initialize` handshake
    /// (`client_lifecycle.py:21-106`). Dropping the future kills the child.
    pub async fn connect(
        options: CodexLaunchOptions,
        callbacks: CodexCallbacks,
    ) -> Result<Self, ClientError> {
        let mut env = options.parent_env.clone();
        for (key, value) in &options.env_overrides {
            set_key(&mut env, key.clone(), value.clone());
        }
        // Collected before the token goes, so that its value is redacted too.
        let credentials = credential_values(&env);
        remove_key(&mut env, AGENT_TOKEN);
        // Installed Codex hooks must not register nested daemon sessions.
        set_key(&mut env, "GOBBY_HOOKS_DISABLED".into(), "1".into());

        let program = Some(options.command.as_os_str())
            .filter(|program| !program.is_empty())
            .unwrap_or(OsStr::new("codex"));
        let cwd = std::env::current_dir().unwrap_or_default();
        let program = resolve_executable(program, &cwd, env_get(&env, "PATH"));
        let mut command = tokio::process::Command::new(program);
        command.args(&options.global_args).arg("app-server");
        for (flag, values) in [
            ("-c", &options.config_overrides),
            ("--enable", &options.enabled_features),
            ("--disable", &options.disabled_features),
        ] {
            for value in values {
                command.arg(flag).arg(value);
            }
        }
        let spawned = command
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child =
            spawned.map_err(|error| start_failure(&error.to_string(), &[], &credentials))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(start_failure("stdio was not piped", &[], &credentials));
        };
        let shared = Arc::new(Shared::new(Writer::new(stdin), callbacks, credentials));
        let client = Self {
            reader: Mutex::new(Some(tokio::spawn(rpc::read(shared.clone(), stdout)))),
            shared,
            child: tokio::sync::Mutex::new(child),
            stderr: StderrDrain::start(stderr),
            stopped: tokio::sync::OnceCell::new(),
        };
        if let Err(error) = client.initialize(options.experimental_api).await {
            client.stderr.wait_finished(STDERR_GRACE).await;
            let error = start_failure(
                &error.to_string(),
                &client.stderr.snapshot(),
                &client.shared.credentials,
            );
            client.stop().await?;
            return Err(error);
        }
        client.shared.connected();
        Ok(client)
    }

    async fn initialize(&self, experimental_api: bool) -> Result<(), ClientError> {
        let mut params = json!({"clientInfo": {
            "name": "gobby-daemon",
            "title": "Gobby Daemon",
            "version": "0.1.0",
        }});
        if experimental_api {
            params["capabilities"] = json!({"experimentalApi": true});
        }
        self.shared.request("initialize", params).await?;
        self.shared
            .send(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}))
            .await
    }

    pub fn state(&self) -> CodexConnectionState {
        self.shared.state()
    }

    /// Call `handler` for each `method` notification, after the global callback and
    /// earlier subscribers. Callbacks run before the next frame is read, so one that
    /// awaits a request on this client blocks its own reply; spawn such work instead.
    pub fn add_notification_handler(
        &self,
        method: &str,
        handler: CodexNotificationCallback,
    ) -> CodexSubscription {
        let mut handlers = lock(&self.shared.handlers);
        let id = handlers.next_subscription;
        handlers.next_subscription += 1;
        handlers
            .subscriptions
            .push((id, method.to_owned(), handler));
        CodexSubscription(id)
    }

    pub fn remove_notification_handler(&self, subscription: CodexSubscription) {
        lock(&self.shared.handlers)
            .subscriptions
            .retain(|(id, _, _)| *id != subscription.0);
    }

    /// Answer server requests that have no exact handler.
    pub fn register_approval_handler(&self, handler: CodexApprovalCallback) {
        lock(&self.shared.handlers).approval = Some(handler);
    }

    pub fn register_request_handler(&self, method: &str, handler: CodexRequestCallback) {
        lock(&self.shared.handlers)
            .requests
            .insert(method.to_owned(), handler);
    }

    pub fn remove_request_handler(&self, method: &str) {
        lock(&self.shared.handlers).requests.remove(method);
    }

    pub async fn start_thread(
        &self,
        options: CodexThreadOptions,
    ) -> Result<CodexThread, ClientError> {
        let cwd = options
            .cwd
            .as_ref()
            .map(|cwd| cwd.to_string_lossy().into_owned())
            .filter(|cwd| !cwd.is_empty());
        let sandbox = options.sandbox.map(|sandbox| match sandbox.as_str() {
            "readOnly" => "read-only".into(),
            "workspaceWrite" => "workspace-write".into(),
            "dangerFullAccess" => "danger-full-access".into(),
            _ => sandbox,
        });
        let mut params = Map::new();
        for (key, value) in [
            ("cwd", cwd.clone()),
            ("model", options.model),
            ("approvalPolicy", options.approval_policy),
            ("sandbox", sandbox),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                params.insert(key.into(), value.into());
            }
        }
        if options.ephemeral {
            params.insert("ephemeral".into(), true.into());
        }
        if let Some(tools) = options.dynamic_tools {
            params.insert("dynamicTools".into(), tools.into());
        }
        if options.experimental_raw_events {
            params.insert("experimentalRawEvents".into(), true.into());
        }

        let terminal_context = match options.terminal_context {
            Some(Value::Object(context)) if !context.is_empty() => Some(context),
            _ => None,
        };
        let _expected = terminal_context.clone().map(|context| ExpectedThread {
            shared: &self.shared,
            id: lock(&self.shared.context).expect_thread(cwd.clone(), context),
        });
        let result = self.shared.request("thread/start", params.into()).await?;
        let data = &result["thread"];
        let thread = thread(data, "");
        self.remember_cwd(&thread.id, &[&result["cwd"], &data["cwd"]], cwd);
        if let Some(context) = terminal_context.filter(|_| !thread.id.0.is_empty()) {
            lock(&self.shared.context)
                .terminal_contexts
                .insert(thread.id.0.clone(), context);
        }
        Ok(thread)
    }

    pub async fn resume_thread(&self, id: &SessionId) -> Result<CodexThread, ClientError> {
        let params = json!({"threadId": id.0});
        let result = self.shared.request("thread/resume", params).await?;
        let data = &result["thread"];
        let thread = thread(data, &id.0);
        self.remember_cwd(&thread.id, &[&result["cwd"], &data["cwd"]], None);
        Ok(thread)
    }

    pub async fn list_threads(
        &self,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<CodexThread>, Option<String>), ClientError> {
        let mut params = json!({"limit": limit});
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            params["cursor"] = cursor.into();
        }
        let result = self.shared.request("thread/list", params).await?;
        let mut threads = Vec::new();
        for item in result["data"].as_array().into_iter().flatten() {
            // Python leaves `path` unset for listed threads (`client_api.py:152-159`).
            let thread = CodexThread {
                path: None,
                ..thread(item, "")
            };
            self.remember_cwd(&thread.id, &[&item["cwd"]], None);
            threads.push(thread);
        }
        Ok((threads, result["nextCursor"].as_str().map(str::to_owned)))
    }

    pub async fn archive_thread(&self, id: &SessionId) -> Result<(), ClientError> {
        let params = json!({"threadId": id.0});
        self.shared.request("thread/archive", params).await?;
        lock(&self.shared.context).cwds.remove(&id.0);
        Ok(())
    }

    /// Every model, following pages until they end or a cursor repeats.
    pub async fn list_models(
        &self,
        limit: usize,
        include_hidden: bool,
    ) -> Result<Vec<Value>, ClientError> {
        let mut models = Vec::new();
        let mut seen = HashSet::new();
        let mut params = json!({"limit": limit, "includeHidden": include_hidden});
        loop {
            let mut result = self.shared.request("model/list", params.clone()).await?;
            if let Some(Value::Array(page)) = result.get_mut("data").map(Value::take) {
                models.extend(page.into_iter().filter(Value::is_object));
            }
            let next = &result["nextCursor"];
            if !truthy(next) {
                return Ok(models);
            }
            let cursor = py_str(next);
            params["cursor"] = cursor.clone().into();
            if !seen.insert(cursor) {
                log::warn!("Codex model/list repeated a cursor; stopping pagination");
                return Ok(models);
            }
        }
    }

    /// Start a turn and stream its events until it ends.
    pub async fn run_turn(
        &self,
        thread_id: &SessionId,
        options: CodexTurnOptions,
    ) -> Result<CodexRun, ClientError> {
        // Queued before the request, since events can overtake its reply.
        let events = self.shared.queue_run(&thread_id.0);
        let turn = self.start_turn(thread_id, options).await?;
        Ok(CodexRun::new(self.shared.clone(), turn, events))
    }

    pub async fn start_turn(
        &self,
        thread_id: &SessionId,
        options: CodexTurnOptions,
    ) -> Result<CodexTurn, ClientError> {
        let prompt = options.prompt.clone();
        lock(&self.shared.context)
            .pending_prompts
            .insert(thread_id.0.clone(), prompt.clone());
        let params = turn_params(thread_id, options);
        let mut result = match self.shared.request("turn/start", params).await {
            Ok(result) => result,
            Err(error) => {
                lock(&self.shared.context)
                    .pending_prompts
                    .remove(&thread_id.0);
                return Err(error);
            }
        };
        let mut turn = result.get_mut("turn").map(Value::take).unwrap_or_default();
        let id = string(&turn["id"], "");
        if !id.is_empty() {
            lock(&self.shared.context)
                .prompts
                .insert(id.clone(), prompt);
        }
        let items = match turn.get_mut("items").map(Value::take) {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        };
        Ok(CodexTurn {
            id,
            thread_id: thread_id.clone(),
            status: string(&turn["status"], "inProgress"),
            items,
            error: turn
                .get_mut("error")
                .map(Value::take)
                .filter(|error| !error.is_null()),
        })
    }

    pub async fn interrupt_turn(
        &self,
        thread_id: &SessionId,
        turn_id: &str,
    ) -> Result<(), ClientError> {
        run::interrupt(&self.shared, &thread_id.0, turn_id).await
    }

    pub async fn login_with_api_key(&self, api_key: &str) -> Result<Value, ClientError> {
        let params = json!({"type": "apiKey", "apiKey": api_key});
        self.shared
            .request("account/login/start", params)
            .await
            .map_err(|error| match error {
                // A refusal may quote the key back.
                ClientError::Protocol { code, message } => ClientError::Protocol {
                    code,
                    message: redact(&message, &[api_key]),
                },
                other => other,
            })
    }

    pub async fn account_status(&self) -> Result<Value, ClientError> {
        self.shared.request("account/status", json!({})).await
    }

    /// Fail pending requests, stop the reader and handlers, then terminate and reap
    /// the child (`client_lifecycle.py:109-165`). Concurrent callers wait for the same
    /// teardown; a cancelled call leaves it for the next caller.
    pub async fn stop(&self) -> Result<(), ClientError> {
        self.stopped.get_or_init(|| self.teardown()).await;
        Ok(())
    }

    /// Every step tolerates a repeat after a cancelled call.
    async fn teardown(&self) {
        self.shared.disconnect();
        let reader = lock(&self.reader).take();
        if let Some(reader) = reader {
            reader.abort();
            let _ = reader.await;
        }
        if let Some(mut tasks) = self.shared.take_tasks() {
            tasks.shutdown().await;
        }
        let mut child = self.child.lock().await;
        if matches!(child.try_wait(), Ok(None)) {
            terminate(&mut child);
            if wait_for(CodexClock::ForcedClose, child.wait())
                .await
                .is_err()
            {
                // Python kills here without reaping; the native client also reaps.
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
        }
        self.stderr.stop();
        self.shared.writer.close().await;
    }

    fn remember_cwd(&self, id: &SessionId, reported: &[&Value], requested: Option<String>) {
        let cwd = reported
            .iter()
            .find(|cwd| truthy(cwd))
            .map_or(requested, |cwd| cwd.as_str().map(str::to_owned));
        if let Some(cwd) = cwd {
            lock(&self.shared.context).cwds.insert(id.0.clone(), cwd);
        }
    }
}

impl Drop for CodexClient {
    fn drop(&mut self) {
        self.shared.disconnect();
        if let Some(reader) = lock(&self.reader).take() {
            reader.abort();
        }
        drop(self.shared.take_tasks());
        self.stderr.stop();
    }
}

/// Withdraws a terminal context that no `thread/started` claimed.
struct ExpectedThread<'a> {
    shared: &'a Shared,
    id: u64,
}

impl Drop for ExpectedThread<'_> {
    fn drop(&mut self) {
        lock(&self.shared.context).forget_expected_thread(self.id);
    }
}

/// `Failed to start Codex app-server: {error}; stderr: {tail}`, redacted before the
/// tail is cut so that no partial credential survives.
fn start_failure(error: &str, stderr: &[u8], credentials: &[String]) -> ClientError {
    let mut detail = redact(error, credentials);
    let stderr = redact(&String::from_utf8_lossy(stderr), credentials);
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        let tail = diagnostic_excerpt(stderr, credentials, STDERR_TAIL, true);
        let cut = if tail.len() < stderr.len() { "..." } else { "" };
        detail = format!("{detail}; stderr: {cut}{tail}");
    }
    ClientError::Launch(format!("Failed to start Codex app-server: {detail}"))
}

fn string(value: &Value, default: &str) -> String {
    value.as_str().unwrap_or(default).to_owned()
}

fn thread(data: &Value, default_id: &str) -> CodexThread {
    CodexThread {
        id: SessionId(string(&data["id"], default_id)),
        preview: string(&data["preview"], ""),
        model_provider: string(&data["modelProvider"], "openai"),
        created_at: data["createdAt"].as_i64().unwrap_or(0),
        path: data["path"].as_str().map(str::to_owned),
        ephemeral: truthy(&data["ephemeral"]),
    }
}

/// `start_turn`'s input items and overrides (`client_api.py:247-275`).
fn turn_params(thread_id: &SessionId, options: CodexTurnOptions) -> Value {
    let text = |text: String| json!({"type": "text", "text": text});
    let context = options.context_prefix.filter(|context| !context.is_empty());
    let mut input: Vec<Value> = context.into_iter().map(text).collect();
    input.push(text(options.prompt));
    input.extend(options.images.into_iter().map(|image| {
        if image.starts_with("http://") || image.starts_with("https://") {
            json!({"type": "image", "url": image})
        } else {
            json!({"type": "localImage", "path": image})
        }
    }));
    let mut params = Map::new();
    params.insert("threadId".into(), thread_id.0.clone().into());
    params.insert("input".into(), input.into());
    let mut overrides = options.config_overrides;
    if let Some(effort) = options.effort.filter(|effort| !effort.is_empty()) {
        params.insert("effort".into(), effort.into());
    } else if !overrides.contains_key("effort")
        && let Some(effort) = overrides.remove("reasoningEffort")
    {
        params.insert("effort".into(), effort);
    }
    params.extend(overrides);
    params.into()
}

#[derive(Clone, Copy, Debug)]
enum CodexClock {
    /// `send_request`'s default `timeout` (`client_rpc.py:31`).
    Response,
    /// The wait after SIGTERM (`client_lifecycle.py:143`).
    ForcedClose,
    /// `_CANCELLED_TURN_INTERRUPT_TIMEOUT_SECONDS` (`client_api.py:16`).
    CancelledTurn,
    /// `run_turn`'s queue poll (`client_api.py:439`).
    EventPoll,
}

async fn wait_for<T>(
    clock: CodexClock,
    pending_operation: impl Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    let limit = match clock {
        CodexClock::Response => Duration::from_secs(60),
        CodexClock::ForcedClose => Duration::from_secs(5),
        CodexClock::CancelledTurn => Duration::from_secs(2),
        CodexClock::EventPoll => Duration::from_millis(100),
    };
    tokio::time::timeout(limit, pending_operation).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_effort_comes_from_the_option_then_the_legacy_override() {
        let effort = |effort: Option<&str>, overrides: Value| {
            let options = CodexTurnOptions {
                effort: effort.map(str::to_owned),
                config_overrides: overrides.as_object().unwrap().clone(),
                ..CodexTurnOptions::default()
            };
            let params = turn_params(&SessionId("thread-1".into()), options);
            (params["effort"].clone(), params["reasoningEffort"].clone())
        };
        let legacy = json!({"reasoningEffort": "low"});
        assert_eq!(effort(None, legacy.clone()), (json!("low"), Value::Null));
        assert_eq!(effort(Some("high"), legacy), (json!("high"), json!("low")));
        let both = json!({"reasoningEffort": "low", "effort": "medium"});
        assert_eq!(effort(None, both), (json!("medium"), json!("low")));
    }

    #[test]
    fn start_failure_redacts_before_cutting_the_stderr_tail() {
        let secret = "synthetic-secret-value".to_owned();
        let filler = "x".repeat(STDERR_TAIL - 5);
        let stderr = format!("{secret}{filler}\n");
        let error = start_failure(&secret, stderr.as_bytes(), std::slice::from_ref(&secret));
        assert_eq!(
            error.to_string(),
            format!(
                "provider launch failed: Failed to start Codex app-server: [REDACTED]; stderr: ...CTED]{filler}"
            )
        );
    }
}

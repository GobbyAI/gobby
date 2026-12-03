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
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::claude::terminate;
use super::content::{py_str, truthy};
use super::diagnostics::{credential_values, diagnostic_excerpt, redact};
use super::launch::{AGENT_TOKEN, env_get, remove_key, resolve_executable, set_key};
use super::transport::{StderrDrain, Writer};
use super::{CallbackFuture, ChildEnvironment, ClientError, SessionId};
use notifications::NotificationContext;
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
    /// Taken by the first `stop`.
    running: Mutex<Option<Running>>,
    /// Closes when the teardown has ended.
    stopped: watch::Receiver<()>,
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
        let (deliveries, queue) = mpsc::unbounded_channel();
        let (stopping, stopped) = watch::channel(());
        let running = Running {
            child,
            reader: tokio::spawn(rpc::read(shared.clone(), stdout, deliveries)),
            delivery: tokio::spawn(rpc::deliver(shared.clone(), queue)),
            stderr: StderrDrain::start(stderr),
            stopping,
        };
        let mut client = Self {
            shared,
            running: Mutex::new(Some(running)),
            stopped,
        };
        if let Err(error) = client.initialize(options.experimental_api).await {
            let running = client
                .running
                .get_mut()
                .unwrap_or_else(|poison| poison.into_inner());
            let Some(running) = running.as_ref() else {
                return Err(error);
            };
            running.stderr.wait_finished(STDERR_GRACE).await;
            let error = start_failure(
                &error.to_string(),
                &running.stderr.snapshot(),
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
    /// earlier subscribers. Callbacks run one at a time apart from the reader, so one
    /// may await a request on this client; it delays only the callbacks after it.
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

    /// Once this returns, no call of the handler starts, even for a notification that
    /// was already read. A call that has started may still finish. This blocks while a
    /// callback starts, up to its first suspension, so do not hold a lock it takes.
    pub fn remove_notification_handler(&self, subscription: CodexSubscription) {
        self.shared.unsubscribe(subscription.0);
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
        let start = Start {
            shared: &self.shared,
            id: lock(&self.shared.context).expect_thread(cwd.clone(), terminal_context.clone()),
        };
        let result = self.shared.request("thread/start", params.into()).await?;
        let data = &result["thread"];
        let thread = thread(data, "");
        let mut context = lock(&self.shared.context);
        if !context.retired(start.id, &thread.id.0) {
            remember_cwd(
                &mut context,
                &thread.id,
                &[&result["cwd"], &data["cwd"]],
                cwd,
            );
            if let Some(terminal) = terminal_context.filter(|_| !thread.id.0.is_empty()) {
                context
                    .terminal_contexts
                    .insert(thread.id.0.clone(), terminal);
            }
        }
        // `start` takes the same lock when it is dropped.
        drop(context);
        Ok(thread)
    }

    pub async fn resume_thread(&self, id: &SessionId) -> Result<CodexThread, ClientError> {
        let params = json!({"threadId": id.0});
        let result = self.shared.request("thread/resume", params).await?;
        let data = &result["thread"];
        let thread = thread(data, &id.0);
        let reported = [&result["cwd"], &data["cwd"]];
        remember_cwd(&mut lock(&self.shared.context), &thread.id, &reported, None);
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
            remember_cwd(
                &mut lock(&self.shared.context),
                &thread.id,
                &[&item["cwd"]],
                None,
            );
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
        let start = Start {
            shared: &self.shared,
            id: lock(&self.shared.context).expect_turn(thread_id.0.clone(), prompt.clone()),
        };
        let params = turn_params(thread_id, options);
        let mut result = self.shared.request("turn/start", params).await?;
        let mut turn = result.get_mut("turn").map(Value::take).unwrap_or_default();
        let id = string(&turn["id"], "");
        {
            let mut context = lock(&self.shared.context);
            if !id.is_empty() && !context.retired(start.id, &id) {
                context.prompts.insert(id.clone(), prompt);
            }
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
            .request_with_secret("account/login/start", params, Some(api_key.to_owned()))
            .await
    }

    pub async fn account_status(&self) -> Result<Value, ClientError> {
        self.shared.request("account/status", json!({})).await
    }

    /// Stop the connection and reap the child (`client_lifecycle.py:109-165`). The
    /// teardown runs on its own task, so it finishes even if this call is cancelled,
    /// and every caller waits for the same one. It cancels running callbacks and
    /// handlers, including one that called `stop`, and drops undelivered notifications.
    pub async fn stop(&self) -> Result<(), ClientError> {
        if let Some(running) = lock(&self.running).take() {
            tokio::spawn(teardown(self.shared.clone(), running));
        }
        // The teardown drops the sender when it ends.
        let mut stopped = self.stopped.clone();
        while stopped.changed().await.is_ok() {}
        Ok(())
    }
}

/// What `stop` hands over to `teardown`.
struct Running {
    child: Child,
    reader: JoinHandle<()>,
    /// Runs notification callbacks.
    delivery: JoinHandle<()>,
    stderr: StderrDrain,
    stopping: watch::Sender<()>,
}

/// Fail pending requests, stop the reader, callbacks and handlers, then terminate and
/// reap the child.
async fn teardown(shared: Arc<Shared>, running: Running) {
    let Running {
        mut child,
        reader,
        delivery,
        stderr,
        stopping,
    } = running;
    shared.disconnect();
    reader.abort();
    delivery.abort();
    let _ = reader.await;
    if let Some(mut tasks) = shared.take_tasks() {
        tasks.shutdown().await;
    }
    if matches!(child.try_wait(), Ok(None)) {
        terminate(&mut child);
    }
    // One wait covers the child and the cancelled callback.
    let ended = wait_for(CodexClock::ForcedClose, async {
        let _ = tokio::join!(child.wait(), delivery);
    });
    if ended.await.is_err() {
        // Python kills here without reaping; the native client also reaps.
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    stderr.stop_and_join().await;
    shared.writer.close().await;
    drop(stopping);
}

impl Drop for CodexClient {
    fn drop(&mut self) {
        self.shared.disconnect();
        // A teardown that has started finishes by itself.
        if let Some(running) = lock(&self.running).take() {
            running.reader.abort();
            running.delivery.abort();
            running.stderr.stop();
        }
        drop(self.shared.take_tasks());
    }
}

/// Withdraws a start's pending context however its request ends.
struct Start<'a> {
    shared: &'a Shared,
    id: u64,
}

impl Drop for Start<'_> {
    fn drop(&mut self) {
        lock(&self.shared.context).forget_start(self.id);
    }
}

fn remember_cwd(
    context: &mut NotificationContext,
    id: &SessionId,
    reported: &[&Value],
    requested: Option<String>,
) {
    let cwd = reported
        .iter()
        .find(|cwd| truthy(cwd))
        .map_or(requested, |cwd| cwd.as_str().map(str::to_owned));
    if let Some(cwd) = cwd {
        context.cwds.insert(id.0.clone(), cwd);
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

    /// A client of a shell script that answers `initialize`, runs `body`, then reads on.
    /// Each `read` in `body` takes one client frame; request ids start at 2.
    #[cfg(unix)]
    pub(super) async fn fake(body: &str, env: &[(&str, &str)]) -> CodexClient {
        let script = format!(
            "{body_prefix}\n{body}\nwhile read -r frame; do :; done",
            body_prefix =
                r#"trap "$TRAP" TERM; read -r frame; echo '{"id":1,"result":{}}'; read -r frame"#,
        );
        let options = CodexLaunchOptions {
            command: "/bin/sh".into(),
            global_args: vec!["-c".into(), script.into()],
            parent_env: env
                .iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
            ..CodexLaunchOptions::default()
        };
        CodexClient::connect(options, CodexCallbacks::default())
            .await
            .unwrap()
    }

    /// Answers request 2 with the fake's pid.
    #[cfg(unix)]
    const PID: &str = r#"read -r frame; echo "{\"id\":2,\"result\":$$}""#;

    /// Whether the child is gone. A zombie still counts as present.
    #[cfg(unix)]
    fn reaped(pid: &Value) -> bool {
        let pid = libc::pid_t::try_from(pid.as_i64().unwrap()).unwrap();
        // SAFETY: signal 0 only checks that the process exists.
        let found = unsafe { libc::kill(pid, 0) } == 0;
        !found && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_kills_and_reaps_a_child_that_ignores_sigterm() {
        // The empty trap ignores SIGTERM, so only SIGKILL can end the child.
        let client = fake(PID, &[("TRAP", "")]).await;
        let pid = client.account_status().await.unwrap();
        assert!(!reaped(&pid));
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        client.stop().await.unwrap();
        assert_eq!(started.elapsed().as_secs(), 5);
        assert!(reaped(&pid));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_called_by_a_request_handler_still_reaps_the_child() {
        let body = format!(r#"{PID}; echo '{{"id":9,"method":"please/stop","params":{{}}}}'"#);
        let client = Arc::new(fake(&body, &[("TRAP", "-")]).await);
        let inner = Arc::downgrade(&client);
        let handler: CodexRequestCallback = Arc::new(move |_| {
            let client = inner.upgrade().unwrap();
            Box::pin(async move {
                client.stop().await.unwrap();
                Ok(Value::Null)
            })
        });
        client.register_request_handler("please/stop", handler);
        let pid = client.account_status().await.unwrap();
        // No second `stop` helps, and the client outlives the wait.
        let mut stopped = client.stopped.clone();
        let ended = wait_for(CodexClock::ForcedClose, async {
            while stopped.changed().await.is_ok() {}
        });
        assert!(ended.await.is_ok(), "the teardown did not finish");
        assert!(reaped(&pid));
        assert_eq!(client.state(), CodexConnectionState::Disconnected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notification_callback_can_await_a_request_on_its_client() {
        // Neither request is answered until the callback's own request arrives.
        let body = r#"read -r frame; echo '{"method":"note","params":{}}'; read -r frame
            echo '{"id":3,"result":{"from":"callback"}}'; echo '{"id":2,"result":{"from":"caller"}}'"#;
        let client = Arc::new(fake(body, &[("TRAP", "-")]).await);
        let (sender, mut replies) = tokio::sync::mpsc::unbounded_channel();
        let inner = Arc::downgrade(&client);
        let handler: CodexNotificationCallback = Arc::new(move |_| {
            let (client, sender) = (inner.upgrade().unwrap(), sender.clone());
            Box::pin(async move {
                let _ = sender.send(client.account_status().await);
                Ok(())
            })
        });
        client.add_notification_handler("note", handler);
        let reply = client.account_status().await.unwrap();
        assert_eq!(reply, json!({"from": "caller"}));
        let reply = replies.recv().await.unwrap().unwrap();
        assert_eq!(reply, json!({"from": "callback"}));
        client.stop().await.unwrap();
    }

    /// Two notifications, then the reply that shows both were read.
    #[cfg(unix)]
    pub(super) const TWO_NOTES: &str = r#"read -r frame; echo '{"method":"note","params":{"n":1}}'
        echo '{"method":"note","params":{"n":2}}'; echo '{"id":2,"result":{}}'"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn removed_callback_skips_a_notification_that_was_already_read() {
        let client = fake(TWO_NOTES, &[("TRAP", "-")]).await;
        let (sender, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let (held, started) = (release.clone(), sender.clone());
        let first: CodexNotificationCallback = Arc::new(move |note| {
            let (held, started) = (held.clone(), started.clone());
            Box::pin(async move {
                let _ = started.send(("first started", note.params["n"].as_i64()));
                held.notified().await;
                let _ = started.send(("first finished", note.params["n"].as_i64()));
                Ok(())
            })
        });
        let second: CodexNotificationCallback = Arc::new(move |note| {
            let _ = sender.send(("second", note.params["n"].as_i64()));
            Box::pin(async { Ok(()) })
        });
        let first = client.add_notification_handler("note", first);
        client.add_notification_handler("note", second);
        // The reply follows both notifications, so both were read.
        client.account_status().await.unwrap();
        assert_eq!(calls.recv().await, Some(("first started", Some(1))));
        client.remove_notification_handler(first);
        release.notify_one();
        // The call that had started finishes; notification 2 skips the callback.
        for expected in [("first finished", 1), ("second", 1), ("second", 2)] {
            let (name, n) = expected;
            assert_eq!(calls.recv().await, Some((name, Some(n))));
        }
        client.stop().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_cancels_and_joins_callbacks_within_the_child_wait() {
        // The child takes the whole 5 s; the callback never finishes.
        let client = fake(TWO_NOTES, &[("TRAP", "")]).await;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(());
        let (seen, token) = (calls.clone(), running.clone());
        let handler: CodexNotificationCallback = Arc::new(move |note| {
            lock(&seen).push(note.params["n"].as_i64());
            let token = token.clone();
            Box::pin(async move {
                std::future::pending::<()>().await;
                drop(token);
                Ok(())
            })
        });
        client.add_notification_handler("note", handler);
        client.account_status().await.unwrap();
        while lock(&calls).is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(Arc::strong_count(&running), 3);
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        client.stop().await.unwrap();
        assert_eq!(started.elapsed().as_secs(), 5);
        // The running call was dropped and notification 2 never delivered.
        assert_eq!(Arc::strong_count(&running), 2);
        assert_eq!(*lock(&calls), [Some(1)]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_called_by_a_notification_callback_still_reaps_the_child() {
        use tokio::io::AsyncWriteExt;

        let body = format!(r#"{PID}; echo '{{"method":"note","params":{{}}}}'"#);
        let mut client = fake(&body, &[("TRAP", "-")]).await;
        let (mut stderr_writer, stderr_reader) = tokio::io::duplex(32);
        let running = client.running.get_mut().unwrap().as_mut().unwrap();
        running.stderr.stop();
        running.stderr = StderrDrain::from_reader(stderr_reader);
        let client = Arc::new(client);
        let inner = Arc::downgrade(&client);
        let handler: CodexNotificationCallback = Arc::new(move |_| {
            let client = inner.upgrade().unwrap();
            Box::pin(async move {
                client.stop().await.unwrap();
                Ok(())
            })
        });
        client.add_notification_handler("note", handler);
        let pid = client.account_status().await.unwrap();
        let mut stopped = client.stopped.clone();
        let ended = wait_for(CodexClock::ForcedClose, async {
            while stopped.changed().await.is_ok() {}
        });
        assert!(ended.await.is_ok(), "the teardown did not finish");
        assert!(reaped(&pid));
        assert_eq!(client.state(), CodexConnectionState::Disconnected);
        // A descendant could still hold the write end open after the provider exits.
        let write = stderr_writer.write_all(b"late stderr").await;
        assert_eq!(write.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn diagnostics_mask_the_method_and_a_login_key_containing_a_credential() {
        // The client's answer to the server request comes back as the reply to id 2.
        let body = r#"read -r frame; echo '{"id":9,"method":"x/synthetic-secret","params":{}}'
            read -r answer; echo "{\"id\":2,\"result\":$answer}"; read -r frame
            echo '{"id":3,"error":{"code":-32000,"message":"bad key synthetic-secret-extended"}}'"#;
        let env = [("TRAP", "-"), ("OPENAI_API_KEY", "synthetic-secret")];
        let client = fake(body, &env).await;
        let answer = client.account_status().await.unwrap();
        assert_eq!(
            answer["error"],
            json!({"code": -32601, "message": "No handler registered for x/[REDACTED]"})
        );
        assert_eq!(
            client
                .shared
                .callback_failure("x/synthetic-secret", "bad synthetic-secret"),
            "Codex notification handler failed for x/[REDACTED]: bad [REDACTED]"
        );
        let refusal = client.login_with_api_key("synthetic-secret-extended").await;
        assert!(
            matches!(
                &refusal,
                Err(ClientError::Protocol { code: -32000, message }) if message == "bad key [REDACTED]"
            ),
            "{refusal:?}"
        );
        client.stop().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn context_of_a_thread_or_turn_that_ended_before_its_reply_stays_retired() {
        let body = r#"read -r frame
            echo '{"method":"thread/closed","params":{"threadId":"thread-1"}}'
            echo '{"id":2,"result":{"thread":{"id":"thread-1","cwd":"/work"}}}'
            read -r frame
            echo '{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1"}}}'
            echo '{"id":3,"result":{"turn":{"id":"turn-1"}}}'"#;
        let client = fake(body, &[("TRAP", "-")]).await;
        let options = CodexThreadOptions {
            terminal_context: Some(json!({"pane": 1})),
            ..CodexThreadOptions::default()
        };
        let thread = client.start_thread(options).await.unwrap();
        {
            let context = lock(&client.shared.context);
            assert!(context.cwds.is_empty());
            assert!(context.terminal_contexts.is_empty());
        }
        let options = || CodexTurnOptions {
            prompt: "hello".into(),
            ..CodexTurnOptions::default()
        };
        let turn = client.start_turn(&thread.id, options()).await.unwrap();
        assert_eq!(turn.id, "turn-1");
        assert!(lock(&client.shared.context).prompts.is_empty());

        // Cancelled while waiting for a reply that never comes.
        let mut cancelled = Box::pin(client.start_turn(&thread.id, options()));
        std::future::poll_fn(|cx| {
            assert!(cancelled.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(lock(&client.shared.context).starting());
        drop(cancelled);
        assert!(!lock(&client.shared.context).starting());
        client.stop().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_turn_returns_the_created_turn_before_its_first_event() {
        // The first event waits for another request, sent after `turn()` is read.
        let body = r#"read -r frame
            echo '{"id":2,"result":{"turn":{"id":"turn-1","status":"queued","items":[{"n":1}]}}}'
            read -r frame
            echo '{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-1"}}}'
            echo '{"id":3,"result":{}}'"#;
        let client = fake(body, &[("TRAP", "-")]).await;
        let thread = SessionId("thread-1".into());
        let mut run = client
            .run_turn(&thread, CodexTurnOptions::default())
            .await
            .unwrap();
        let created = CodexTurn {
            id: "turn-1".into(),
            thread_id: thread,
            status: "queued".into(),
            items: vec![json!({"n": 1})],
            error: None,
        };
        assert_eq!(run.turn(), &created);
        client.account_status().await.unwrap();
        let first = run.next().await.unwrap().unwrap();
        assert_eq!(first.method, "turn/started");
        client.stop().await.unwrap();
    }
}

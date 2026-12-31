//! Codex app-server JSON-RPC client (`src/gobby/adapters/codex_impl/`).

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;

use super::content::{py_str, truthy};
use super::diagnostics::{diagnostic_excerpt, redact, redact_stderr};
use super::launch::{ProtocolChild, SandboxCleanup, launch_supervised_reporting};
use super::transport::{StderrDrain, Writer};
use super::{
    CallbackFuture, ChildEnvironment, ClientError, SandboxLaunch, SessionId, SupervisorCommand,
};
use attach::Outbound;
use notifications::NotificationContext;
use process_launch::LaunchCommand;
use rpc::{Shared, lock};

mod attach;
#[cfg(test)]
mod deadlines;
mod lifecycle;
mod notifications;
mod passive_metadata;
#[cfg(all(test, unix))]
mod prepared_launch_tests;
mod process_launch;
mod rpc;
mod run;
mod sandbox_authority;
mod thread_actions;

pub use passive_metadata::CodexThreadMetadata;
pub use run::CodexRun;
pub use sandbox_authority::CodexSandboxAuthority;
pub use thread_actions::{CodexThreadActionError, QueuePage, QueuedSubmission, RecentTurn};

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
    /// A prepared command and cleanup for a spawned child. Incompatible with attachment.
    pub prepared_launch: Option<SandboxLaunch>,
    /// A running Codex daemon's `--listen unix://` socket. Set, the client attaches to it
    /// over WebSocket and spawns no child.
    pub daemon_socket: Option<PathBuf>,
}

pub type CodexRequestCallback = Arc<dyn Fn(Value) -> CallbackFuture<Value> + Send + Sync>;
pub type CodexApprovalCallback = Arc<dyn Fn(String, Value) -> CallbackFuture<Value> + Send + Sync>;
pub type CodexNotificationCallback =
    Arc<dyn Fn(CodexNotification) -> CallbackFuture<()> + Send + Sync>;
pub type CodexNotificationObserver = Arc<dyn Fn(&Value) + Send + Sync>;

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
    /// Setting the reviewer opts into checked start and requires explicit thread authority.
    pub approvals_reviewer: Option<String>,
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
    /// Effective sandbox policy when the thread was started or resumed with authority checks.
    pub sandbox_authority: Option<CodexSandboxAuthority>,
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
    supervised: bool,
    /// Closes when the teardown has ended.
    stopped: watch::Receiver<()>,
}

/// The pending initialization exchange of an owned app-server.
pub struct CodexInitialization {
    experimental_api: bool,
    credentials: Vec<String>,
}

impl CodexInitialization {
    pub async fn run(self, client: &mut CodexClient) -> Result<(), ClientError> {
        client
            .complete_initialize(self.experimental_api, |error, stderr| {
                start_failure(error, stderr, &self.credentials)
            })
            .await
    }
}

impl CodexClient {
    /// Spawn `codex app-server`, or attach to the running daemon at `daemon_socket`, and
    /// complete the `initialize` handshake (`client_lifecycle.py:21-106`). Dropping the
    /// future kills a spawned child.
    pub async fn connect(
        mut options: CodexLaunchOptions,
        callbacks: CodexCallbacks,
    ) -> Result<Self, ClientError> {
        if options.daemon_socket.is_some()
            && let Some(prepared) = options.prepared_launch.take()
        {
            let _cleanup = SandboxCleanup(Some(prepared.cleanup));
            return Err(ClientError::Refused(
                "A prepared Codex launch cannot attach to an existing daemon".into(),
            ));
        }
        match options.daemon_socket.clone() {
            Some(socket) => attach::connect(&socket, options, callbacks).await,
            None => {
                let (mut client, initialize) = Self::spawn(options, callbacks, None).await?;
                if let Err(error) = initialize.run(&mut client).await {
                    client.stop().await?;
                    return Err(error);
                }
                Ok(client)
            }
        }
    }

    /// Attach to an already verified local worker and leave server requests unanswered.
    #[cfg(unix)]
    pub async fn connect_passive(
        mut options: CodexLaunchOptions,
        expected_peer_pid: u32,
        expected_peer_birth: f64,
    ) -> Result<Self, ClientError> {
        if let Some(prepared) = options.prepared_launch.take() {
            let _cleanup = SandboxCleanup(Some(prepared.cleanup));
            return Err(ClientError::Refused(
                "A prepared Codex launch cannot attach to an existing daemon".into(),
            ));
        }
        let socket = options
            .daemon_socket
            .take()
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                ClientError::Refused(
                    "Passive Codex attachment needs an absolute Unix socket path".into(),
                )
            })?;
        attach::connect_passive(&socket, options, expected_peer_pid, expected_peer_birth).await
    }

    /// Read the newest in-progress turn, if known. An absent turn does not prove idle.
    pub async fn passive_active_turn_id(
        &self,
        thread_id: &str,
    ) -> Result<Option<String>, ClientError> {
        const NOT_MATERIALIZED: &str =
            " is not materialized yet; thread/turns/list is unavailable before first user message";
        let response = match self
            .shared
            .request(
                "thread/turns/list",
                json!({"threadId": thread_id, "limit": 1, "itemsView": "summary"}),
            )
            .await
        {
            Ok(response) => response,
            Err(ClientError::Protocol {
                code: -32600,
                message,
            }) if message
                .strip_prefix("thread ")
                .and_then(|text| text.strip_suffix(NOT_MATERIALIZED))
                == Some(thread_id) =>
            {
                return Ok(None);
            }
            Err(ClientError::Protocol { code, message }) => {
                let reason = passive_turn_refusal(&message, NOT_MATERIALIZED);
                tracing::debug!(code, reason, "Codex refused passive turn history read");
                return Err(ClientError::Protocol {
                    code,
                    message: reason.into(),
                });
            }
            Err(error) => return Err(error),
        };
        match response["data"].as_array().map(Vec::as_slice) {
            Some([]) => Ok(None),
            Some([turn]) if turn["status"] != "inProgress" && turn["status"].is_string() => {
                Ok(None)
            }
            Some([turn]) if turn["status"] == "inProgress" => turn["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(|id| Some(id.to_owned()))
                .ok_or_else(|| {
                    ClientError::Refused("Codex turn history omitted the active turn ID".into())
                }),
            _ => Err(ClientError::Refused(
                "Codex returned malformed passive turn history".into(),
            )),
        }
    }

    /// Starts a chat-owned app-server while leaving initialization to its owner.
    pub async fn spawn_supervised(
        mut options: CodexLaunchOptions,
        callbacks: CodexCallbacks,
        supervisor: &SupervisorCommand,
    ) -> Result<(Self, CodexInitialization), ClientError> {
        if options.daemon_socket.is_some() {
            let _cleanup =
                SandboxCleanup(options.prepared_launch.take().map(|launch| launch.cleanup));
            return Err(ClientError::Refused(
                "Cannot supervise an attached Codex daemon".into(),
            ));
        }
        Self::spawn(options, callbacks, Some(supervisor)).await
    }

    async fn spawn(
        options: CodexLaunchOptions,
        callbacks: CodexCallbacks,
        supervisor: Option<&SupervisorCommand>,
    ) -> Result<(Self, CodexInitialization), ClientError> {
        let LaunchCommand {
            argv,
            env,
            cwd,
            credentials,
            cleanup,
            experimental_api,
        } = options.into_launch_command()?;
        let mut child = if let Some(supervisor) = supervisor {
            let child = launch_supervised_reporting(supervisor, &argv, &env, &cwd)
                .await
                .map_err(|failure| {
                    let error = failure.os.map_or_else(
                        || io::Error::other(failure.error),
                        io::Error::from_raw_os_error,
                    );
                    start_failure(&error.to_string(), &[], &credentials)
                })?;
            ProtocolChild::Supervised(Box::new(child))
        } else {
            let spawned = tokio::process::Command::new(&argv[0])
                .args(&argv[1..])
                .env_clear()
                .envs(env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn();
            ProtocolChild::Direct(
                spawned.map_err(|error| start_failure(&error.to_string(), &[], &credentials))?,
            )
        };
        let (Some(stdin), Some(stdout), Some(stderr)) = child.take_pipes() else {
            if let ProtocolChild::Direct(child) = &mut child {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
            return Err(start_failure("stdio was not piped", &[], &credentials));
        };
        let writer = Outbound::Lines(Writer::new(stdin));
        let shared = Arc::new(Shared::new(writer, callbacks, credentials.clone()));
        let reader = shared.clone();
        let process = Process {
            child,
            stderr: StderrDrain::start(stderr),
            cleanup_runtime: cleanup
                .0
                .as_ref()
                .map(|_| tokio::runtime::Handle::current()),
            cleanup,
        };
        let client = Self::start_running(
            shared,
            move |deliveries| tokio::spawn(rpc::read(reader, stdout, deliveries)),
            Some(process),
        );
        Ok((
            client,
            CodexInitialization {
                experimental_api,
                credentials,
            },
        ))
    }

    /// Start the reader and delivery tasks and complete `initialize`. A failed
    /// handshake stops the connection and returns `failure` of the error and the
    /// child's stderr.
    async fn start(
        shared: Arc<Shared>,
        reader: impl FnOnce(mpsc::UnboundedSender<rpc::Delivery>) -> JoinHandle<()>,
        process: Option<Process>,
        experimental_api: bool,
        failure: impl FnOnce(&str, &[u8]) -> ClientError,
    ) -> Result<Self, ClientError> {
        let mut client = Self::start_running(shared, reader, process);
        if let Err(error) = client.complete_initialize(experimental_api, failure).await {
            client.stop().await?;
            return Err(error);
        }
        Ok(client)
    }

    fn start_running(
        shared: Arc<Shared>,
        reader: impl FnOnce(mpsc::UnboundedSender<rpc::Delivery>) -> JoinHandle<()>,
        process: Option<Process>,
    ) -> Self {
        let (deliveries, queue) = mpsc::unbounded_channel();
        let (stopping, stopped) = watch::channel(());
        let supervised = process
            .as_ref()
            .is_some_and(|process| matches!(process.child, ProtocolChild::Supervised(_)));
        let running = Running {
            process,
            reader: reader(deliveries),
            delivery: tokio::spawn(rpc::deliver(shared.clone(), queue)),
            stopping,
        };
        Self {
            shared,
            running: Mutex::new(Some(running)),
            supervised,
            stopped,
        }
    }

    async fn complete_initialize(
        &mut self,
        experimental_api: bool,
        failure: impl FnOnce(&str, &[u8]) -> ClientError,
    ) -> Result<(), ClientError> {
        if let Err(error) = self.initialize(experimental_api).await {
            let Some(running) = self.running.get_mut().as_mut() else {
                return Err(error);
            };
            let mut stderr = Vec::new();
            if let Some(Process { stderr: drain, .. }) = &mut running.process {
                drain.wait_finished(STDERR_GRACE).await;
                stderr = drain.snapshot();
            }
            return Err(failure(&error.to_string(), &stderr));
        }
        self.shared.connected();
        Ok(())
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

    /// Observe raw parameters for one exact method on the reader, before asynchronous delivery.
    /// A new registration for the same method replaces the previous one. The observer must
    /// return promptly: blocking or waiting for a provider response stops the reader.
    pub fn register_notification_observer(
        &self,
        method: &str,
        observer: CodexNotificationObserver,
    ) {
        let previous = lock(&self.shared.handlers)
            .observers
            .insert(method.to_owned(), observer);
        drop(previous);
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
        let authority = options
            .approvals_reviewer
            .as_ref()
            .map(|_| ThreadAuthority::requested(&options))
            .transpose()?;
        let cwd = options
            .cwd
            .as_ref()
            .map(|cwd| cwd.to_string_lossy().into_owned())
            .filter(|cwd| !cwd.is_empty());
        let sandbox = options.sandbox.as_deref().map(sandbox_mode);
        let mut params = Map::new();
        for (key, value) in [
            ("cwd", cwd.clone()),
            ("model", options.model),
            ("approvalPolicy", options.approval_policy),
            ("approvalsReviewer", options.approvals_reviewer),
            ("sandbox", sandbox.map(str::to_owned)),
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
        let start = authority.is_none().then(|| Start {
            shared: &self.shared,
            id: lock(&self.shared.context).expect_thread(cwd.clone(), terminal_context.clone()),
        });
        let result = self.shared.request("thread/start", params.into()).await?;
        let sandbox_authority = authority
            .map(|authority| authority.verify(&result, None))
            .transpose()?;
        let data = &result["thread"];
        let thread = CodexThread {
            sandbox_authority,
            ..thread(data, "")
        };
        let mut context = lock(&self.shared.context);
        if start
            .as_ref()
            .is_none_or(|start| !context.retired(start.id, &thread.id.0))
        {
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

    /// Resume only after the server confirms the requested thread and authority.
    pub async fn resume_thread_with_options(
        &self,
        id: &SessionId,
        options: CodexThreadOptions,
    ) -> Result<CodexThread, ClientError> {
        let authority = ThreadAuthority::requested(&options)?;
        if id.0.is_empty() {
            return Err(authority_refusal("thread.id"));
        }
        let mut params = json!({
            "threadId": id.0,
            "cwd": authority.cwd,
            "approvalPolicy": "on-request",
            "approvalsReviewer": "user",
            "sandbox": authority.mode,
        });
        if let Some(model) = options.model.filter(|model| !model.is_empty()) {
            params["model"] = model.into();
        }
        let result = self.shared.request("thread/resume", params).await?;
        let sandbox_authority = Some(authority.verify(&result, Some(id))?);
        remember_cwd(&mut lock(&self.shared.context), id, &[&result["cwd"]], None);
        Ok(CodexThread {
            sandbox_authority,
            ..thread(&result["thread"], "")
        })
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
                tracing::warn!("Codex model/list repeated a cursor; stopping pagination");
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

    /// Wait for dispatched app-server requests to finish writing their replies.
    pub async fn flush_request_replies(&self) {
        let mut pending = self.shared.pending_answers.subscribe();
        let _ = pending.wait_for(|count| *count == 0).await;
    }
}

/// What `stop` hands over to `teardown`.
struct Running {
    /// `None` when attached to a daemon, which the client never signals.
    process: Option<Process>,
    reader: JoinHandle<()>,
    /// Runs notification callbacks.
    delivery: JoinHandle<()>,
    stopping: watch::Sender<()>,
}

/// A spawned `codex app-server`.
struct Process {
    child: ProtocolChild,
    stderr: StderrDrain,
    cleanup_runtime: Option<tokio::runtime::Handle>,
    cleanup: SandboxCleanup,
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
    let stderr = redact_stderr(stderr, credentials);
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        let tail = diagnostic_excerpt(stderr, credentials, STDERR_TAIL, true);
        let cut = if tail.len() < stderr.len() { "..." } else { "" };
        detail = format!("{detail}; stderr: {cut}{tail}");
    }
    ClientError::Launch(format!("Failed to start Codex app-server: {detail}"))
}

fn sandbox_mode(mode: &str) -> &str {
    match mode {
        "readOnly" => "read-only",
        "workspaceWrite" => "workspace-write",
        "dangerFullAccess" => "danger-full-access",
        _ => mode,
    }
}

fn authority_refusal(field: &str) -> ClientError {
    ClientError::Refused(format!(
        "Codex thread authority could not be verified for {field}"
    ))
}

struct ThreadAuthority {
    cwd: String,
    mode: &'static str,
    policy_type: &'static str,
}

impl ThreadAuthority {
    fn requested(options: &CodexThreadOptions) -> Result<Self, ClientError> {
        let cwd = options
            .cwd
            .as_deref()
            .filter(|cwd| cwd.is_absolute())
            .and_then(|cwd| cwd.to_str())
            .ok_or_else(|| authority_refusal("cwd"))?;
        if options.approval_policy.as_deref() != Some("on-request") {
            return Err(authority_refusal("approvalPolicy"));
        }
        if options.approvals_reviewer.as_deref() != Some("user") {
            return Err(authority_refusal("approvalsReviewer"));
        }
        let (mode, policy_type) = match options.sandbox.as_deref().map(sandbox_mode) {
            Some("read-only") => ("read-only", "readOnly"),
            Some("workspace-write") => ("workspace-write", "workspaceWrite"),
            Some("danger-full-access") => ("danger-full-access", "dangerFullAccess"),
            _ => return Err(authority_refusal("sandbox")),
        };
        Ok(Self {
            cwd: cwd.into(),
            mode,
            policy_type,
        })
    }

    fn verify(
        &self,
        reply: &Value,
        expected_id: Option<&SessionId>,
    ) -> Result<CodexSandboxAuthority, ClientError> {
        let id = reply["thread"]["id"].as_str().filter(|id| !id.is_empty());
        if id.is_none() || expected_id.is_some_and(|expected| id != Some(expected.0.as_str())) {
            return Err(authority_refusal("thread.id"));
        }
        for (field, expected) in [
            ("cwd", self.cwd.as_str()),
            ("approvalPolicy", "on-request"),
            ("approvalsReviewer", "user"),
        ] {
            if reply[field].as_str() != Some(expected) {
                return Err(authority_refusal(field));
            }
        }
        let sandbox = &reply["sandbox"];
        if sandbox["type"].as_str() != Some(self.policy_type) {
            return Err(authority_refusal("sandbox.type"));
        }
        CodexSandboxAuthority::parse(sandbox).map_err(authority_refusal)
    }
}

fn passive_turn_refusal(message: &str, not_materialized: &str) -> &'static str {
    // RPC error text can include arbitrary provider data. Keep only known reasons
    // and discard the dynamic field, even when it resembles a thread ID.
    if message.starts_with("thread ") && message.ends_with(not_materialized) {
        "thread [masked] is not materialized yet; thread/turns/list is unavailable before first user message"
    } else if message.starts_with("thread not loaded: ") {
        "thread not loaded: [masked]"
    } else if message.starts_with("no rollout found for thread id ") {
        "no rollout found for thread id [masked]"
    } else if message == "ephemeral threads do not support thread/turns/list" {
        "ephemeral threads do not support thread/turns/list"
    } else {
        "unrecognized turn history refusal"
    }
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
        sandbox_authority: None,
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

#[cfg(all(test, unix))]
mod attach_tests;
#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod authority_tests;

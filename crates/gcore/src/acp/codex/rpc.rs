//! JSON-RPC correlation and stdout dispatch (`client_rpc.py`).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use super::super::ClientError;
use super::super::content::py_str;
use super::super::diagnostics::redact;
use super::super::transport::Writer;
use super::notifications::NotificationContext;
use super::run::queued_for_thread;
use super::{
    CodexApprovalCallback, CodexCallbacks, CodexClock, CodexConnectionState, CodexNotification,
    CodexNotificationCallback, CodexRequestCallback, wait_for,
};

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

struct Link {
    state: CodexConnectionState,
    last_id: u64,
    pending: HashMap<u64, oneshot::Sender<Result<Value, ClientError>>>,
}

impl Link {
    fn live(&self) -> bool {
        matches!(
            self.state,
            CodexConnectionState::Connecting | CodexConnectionState::Connected
        )
    }
}

pub(super) struct Handlers {
    pub(super) requests: BTreeMap<String, CodexRequestCallback>,
    pub(super) approval: Option<CodexApprovalCallback>,
    global: Option<CodexNotificationCallback>,
    pub(super) subscriptions: Vec<(u64, String, CodexNotificationCallback)>,
    pub(super) next_subscription: u64,
}

struct RunQueue {
    thread_id: String,
    events: mpsc::UnboundedSender<CodexNotification>,
}

/// State shared by the client, its runs, the stdout reader and request handlers.
pub(super) struct Shared {
    pub(super) writer: Writer,
    link: Mutex<Link>,
    /// Frame writes, request handlers and abandoned-turn interrupts; `None` once stopped.
    tasks: Mutex<Option<JoinSet<()>>>,
    pub(super) handlers: Mutex<Handlers>,
    runs: Mutex<Vec<RunQueue>>,
    pub(super) context: Mutex<NotificationContext>,
    pub(super) credentials: Vec<String>,
}

impl Shared {
    pub(super) fn new(writer: Writer, callbacks: CodexCallbacks, credentials: Vec<String>) -> Self {
        Self {
            writer,
            link: Mutex::new(Link {
                state: CodexConnectionState::Connecting,
                last_id: 0,
                pending: HashMap::new(),
            }),
            tasks: Mutex::new(Some(JoinSet::new())),
            handlers: Mutex::new(Handlers {
                requests: callbacks.requests,
                approval: callbacks.approval,
                global: callbacks.notification,
                subscriptions: Vec::new(),
                next_subscription: 0,
            }),
            runs: Mutex::new(Vec::new()),
            context: Mutex::new(NotificationContext::default()),
            credentials,
        }
    }

    pub(super) fn state(&self) -> CodexConnectionState {
        lock(&self.link).state
    }

    pub(super) fn live(&self) -> bool {
        lock(&self.link).live()
    }

    pub(super) fn connected(&self) {
        let mut link = lock(&self.link);
        if link.state == CodexConnectionState::Connecting {
            link.state = CodexConnectionState::Connected;
        }
    }

    /// The provider is gone: fail every waiter and refuse later requests.
    fn lost(&self) {
        let mut link = lock(&self.link);
        if link.live() {
            link.state = CodexConnectionState::Error;
        }
        for (_, waiter) in link.pending.drain() {
            let _ = waiter.send(Err(ClientError::UnexpectedEof(
                "Codex app-server process terminated".into(),
            )));
        }
    }

    pub(super) fn disconnect(&self) {
        let mut link = lock(&self.link);
        link.state = CodexConnectionState::Disconnected;
        for (_, waiter) in link.pending.drain() {
            let _ = waiter.send(Err(not_connected()));
        }
    }

    pub(super) fn take_tasks(&self) -> Option<JoinSet<()>> {
        lock(&self.tasks).take()
    }

    pub(super) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        if let Some(tasks) = lock(&self.tasks).as_mut() {
            while tasks.try_join_next().is_some() {}
            tasks.spawn(task);
        }
    }

    /// Queue one thread's turn events. The queue ends when its receiver closes.
    pub(super) fn queue_run(&self, thread_id: &str) -> mpsc::UnboundedReceiver<CodexNotification> {
        let (events, queue) = mpsc::unbounded_channel();
        lock(&self.runs).push(RunQueue {
            thread_id: thread_id.to_owned(),
            events,
        });
        queue
    }

    /// `send_request` (`client_rpc.py:27-98`). However the wait ends, its waiter goes.
    pub(super) async fn request(
        self: &Arc<Self>,
        method: &str,
        params: Value,
    ) -> Result<Value, ClientError> {
        let (sender, reply) = oneshot::channel();
        let id = {
            let mut link = lock(&self.link);
            match link.state {
                CodexConnectionState::Disconnected => return Err(not_connected()),
                CodexConnectionState::Error => {
                    return Err(ClientError::UnexpectedEof(
                        "Codex app-server process is unavailable".into(),
                    ));
                }
                CodexConnectionState::Connecting | CodexConnectionState::Connected => {}
            }
            link.last_id += 1;
            let id = link.last_id;
            link.pending.insert(id, sender);
            id
        };
        let _registered = Registered { shared: self, id };
        self.send(json!({"jsonrpc": "2.0", "method": method, "id": id, "params": params}))
            .await?;
        match wait_for(CodexClock::Response, reply).await {
            Ok(reply) => reply.unwrap_or_else(|_| Err(not_connected())),
            Err(_) => Err(ClientError::Timeout(format!(
                "Codex request {method} timed out"
            ))),
        }
    }

    /// Write one frame on its own task, so that a caller that stops waiting cannot
    /// leave half a frame on the provider's stdin.
    pub(super) async fn send(self: &Arc<Self>, frame: Value) -> Result<(), ClientError> {
        let (done, written) = oneshot::channel();
        let shared = self.clone();
        self.spawn(async move {
            let _ = done.send(shared.writer.write_message(&frame).await);
        });
        match written.await {
            Ok(result) => Ok(result?),
            Err(_) => Err(not_connected()),
        }
    }

    async fn dispatch(self: &Arc<Self>, mut message: Map<String, Value>) {
        let method = message.get("method").map(py_str);
        let id = message.remove("id");
        match (method, id) {
            // The app-server numbers its requests independently of ours.
            (Some(method), Some(id)) => {
                self.spawn(self.clone().answer(id, method, take_params(&mut message)));
            }
            (None, Some(id)) => self.resolve(&id, message),
            (Some(method), None) => self.notify(method, take_params(&mut message)).await,
            (None, None) => {}
        }
    }

    fn resolve(&self, id: &Value, mut message: Map<String, Value>) {
        let waiter = id
            .as_u64()
            .and_then(|id| lock(&self.link).pending.remove(&id));
        let Some(waiter) = waiter else { return };
        let _ = waiter.send(match message.get("error") {
            None | Some(Value::Null) => Ok(message.remove("result").unwrap_or_else(|| json!({}))),
            Some(error) => Err(ClientError::Protocol {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: redact(
                    &error.get("message").map_or_else(|| "None".into(), py_str),
                    &self.credentials,
                ),
            }),
        });
    }

    /// `handle_incoming_request` (`client_rpc.py:133-177`).
    async fn answer(self: Arc<Self>, id: Value, method: String, mut params: Value) {
        if let Value::Object(fields) = &mut params {
            fields.insert("_gobby_request_id".into(), id.clone());
        }
        let (exact, approval) = {
            let handlers = lock(&self.handlers);
            (
                handlers.requests.get(&method).cloned(),
                handlers.approval.clone(),
            )
        };
        let reply = match (exact, approval) {
            (Some(handler), _) => handler(params).await,
            (None, Some(approval)) => approval(method, params).await,
            (None, None) => {
                let message = format!("No handler registered for {method}");
                return self.writer.error(&id, -32601, &message).await;
            }
        };
        match reply {
            Ok(result) => self.writer.result(&id, &result).await,
            Err(error) => {
                let message = redact(&error.0, &self.credentials);
                self.writer.error(&id, -32603, &message).await;
            }
        }
    }

    /// Enrich one notification, then run the global callback and this method's
    /// subscribers in order before the next frame is read (`client_rpc.py:291-310`).
    async fn notify(&self, method: String, params: Value) {
        let params = match params {
            Value::Object(fields) => Value::Object(lock(&self.context).enrich(&method, fields)),
            other => other,
        };
        let notification = CodexNotification { method, params };
        let callbacks: Vec<_> = {
            let handlers = lock(&self.handlers);
            let subscribed = handlers
                .subscriptions
                .iter()
                .filter(|(_, method, _)| *method == notification.method)
                .map(|(_, _, callback)| callback);
            handlers.global.iter().chain(subscribed).cloned().collect()
        };
        for callback in callbacks {
            if let Err(error) = callback(notification.clone()).await {
                log::warn!(
                    "Codex notification handler failed for {}: {}",
                    notification.method,
                    redact(&error.0, &self.credentials)
                );
            }
        }
        lock(&self.runs).retain(|run| {
            !run.events.is_closed()
                && (!queued_for_thread(&notification, &run.thread_id)
                    || run.events.send(notification.clone()).is_ok())
        });
    }
}

fn take_params(message: &mut Map<String, Value>) -> Value {
    message.remove("params").unwrap_or_else(|| json!({}))
}

fn not_connected() -> ClientError {
    ClientError::UnexpectedEof("Not connected to Codex app-server".into())
}

struct Registered<'a> {
    shared: &'a Shared,
    id: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        lock(&self.shared.link).pending.remove(&self.id);
    }
}

/// Retires the connection however the reader ends, a panicking callback included.
struct Reading(Arc<Shared>);

impl Drop for Reading {
    fn drop(&mut self) {
        self.0.lost();
    }
}

/// `_consume_stdout` (`client_rpc.py:230-317`): invalid frames are skipped, and EOF
/// ends the connection. As in Python, a line has no size limit.
pub(super) async fn read(shared: Arc<Shared>, stdout: impl AsyncRead + Unpin) {
    let reading = Reading(shared);
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        match stdout.read_until(b'\n', &mut line).await {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) => {
                log::warn!("Codex app-server stdout failed: {error}");
                return;
            }
        }
        match serde_json::from_slice(&line) {
            Ok(Value::Object(message)) => reading.0.dispatch(message).await,
            _ => log::warn!(
                "Skipping invalid Codex app-server frame ({} bytes)",
                line.len()
            ),
        }
    }
}

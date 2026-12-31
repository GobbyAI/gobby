//! JSON-RPC correlation and stdout dispatch (`client_rpc.py`).

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::thread::ThreadId;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use super::super::ClientError;
use super::super::content::py_str;
use super::super::diagnostics::{redact, redacted_repr};
use super::attach::Outbound;
use super::notifications::NotificationContext;
use super::run::queued_for_thread;
use super::{
    CodexApprovalCallback, CodexCallbacks, CodexClock, CodexConnectionState, CodexNotification,
    CodexNotificationCallback, CodexNotificationObserver, CodexRequestCallback, wait_for,
};

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A caller waiting for its reply, and a secret it sent that an error may quote back.
struct Waiter {
    reply: oneshot::Sender<Result<Value, ClientError>>,
    secret: Option<String>,
}

/// One notification and the callbacks registered when it was read, in order. The
/// global callback has no subscription.
pub(super) type Delivery = (
    CodexNotification,
    Vec<(Option<u64>, CodexNotificationCallback)>,
);

struct Link {
    state: CodexConnectionState,
    last_id: u64,
    pending: HashMap<u64, Waiter>,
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
    pub(super) observers: BTreeMap<String, CodexNotificationObserver>,
    pub(super) subscriptions: Vec<(u64, String, CodexNotificationCallback)>,
    pub(super) next_subscription: u64,
}

struct RunQueue {
    thread_id: String,
    events: mpsc::UnboundedSender<CodexNotification>,
}

/// State shared by the client, its runs, the stdout reader and request handlers.
pub(super) struct Shared {
    passive: bool,
    pub(super) writer: Outbound,
    link: Mutex<Link>,
    /// Frame writes, request handlers and abandoned-turn interrupts; `None` once stopped.
    tasks: Mutex<Option<JoinSet<()>>>,
    pub(super) pending_answers: watch::Sender<usize>,
    pub(super) handlers: Mutex<Handlers>,
    /// Held while a notification callback starts, so that `unsubscribe` can wait for it.
    starting: Mutex<()>,
    /// The thread that holds `starting`.
    starter: Mutex<Option<ThreadId>>,
    runs: Mutex<Vec<RunQueue>>,
    pub(super) context: Mutex<NotificationContext>,
    pub(super) credentials: Vec<String>,
}

impl Shared {
    pub(super) fn new(
        writer: Outbound,
        callbacks: CodexCallbacks,
        credentials: Vec<String>,
    ) -> Self {
        Self {
            passive: false,
            writer,
            link: Mutex::new(Link {
                state: CodexConnectionState::Connecting,
                last_id: 0,
                pending: HashMap::new(),
            }),
            tasks: Mutex::new(Some(JoinSet::new())),
            pending_answers: watch::channel(0).0,
            handlers: Mutex::new(Handlers {
                requests: callbacks.requests,
                approval: callbacks.approval,
                global: callbacks.notification,
                observers: BTreeMap::new(),
                subscriptions: Vec::new(),
                next_subscription: 0,
            }),
            starting: Mutex::new(()),
            starter: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            context: Mutex::new(NotificationContext::default()),
            credentials,
        }
    }

    #[cfg(unix)]
    pub(super) fn passive(mut self) -> Self {
        self.passive = true;
        self
    }

    pub(super) fn is_passive(&self) -> bool {
        self.passive
    }

    /// Mask the child's credentials in a complete diagnostic.
    pub(super) fn redact(&self, text: &str) -> String {
        redact(text, &self.credentials)
    }

    pub(super) fn unsubscribe(&self, subscription: u64) {
        lock(&self.handlers)
            .subscriptions
            .retain(|(id, _, _)| *id != subscription);
        // A callback may have passed its check already; let it start first. A callback
        // that unsubscribes while it starts must not wait for itself.
        if *lock(&self.starter) != Some(std::thread::current().id()) {
            drop(lock(&self.starting));
        }
    }

    fn subscribed(&self, subscription: u64) -> bool {
        let handlers = lock(&self.handlers);
        let mut subscriptions = handlers.subscriptions.iter();
        subscriptions.any(|(id, _, _)| *id == subscription)
    }

    /// Run one callback unless it was removed. The check, the call and the first poll
    /// are one step for `unsubscribe`.
    async fn call(
        &self,
        subscription: Option<u64>,
        callback: CodexNotificationCallback,
        notification: &CodexNotification,
    ) {
        let mut started = None;
        let result = std::future::poll_fn(|cx| {
            if let Some(call) = &mut started {
                return Future::poll(std::pin::Pin::as_mut(call), cx);
            }
            let _starting = lock(&self.starting);
            if subscription.is_some_and(|id| !self.subscribed(id)) {
                return Poll::Ready(Ok(()));
            }
            *lock(&self.starter) = Some(std::thread::current().id());
            let call = started.insert(callback(notification.clone()));
            let polled = call.as_mut().poll(cx);
            *lock(&self.starter) = None;
            polled
        })
        .await;
        if result.is_err() {
            tracing::warn!("Codex notification handler failed");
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
    pub(super) fn lost(&self) {
        self.writer.retire();
        let mut link = lock(&self.link);
        if link.live() {
            link.state = CodexConnectionState::Error;
        }
        for (_, waiter) in link.pending.drain() {
            let _ = waiter.reply.send(Err(ClientError::UnexpectedEof(
                "Codex app-server process terminated".into(),
            )));
        }
    }

    pub(super) fn disconnect(&self) {
        let mut link = lock(&self.link);
        link.state = CodexConnectionState::Disconnected;
        for (_, waiter) in link.pending.drain() {
            let _ = waiter.reply.send(Err(not_connected()));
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
        self.request_with_secret(method, params, None).await
    }

    /// `request`, also masking `secret` in the provider's refusal.
    pub(super) async fn request_with_secret(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        secret: Option<String>,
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
            let waiter = Waiter {
                reply: sender,
                secret,
            };
            link.pending.insert(id, waiter);
            id
        };
        let _registered = Registered { shared: self, id };
        // One deadline covers the write and the reply, so a provider that stops
        // reading cannot hold the call.
        let call = async {
            self.send(json!({"jsonrpc": "2.0", "method": method, "id": id, "params": params}))
                .await?;
            reply.await.unwrap_or_else(|_| Err(not_connected()))
        };
        match wait_for(CodexClock::Response, call).await {
            Ok(result) => result,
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

    fn dispatch(
        self: &Arc<Self>,
        mut message: Map<String, Value>,
        deliveries: &mpsc::UnboundedSender<Delivery>,
    ) {
        let method = message.get("method").map(py_str);
        let id = message.remove("id");
        match (method, id) {
            (Some(_), Some(_)) if self.passive => {}
            // The app-server numbers its requests independently of ours.
            (Some(method), Some(id)) => {
                self.pending_answers.send_modify(|count| *count += 1);
                let pending = PendingAnswer(self.pending_answers.clone());
                let answer = self.clone().answer(id, method, take_params(&mut message));
                self.spawn(async move {
                    answer.await;
                    drop(pending);
                });
            }
            (None, Some(id)) => self.resolve(&id, message),
            (Some(method), None) => {
                self.notify(method, take_params(&mut message), deliveries);
            }
            (None, None) => {}
        }
    }

    fn resolve(&self, id: &Value, mut message: Map<String, Value>) {
        let waiter = id
            .as_u64()
            .and_then(|id| lock(&self.link).pending.remove(&id));
        let Some(waiter) = waiter else { return };
        let Waiter { reply, secret } = waiter;
        let _ = reply.send(match message.get("error") {
            None | Some(Value::Null) => Ok(message.remove("result").unwrap_or_else(|| json!({}))),
            Some(error) => Err(ClientError::Protocol {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: {
                    // Longest first, so that a credential inside the secret cannot
                    // break it up and leave the rest of it readable.
                    let mut secrets = self.credentials.clone();
                    secrets.extend(secret);
                    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
                    match error.get("message") {
                        Some(Value::String(text)) => redact(text, &secrets),
                        other => redacted_repr(other.unwrap_or(&Value::Null), &secrets),
                    }
                },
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
                let message = self.redact(&format!("No handler registered for {method}"));
                return self.writer.error(&id, -32601, &message).await;
            }
        };
        match reply {
            Ok(result) => self.writer.result(&id, &result).await,
            Err(error) => {
                let message = self.redact(&error.0);
                self.writer.error(&id, -32603, &message).await;
            }
        }
    }

    /// Enrich one notification, then hand it to the global callback and this method's
    /// subscribers, in that order, and to the runs (`client_rpc.py:291-310`). The
    /// callbacks run in `deliver`, so one may await a request on this client.
    fn notify(&self, method: String, params: Value, deliveries: &mpsc::UnboundedSender<Delivery>) {
        let observer = lock(&self.handlers).observers.get(&method).cloned();
        if let Some(observer) = observer {
            observer(&params);
        }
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
                .map(|(id, _, callback)| (Some(*id), callback.clone()));
            let global = handlers.global.iter().map(|global| (None, global.clone()));
            global.chain(subscribed).collect()
        };
        if !callbacks.is_empty() {
            let _ = deliveries.send((notification.clone(), callbacks));
        }
        lock(&self.runs).retain(|run| {
            !run.events.is_closed()
                && (!queued_for_thread(&notification, &run.thread_id)
                    || run.events.send(notification.clone()).is_ok())
        });
    }
}

struct PendingAnswer(watch::Sender<usize>);

impl Drop for PendingAnswer {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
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

/// Retires the connection however its task ends, a panic included.
pub(super) struct Reading(pub(super) Arc<Shared>);

impl Reading {
    /// The read side of the frame seam: one JSON-RPC message, from a stdout line or a
    /// WebSocket text frame. An invalid one is skipped.
    pub(super) fn frame(&self, frame: &[u8], deliveries: &mpsc::UnboundedSender<Delivery>) {
        match serde_json::from_slice(frame) {
            Ok(Value::Object(message)) => self.0.dispatch(message, deliveries),
            _ => tracing::warn!(
                bytes = frame.len(),
                "Skipping invalid Codex app-server frame"
            ),
        }
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.0.lost();
    }
}

/// Run notification callbacks one at a time, in the order their frames were read,
/// until `stop` cancels it or the reader has gone and everything it read is delivered.
pub(super) async fn deliver(
    shared: Arc<Shared>,
    mut deliveries: mpsc::UnboundedReceiver<Delivery>,
) {
    let reading = Reading(shared);
    while let Some((notification, callbacks)) = deliveries.recv().await {
        for (subscription, callback) in callbacks {
            reading.0.call(subscription, callback, &notification).await;
        }
    }
}

/// `_consume_stdout` (`client_rpc.py:230-317`): invalid frames are skipped, and EOF
/// ends the connection. As in Python, a line has no size limit.
pub(super) async fn read(
    shared: Arc<Shared>,
    stdout: impl AsyncRead + Unpin,
    deliveries: mpsc::UnboundedSender<Delivery>,
) {
    let reading = Reading(shared);
    let mut stdout = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        match stdout.read_until(b'\n', &mut line).await {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(error_kind = ?error.kind(), "Codex app-server stdout failed");
                return;
            }
        }
        reading.frame(&line, &deliveries);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::super::CodexSubscription;
    use super::super::tests::{TWO_NOTES, fake};
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unsubscribe_waits_for_a_callback_that_is_starting() {
        let client = Arc::new(fake(TWO_NOTES, &[("TRAP", "-")]).await);
        let (entered, starting) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        let started = Arc::new(AtomicBool::new(false));
        let seen = started.clone();
        let handler: CodexNotificationCallback = Arc::new(move |_| {
            let (entered, held, seen) = (entered.clone(), held.clone(), seen.clone());
            Box::pin(async move {
                entered.send(()).unwrap();
                // Hold the first poll open while allowing the runtime to deliver the RPC reply.
                tokio::task::block_in_place(|| {
                    let _ = lock(&held).recv();
                });
                seen.store(true, Ordering::SeqCst);
                Ok(())
            })
        });
        let subscription = client.add_notification_handler("note", handler);
        client.account_status().await.unwrap();
        starting.recv().unwrap();
        let remover = client.clone();
        let (returned, removed) = std::sync::mpsc::channel();
        let removal = std::thread::spawn(move || {
            remover.remove_notification_handler(subscription);
            returned.send(started.load(Ordering::SeqCst)).unwrap();
        });
        while client.shared.subscribed(subscription.0) {
            tokio::task::yield_now().await;
        }
        let early = removed.recv_timeout(Duration::from_millis(50));
        drop(release);
        assert!(early.is_err(), "removal overtook the callback");
        assert!(removed.recv().unwrap());
        removal.join().unwrap();
        client.stop().await.unwrap();
        // Notification 2 was already read, and its call never started.
        assert!(starting.try_recv().is_err());
    }

    #[tokio::test]
    async fn callback_can_unsubscribe_itself_while_it_starts() {
        let client = Arc::new(fake(TWO_NOTES, &[("TRAP", "-")]).await);
        let (sender, mut calls) = mpsc::unbounded_channel();
        let other = sender.clone();
        let inner = Arc::downgrade(&client);
        let own = Arc::new(Mutex::new(None::<CodexSubscription>));
        let subscription = own.clone();
        let once: CodexNotificationCallback = Arc::new(move |_| {
            let client = inner.upgrade().unwrap();
            client.remove_notification_handler(lock(&subscription).unwrap());
            let _ = sender.send("once");
            Box::pin(async { Ok(()) })
        });
        *lock(&own) = Some(client.add_notification_handler("note", once));
        let always: CodexNotificationCallback = Arc::new(move |_| {
            let _ = other.send("always");
            Box::pin(async { Ok(()) })
        });
        client.add_notification_handler("note", always);
        client.account_status().await.unwrap();
        for expected in ["once", "always", "always"] {
            assert_eq!(calls.recv().await, Some(expected));
        }
        client.stop().await.unwrap();
    }
}
